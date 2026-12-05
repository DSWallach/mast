//! The Living docs section of a project item (R23 phase B): the ledger with
//! its filters, the detail pane of the chosen row, Check drift now and the
//! Register form. The data and every action come from the T12a RPCs
//! (`docs/design/overhaul/IMPLEMENTATION.md` §Living docs), each sent to the
//! device that hosts the project's ledger. Nothing is read until the
//! section opens; every change reads the ledger again.
use std::collections::HashSet;

use gpui::{div, prelude::*, px, AnyElement, Context, Entity, SharedString, Subscription, Window};
use mast_proto::{GetLivingDocsReply, LivingDocLedgerStatus, WorkOutlineSnapshot};

use super::swarm_section::Load;
use super::WorkItemDetails;
use crate::components::{
    self, ledger_cell, ledger_chip, ledger_col, ledger_delta, ledger_dot, ledger_field,
    ledger_filter, ledger_group_heading, ledger_header_row, ledger_layout, ledger_mono,
    ledger_note, ledger_pane, ledger_row, ledger_table_scroll, outline_detail_section,
    outline_input_frame, outline_secondary_text, ButtonSize, ButtonVariant, LedgerLayout,
    LedgerTone, SummaryChip,
};
use crate::composer::{ComposerInput, ComposerInputEvent};
use crate::theme::Theme;
use crate::work_outline::living_docs_ledger::{
    self as ledger, LedgerFilter, LedgerRow, RegisterChange,
};

/// The inline editor a detail-pane button opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PaneEdit {
    AddGlob,
    LinkReq,
}

/// The section's inputs, made the first time it opens.
pub(crate) struct LedgerInputs {
    exempt_commit: Entity<ComposerInput>,
    exempt_reason: Entity<ComposerInput>,
    register_doc: Entity<ComposerInput>,
    register_globs: Entity<ComposerInput>,
    register_reqs: Entity<ComposerInput>,
    /// Add glob… and Link REQ… share one input.
    pane_edit: Entity<ComposerInput>,
    _subscriptions: Vec<Subscription>,
}

#[derive(Default)]
pub(crate) struct LivingDocsState {
    started: bool,
    pub(crate) ledger: Load<GetLivingDocsReply>,
    pub(crate) filter: LedgerFilter,
    /// The row the user picked; the pane falls back to the first row that
    /// needs attention.
    pub(crate) chosen: Option<String>,
    inputs: Option<LedgerInputs>,
    /// Register opened from its button (Guided shows the form always).
    pub(crate) register_open: bool,
    /// The table's sideways scroll, read for the edge fades and the width.
    pub(crate) table_scroll: gpui::ScrollHandle,
    pub(crate) history_open: bool,
    pub(crate) edit: Option<PaneEdit>,
    /// Keys of calls in flight, so a repeat click does not send twice.
    busy: HashSet<String>,
    pub(crate) error: Option<String>,
    /// The last action's result ("Checked a683ce9: no changes.").
    pub(crate) notice: Option<String>,
    /// The preview fixes the clock so ages read the same on every render.
    now_ms: Option<i64>,
}

fn single_line(
    placeholder: &'static str,
    cx: &mut Context<WorkItemDetails>,
) -> Entity<ComposerInput> {
    cx.new(|cx| {
        ComposerInput::with_context(placeholder, crate::composer::PALETTE_SEARCH_CONTEXT, cx)
            .with_single_line()
            .with_text_metrics(12.0, 18.0)
    })
}

fn text(input: &Entity<ComposerInput>, cx: &Context<WorkItemDetails>) -> String {
    input.read(cx).text().to_string()
}

fn clear(input: &Entity<ComposerInput>, cx: &mut Context<WorkItemDetails>) {
    input.update(cx, |input, cx| input.set_text("", cx));
}

fn tone(status: LivingDocLedgerStatus) -> LedgerTone {
    match status {
        LivingDocLedgerStatus::Drifted => LedgerTone::Bad,
        LivingDocLedgerStatus::Owed => LedgerTone::Warn,
        LivingDocLedgerStatus::Fresh => LedgerTone::Ok,
        LivingDocLedgerStatus::PendingReview | LivingDocLedgerStatus::Unknown => {
            LedgerTone::Neutral
        }
    }
}

impl WorkItemDetails {
    fn living_docs_now(&self) -> i64 {
        self.living_docs
            .now_ms
            .unwrap_or_else(|| chrono::Utc::now().timestamp_millis())
    }

    fn ensure_living_docs_inputs(&mut self, cx: &mut Context<Self>) {
        if self.living_docs.inputs.is_some() {
            return;
        }
        let exempt_commit = single_line("commit sha", cx);
        let exempt_reason = single_line("reason", cx);
        let register_doc = single_line("repo path or artifact:<id>", cx);
        let register_globs = single_line("crates/ui/src/components/**", cx);
        let register_reqs = single_line("REQ-3, REQ-4", cx);
        let pane_edit = single_line("", cx);
        let submit = |cx: &mut Context<Self>,
                      input: &Entity<ComposerInput>,
                      run: fn(&mut Self, &mut Context<Self>)| {
            cx.subscribe(input, move |this: &mut Self, _, event, cx| {
                if matches!(event, ComposerInputEvent::Submitted) {
                    run(this, cx);
                }
            })
        };
        let subscriptions = vec![
            submit(cx, &exempt_reason, Self::submit_living_doc_exempt),
            submit(cx, &register_doc, Self::submit_living_doc_register),
            submit(cx, &register_globs, Self::submit_living_doc_register),
            submit(cx, &register_reqs, Self::submit_living_doc_register),
            submit(cx, &pane_edit, Self::submit_living_doc_pane_edit),
        ];
        self.living_docs.inputs = Some(LedgerInputs {
            exempt_commit,
            exempt_reason,
            register_doc,
            register_globs,
            register_reqs,
            pane_edit,
            _subscriptions: subscriptions,
        });
    }

    /// The device that hosts the project's ledger; `None` reads locally.
    fn living_docs_owner(&self) -> Option<String> {
        self.snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.execution_space.as_ref())
            .map(|space| space.device_id.clone())
            .filter(|id| !id.is_empty())
    }

    /// `params` with `targetDeviceId` set to the ledger's host.
    fn living_docs_call(
        &mut self,
        method: &'static str,
        params: impl serde::Serialize,
        key: String,
        cx: &mut Context<Self>,
        done: fn(&mut Self, serde_json::Value, &mut Context<Self>),
    ) {
        if self.living_docs.busy.contains(&key) {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.living_docs.error = Some("The engine is not connected.".into());
            cx.notify();
            return;
        };
        let mut params = serde_json::to_value(params).unwrap_or_default();
        params["targetDeviceId"] = self
            .living_docs_owner()
            .map_or(serde_json::Value::Null, serde_json::Value::from);
        self.living_docs.busy.insert(key.clone());
        self.living_docs.error = None;
        let project = self.item_id.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = engine.client().call(method, params).await;
            this.update(cx, |this, cx| {
                this.living_docs.busy.remove(&key);
                if this.item_id != project {
                    return;
                }
                match result {
                    Ok(reply) => {
                        done(this, reply, cx);
                        this.load_living_docs(cx);
                    }
                    Err(error) => this.living_docs.error = Some(error.to_string()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn load_living_docs(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.living_docs.ledger = Load::Failed;
            return;
        };
        let owner = self.living_docs_owner();
        let params = super::swarm_section::living_docs_params(
            &self.space_id,
            &self.item_id,
            owner.as_deref(),
        );
        if !matches!(self.living_docs.ledger, Load::Ready(_)) {
            self.living_docs.ledger = Load::Loading;
        }
        let project = self.item_id.clone();
        cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(mast_rpc::methods::GET_LIVING_DOCS, params)
                .await;
            this.update(cx, |this, cx| {
                if this.item_id == project {
                    this.living_docs.ledger = result
                        .ok()
                        .and_then(|reply| serde_json::from_value(reply).ok())
                        .map_or(Load::Failed, Load::Ready);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Follow the section's open state: opening reads the ledger again.
    fn sync_living_docs(&mut self, open: bool, cx: &mut Context<Self>) {
        if !open {
            self.living_docs.started = false;
        } else if !self.living_docs.started {
            self.living_docs.started = true;
            self.load_living_docs(cx);
        }
    }

    fn living_docs_rows(&self) -> Vec<LedgerRow> {
        match &self.living_docs.ledger {
            Load::Ready(reply) => {
                ledger::ledger_rows(reply, self.snapshot.as_deref(), self.living_docs_now())
            }
            _ => Vec::new(),
        }
    }

    fn selected_living_doc(&self) -> Option<LedgerRow> {
        let rows = self.living_docs_rows();
        ledger::selected_row(
            &rows,
            self.living_docs.filter,
            self.living_docs.chosen.as_deref(),
        )
        .cloned()
    }

    fn dismiss_living_doc_update(&mut self, doc_id: String, key: String, cx: &mut Context<Self>) {
        let params = ledger::dismiss_params(&self.space_id, &self.item_id, &doc_id, &key);
        self.living_docs_call(
            mast_rpc::methods::DISMISS_OWED_UPDATE,
            params,
            format!("dismiss:{doc_id}:{key}"),
            cx,
            |this, _, _| {
                this.living_docs.notice = Some("Owed update dismissed.".into());
            },
        );
    }

    fn submit_living_doc_exempt(&mut self, cx: &mut Context<Self>) {
        let (Some(row), Some(inputs)) =
            (self.selected_living_doc(), self.living_docs.inputs.as_ref())
        else {
            return;
        };
        let (commit, reason) = (
            text(&inputs.exempt_commit, cx),
            text(&inputs.exempt_reason, cx),
        );
        if let Some(error) = ledger::exempt_error(&commit, &reason) {
            self.living_docs.error = Some(error.into());
            cx.notify();
            return;
        }
        let params =
            ledger::exempt_params(&self.space_id, &self.item_id, &row.doc_id, &commit, &reason);
        self.living_docs_call(
            mast_rpc::methods::EXEMPT_LIVING_DOC_COMMIT,
            params,
            format!("exempt:{}", row.doc_id),
            cx,
            |this, reply, cx| {
                let reply: mast_proto::ExemptLivingDocCommitReply =
                    serde_json::from_value(reply).unwrap_or_default();
                this.living_docs.notice = Some(if reply.applies {
                    format!("Exempted {}.", ledger::short_commit(&reply.commit))
                } else {
                    format!(
                        "Exempted {}; it already landed, so its debt stays.",
                        ledger::short_commit(&reply.commit)
                    )
                });
                if let Some(inputs) = &this.living_docs.inputs {
                    let (commit, reason) =
                        (inputs.exempt_commit.clone(), inputs.exempt_reason.clone());
                    clear(&commit, cx);
                    clear(&reason, cx);
                }
            },
        );
    }

    fn living_docs_register(
        &mut self,
        change: RegisterChange,
        key: String,
        cx: &mut Context<Self>,
        done: fn(&mut Self, serde_json::Value, &mut Context<Self>),
    ) {
        let operation_id = format!("living-doc-{}", uuid::Uuid::new_v4());
        let params = ledger::register_params(&self.space_id, &self.item_id, change, operation_id);
        self.living_docs_call(
            mast_rpc::methods::REGISTER_LIVING_DOC,
            params,
            key,
            cx,
            done,
        );
    }

    fn submit_living_doc_register(&mut self, cx: &mut Context<Self>) {
        let Some(inputs) = self.living_docs.inputs.as_ref() else {
            return;
        };
        let doc_id = text(&inputs.register_doc, cx).trim().to_owned();
        if doc_id.is_empty() {
            self.living_docs.error = Some("Enter a repo path or artifact:<id>.".into());
            cx.notify();
            return;
        }
        let change = RegisterChange::Register {
            doc_id,
            owner: self.item_id.clone(),
            watch_globs: ledger::split_list(&text(&inputs.register_globs, cx)),
            reqs: ledger::split_list(&text(&inputs.register_reqs, cx)),
        };
        self.living_docs_register(change, "register".into(), cx, |this, reply, cx| {
            let reply: mast_proto::RegisterLivingDocReply =
                serde_json::from_value(reply).unwrap_or_default();
            if let Some(row) = reply.row {
                this.living_docs.notice =
                    Some(format!("Registered {}.", ledger::doc_name(&row.doc_id).0));
                this.living_docs.chosen = Some(row.doc_id);
                this.living_docs.filter = LedgerFilter::All;
            }
            this.living_docs.register_open = false;
            if let Some(inputs) = &this.living_docs.inputs {
                let fields = [
                    inputs.register_doc.clone(),
                    inputs.register_globs.clone(),
                    inputs.register_reqs.clone(),
                ];
                fields.iter().for_each(|input| clear(input, cx));
            }
        });
    }

    fn submit_living_doc_pane_edit(&mut self, cx: &mut Context<Self>) {
        let (Some(edit), Some(row), Some(inputs)) = (
            self.living_docs.edit,
            self.selected_living_doc(),
            self.living_docs.inputs.as_ref(),
        ) else {
            return;
        };
        let typed = ledger::split_list(&text(&inputs.pane_edit, cx));
        if typed.is_empty() {
            self.living_docs.edit = None;
            cx.notify();
            return;
        }
        let change = match edit {
            PaneEdit::AddGlob => RegisterChange::AddWatchGlobs {
                doc_id: row.doc_id.clone(),
                globs: typed,
            },
            PaneEdit::LinkReq => {
                let mut reqs: Vec<String> = row.reqs.iter().map(|(req, _)| req.clone()).collect();
                reqs.extend(
                    typed
                        .into_iter()
                        .filter(|req| !row.reqs.iter().any(|(have, _)| have == req)),
                );
                RegisterChange::SetReqs {
                    doc_id: row.doc_id.clone(),
                    reqs,
                }
            }
        };
        self.living_docs_register(change, format!("edit:{}", row.doc_id), cx, |this, _, cx| {
            this.living_docs.edit = None;
            if let Some(inputs) = &this.living_docs.inputs {
                let input = inputs.pane_edit.clone();
                clear(&input, cx);
            }
        });
    }

    fn unregister_living_doc(&mut self, doc_id: String, cx: &mut Context<Self>) {
        self.living_docs_register(
            RegisterChange::Unregister {
                doc_id: doc_id.clone(),
            },
            format!("unregister:{doc_id}"),
            cx,
            |this, _, _| {
                this.living_docs.chosen = None;
                this.living_docs.notice = Some("Unregistered.".into());
            },
        );
    }

    fn check_living_doc_drift(&mut self, cx: &mut Context<Self>) {
        let params = mast_proto::CheckLivingDocDriftParams {
            space_id: self.space_id.clone(),
            project_id: self.item_id.clone(),
        };
        self.living_docs_call(
            mast_rpc::methods::CHECK_LIVING_DOC_DRIFT,
            params,
            "check".into(),
            cx,
            |this, reply, _| {
                let reply: mast_proto::CheckLivingDocDriftReply =
                    serde_json::from_value(reply).unwrap_or_default();
                this.living_docs.notice =
                    Some(ledger::drift_check_text(&reply.commit, reply.changes.len()));
            },
        );
    }

    /// Start a Chat under the row's owner with what is owed as its prompt.
    fn update_living_doc_in_chat(&mut self, row: &LedgerRow, cx: &mut Context<Self>) {
        let Load::Ready(reply) = &self.living_docs.ledger else {
            return;
        };
        let owed = ledger::find_row(reply, &row.doc_id)
            .map(|wire| ledger::owed_lines(wire, self.snapshot.as_deref()))
            .unwrap_or_default();
        let findings = ledger::find_detail(reply, &row.doc_id)
            .map(|detail| detail.findings.clone())
            .unwrap_or_default();
        let prompt = ledger::update_prompt(row, &owed, &findings);
        let owner = if row.owner_item_id.is_empty() {
            self.item_id.clone()
        } else {
            row.owner_item_id.clone()
        };
        let space = self.space_id.clone();
        self.shell
            .update(cx, |shell, cx| {
                shell.open_start_chat_with_prompt(&space, &owner, &prompt, cx)
            })
            .ok();
    }

    /// Open the doc (at `line`): a repo file in the Files surface, an
    /// artifact in its viewer.
    fn open_living_doc(
        &mut self,
        doc_id: &str,
        line: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let opened = if let Some(artifact) = ledger::artifact_id(doc_id) {
            let artifact = artifact.to_owned();
            self.shell
                .update(cx, |shell, cx| shell.open_artifact(artifact, window, cx))
                .is_ok()
        } else if let Some(target) = ledger::file_target(doc_id, line) {
            self.shell
                .update(cx, |shell, cx| {
                    shell.open_workspace_file(&target, window, cx)
                })
                .unwrap_or(false)
        } else {
            false
        };
        if !opened {
            self.living_docs.error = Some(format!(
                "{} can't be opened here; open a chat in this Space first.",
                ledger::doc_name(doc_id).0
            ));
            cx.notify();
        }
    }

    /// The Living docs section of a project item; `None` for anything else.
    pub(super) fn render_living_docs_section(
        &mut self,
        _snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.item()?.is_project {
            return None;
        }
        let open = self.section_open("living-docs", false, cx);
        self.sync_living_docs(open, cx);
        if open {
            self.ensure_living_docs_inputs(cx);
        }
        let rows = self.living_docs_rows();
        let counts = ledger::filter_counts(&rows);
        let summary = match &self.living_docs.ledger {
            Load::Ready(_) if counts[2] > 0 => {
                vec![SummaryChip::attention(format!("{} drifted", counts[2]))]
            }
            Load::Ready(_) if counts[1] > 0 => vec![SummaryChip::new(
                format!("{} owed", counts[1]),
                components::SummaryTone::Warning,
            )],
            Load::Ready(_) => vec![SummaryChip::neutral(format!("{} docs", counts[0]))],
            _ => Vec::new(),
        };
        Some(self.section(
            "living-docs",
            "Living docs",
            summary,
            false,
            theme,
            cx,
            |this, cx| this.render_living_docs_body(rows, counts, theme, cx),
        ))
    }

    fn render_living_docs_body(
        &mut self,
        rows: Vec<LedgerRow>,
        counts: [usize; 4],
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Columns that do not fit the frame's width last frame are dropped.
        let table_scroll = self.living_docs.table_scroll.clone();
        let layout = ledger_layout(theme).fit_width(f32::from(table_scroll.bounds().size.width));
        let mut body = outline_detail_section(theme).debug_selector(|| "living-docs".into());
        body = body.children(components::help_card(
            "living-docs",
            "Living docs",
            crate::guided_help::LIVING_DOCS_CARD,
            theme,
            cx,
        ));
        body = body.child(self.render_living_docs_toolbar(&counts, &layout, theme, cx));
        if let Some(notice) = self.living_docs.notice.clone() {
            body = body
                .child(ledger_note(notice, theme).debug_selector(|| "living-docs-notice".into()));
        }
        if let Some(error) = self.living_docs.error.clone() {
            body = body.child(
                div()
                    .debug_selector(|| "living-docs-error".into())
                    .text_color(theme.danger)
                    .child(outline_secondary_text(error, theme).text_color(theme.danger)),
            );
        }
        match &self.living_docs.ledger {
            Load::Idle | Load::Loading => {
                return body
                    .child(outline_secondary_text(
                        "Reading the ledger\u{2026}".into(),
                        theme,
                    ))
                    .into_any_element()
            }
            Load::Failed => {
                return body
                    .child(outline_secondary_text(
                        "Living docs unavailable.".into(),
                        theme,
                    ))
                    .into_any_element()
            }
            Load::Ready(_) => {}
        }
        let selected = ledger::selected_row(
            &rows,
            self.living_docs.filter,
            self.living_docs.chosen.as_deref(),
        )
        .cloned();
        let table = self.render_living_docs_table(&rows, selected.as_ref(), &layout, theme, cx);
        let mut pane_column = div().flex().flex_col().gap(px(8.0)).flex_none();
        if let Some(row) = &selected {
            pane_column = pane_column.child(self.render_living_doc_pane(row, &layout, theme, cx));
        }
        if layout.register_form_open || self.living_docs.register_open {
            pane_column = pane_column.child(self.render_living_doc_register(&layout, theme, cx));
        }
        body.child(
            div()
                .flex()
                .flex_wrap()
                .items_start()
                .gap(px(10.0))
                .child(ledger_table_scroll(
                    layout.table_min_width(),
                    &table_scroll,
                    table,
                    living_docs_fade_fill(self.panel_surface, theme),
                ))
                // The columns follow last frame's width; once this frame is
                // laid out, redraw if the fit changed (a resize, a pane).
                .child({
                    let (view, theme_layout) = (cx.entity_id(), ledger_layout(theme));
                    gpui::canvas(
                        |_, _, _| {},
                        move |_, _, _, cx| {
                            let width = f32::from(table_scroll.bounds().size.width);
                            if theme_layout.fit_width(width) != layout {
                                cx.notify(view);
                            }
                        },
                    )
                    .absolute()
                    .size_0()
                })
                .child(pane_column),
        )
        .into_any_element()
    }

    fn render_living_docs_toolbar(
        &mut self,
        counts: &[usize; 4],
        layout: &LedgerLayout,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut bar = div().flex().flex_wrap().items_center().gap(px(6.0));
        if layout.pending_filter
            && let Some(owner) = self.living_docs_owner()
        {
            let device = self
                .state
                .read(cx)
                .device_name(&owner)
                .map(str::to_owned)
                .unwrap_or(owner);
            let label = if layout.long_labels {
                format!("ledger on {device} \u{b7} owner device")
            } else {
                format!("ledger on {device}")
            };
            bar = bar.child(ledger_chip(label, LedgerTone::Neutral, theme));
        }
        bar = bar.child(div().flex_1());
        for (index, filter) in LedgerFilter::ALL.into_iter().enumerate() {
            if filter == LedgerFilter::Pending
                && !layout.pending_filter
                && self.living_docs.filter != filter
            {
                continue;
            }
            let id = match filter {
                LedgerFilter::All => "living-docs-filter-all",
                LedgerFilter::Owed => "living-docs-filter-owed",
                LedgerFilter::Drifted => "living-docs-filter-drifted",
                LedgerFilter::Pending => "living-docs-filter-pending",
            };
            bar = bar.child(
                ledger_filter(
                    id,
                    filter.label(),
                    counts[index],
                    self.living_docs.filter == filter,
                    theme,
                )
                .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                    this.living_docs.filter = filter;
                    cx.notify();
                })),
            );
        }
        let register_label = if layout.long_labels {
            "+ Register doc\u{2026}"
        } else {
            "+ Register"
        };
        if !layout.register_form_open {
            bar = bar.child(
                components::button(
                    "living-docs-register-open",
                    register_label,
                    ButtonVariant::Secondary,
                    ButtonSize::Sm,
                    theme,
                )
                .debug_selector(|| "living-docs-register-open".into())
                .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                    this.living_docs.register_open = !this.living_docs.register_open;
                    cx.notify();
                })),
            );
        }
        let checking = self.living_docs.busy.contains("check");
        bar =
            bar.child(
                components::button_disabled(
                    "living-docs-check",
                    if checking {
                        "Checking\u{2026}"
                    } else {
                        "Check drift now"
                    },
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    theme,
                    checking,
                )
                .debug_selector(|| "living-docs-check".into())
                .when(!checking, |el| {
                    el.on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                        this.check_living_doc_drift(cx)
                    }))
                }),
            );
        bar.into_any_element()
    }

    fn render_living_docs_table(
        &mut self,
        rows: &[LedgerRow],
        selected: Option<&LedgerRow>,
        layout: &LedgerLayout,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut header = ledger_header_row(theme)
            .child(ledger_cell(Some(ledger_col::DOT)))
            .child(ledger_cell(None).child("Document"));
        if layout.class_column {
            header = header.child(ledger_cell(Some(ledger_col::CLASS)).child("Class"));
        }
        if layout.detail_columns {
            header = header
                .child(
                    ledger_cell(Some(ledger_col::OWNER)).child(if layout.long_labels {
                        "Owner item"
                    } else {
                        "Owner"
                    }),
                );
        }
        header = header
            .child(ledger_cell(Some(ledger_col::REQS)).child("Linked REQ"))
            .child(ledger_cell(Some(layout.status_width())).child("Status"));
        if layout.since_column {
            header = header.child(ledger_cell(Some(ledger_col::SINCE)).child("Since"));
        }
        if layout.watch_column {
            header = header.child(ledger_cell(Some(ledger_col::WATCH)).child("Watch"));
        }
        header = header.child(ledger_cell(Some(ledger_col::OPEN)));
        let mut table = div()
            .debug_selector(|| "living-docs-table".into())
            .w_full()
            .min_w(px(layout.table_min_width()))
            .flex()
            .flex_col()
            .child(header);
        let shown: Vec<(usize, &LedgerRow)> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| self.living_docs.filter.matches(row.status))
            .collect();
        if shown.is_empty() {
            let empty = if rows.is_empty() {
                "No living docs recorded for this project."
            } else {
                "No docs match this filter."
            };
            table = table.child(
                div()
                    .p(px(8.0))
                    .child(outline_secondary_text(empty.into(), theme)),
            );
        }
        for (index, row) in shown {
            let is_selected = selected.is_some_and(|selected| selected.doc_id == row.doc_id);
            let id: SharedString = format!("living-docs-row-{index}").into();
            let selector = id.to_string();
            let doc_for_click = row.doc_id.clone();
            let doc_for_open = row.doc_id.clone();
            let label: SharedString =
                format!("{}, {}", row.name, ledger::status_label(row.status)).into();
            let mut line = ledger_row(
                id,
                label,
                is_selected,
                row.status == LivingDocLedgerStatus::Drifted,
                theme,
            )
            .debug_selector(move || selector.clone())
            .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                this.living_docs.chosen = Some(doc_for_click.clone());
                this.living_docs.edit = None;
                cx.notify();
            }))
            .child(ledger_cell(Some(ledger_col::DOT)).child(ledger_dot(tone(row.status), theme)))
            .child(ledger_cell(None).child(if row.artifact {
                ledger_note(row.name.clone(), theme).text_color(theme.text)
            } else {
                ledger_mono(row.name.clone(), theme)
            }));
            if layout.class_column {
                line = line.child(ledger_cell(Some(ledger_col::CLASS)).child(ledger_chip(
                    row.class,
                    LedgerTone::Neutral,
                    theme,
                )));
            }
            if layout.detail_columns {
                line = line
                    .child(
                        ledger_cell(Some(ledger_col::OWNER))
                            .child(ledger_note(row.owner.clone(), theme).truncate()),
                    );
            }
            let mut reqs = ledger_cell(Some(ledger_col::REQS));
            if row.reqs.is_empty() {
                reqs = reqs.child(ledger_note("\u{2014}", theme));
            }
            for (req, current) in row.reqs.iter().take(3) {
                reqs = reqs.child(ledger_chip(
                    req.clone(),
                    if *current {
                        LedgerTone::Ok
                    } else {
                        LedgerTone::Warn
                    },
                    theme,
                ));
            }
            if row.reqs.len() > 3 {
                reqs = reqs.child(ledger_chip(
                    format!("+{}", row.reqs.len() - 3),
                    LedgerTone::Neutral,
                    theme,
                ));
            }
            let status = if layout.long_labels {
                format!("{}{}", ledger::status_label(row.status), row.status_note)
            } else {
                ledger::status_label(row.status).to_owned()
            };
            line = line.child(reqs).child(
                ledger_cell(Some(layout.status_width())).child(ledger_chip(
                    status,
                    tone(row.status),
                    theme,
                )),
            );
            if layout.since_column {
                line = line.child(
                    ledger_cell(Some(ledger_col::SINCE))
                        .child(ledger_note(row.since.clone(), theme)),
                );
            }
            if layout.watch_column {
                line = line.child(
                    ledger_cell(Some(ledger_col::WATCH))
                        .child(ledger_note(row.watch.to_string(), theme)),
                );
            }
            line = line.child(
                ledger_cell(Some(ledger_col::OPEN)).child(
                    components::button(
                        SharedString::from(format!("living-docs-open-{index}")),
                        "Open",
                        ButtonVariant::Ghost,
                        ButtonSize::Sm,
                        theme,
                    )
                    .on_click(cx.listener(
                        move |this, _: &gpui::ClickEvent, window, cx| {
                            cx.stop_propagation();
                            this.open_living_doc(&doc_for_open, None, window, cx);
                        },
                    )),
                ),
            );
            table = table.child(line);
        }
        if layout.hints {
            table = table.child(div().mt(px(6.0)).child(ledger_note(
                "Rows come from this repository's code-to-doc rules plus anything a Manager or Lead registered. A doc deleted by a commit stays drifted until it is unregistered.",
                theme,
            )));
        }
        table.into_any_element()
    }

    fn render_living_doc_pane(
        &mut self,
        row: &LedgerRow,
        layout: &LedgerLayout,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Load::Ready(reply) = &self.living_docs.ledger else {
            return div().into_any_element();
        };
        let wire = ledger::find_row(reply, &row.doc_id)
            .cloned()
            .unwrap_or_default();
        let detail = ledger::find_detail(reply, &row.doc_id)
            .cloned()
            .unwrap_or_default();
        let owed = ledger::owed_lines(&wire, self.snapshot.as_deref());
        let small = |id: String, label: &'static str, variant| {
            components::button(
                SharedString::from(id),
                label,
                variant,
                ButtonSize::Sm,
                theme,
            )
        };

        let mut pane = ledger_pane(layout.detail_width, theme).child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(ledger_mono(row.name.clone(), theme)),
                )
                .child(ledger_chip(
                    ledger::status_label(row.status),
                    tone(row.status),
                    theme,
                )),
        );
        let mut facts = vec![
            ("Class", row.class.to_owned()),
            (
                "Owner",
                if row.owner.is_empty() {
                    "\u{2014}".into()
                } else {
                    row.owner.clone()
                },
            ),
        ];
        if let Some(verified) = wire.verified_at_commit.as_deref() {
            facts.push(("Verified", ledger::short_commit(verified).to_owned()));
        }
        if layout.long_labels && !wire.current_hash.is_empty() {
            facts.push(("Hash", ledger::short_commit(&wire.current_hash).to_owned()));
        }
        if !detail.reason.is_empty() {
            facts.push(("Why", detail.reason.clone()));
        }
        for (label, value) in facts {
            pane = pane.child(
                div()
                    .flex()
                    .gap(px(6.0))
                    .child(ledger_note(label, theme).w(px(56.0)))
                    .child(ledger_note(value, theme).text_color(theme.text)),
            );
        }

        if !owed.is_empty() {
            pane = pane
                .child(ledger_group_heading(
                    "Owed updates",
                    Some((owed.len(), LedgerTone::Warn)),
                    theme,
                ))
                .children(components::explainer(&crate::guided_help::LIVING_DOCS_ACTIONS, theme, cx));
        }
        for (index, line) in owed.iter().enumerate() {
            let mut text = div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(line.summary.clone());
            if !line.note.is_empty() {
                text = text.child(ledger_note(line.note.clone(), theme));
            }
            let mut actions = div().flex().flex_col().gap(px(3.0));
            let update_row = row.clone();
            actions = actions.child(
                small(
                    format!("living-docs-update-{index}"),
                    "Update\u{2026}",
                    ButtonVariant::Secondary,
                )
                .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                    this.update_living_doc_in_chat(&update_row, cx)
                })),
            );
            if let Some(key) = line.key.clone() {
                let doc = row.doc_id.clone();
                let busy = self
                    .living_docs
                    .busy
                    .contains(&format!("dismiss:{doc}:{key}"));
                let selector = format!("living-docs-dismiss-{index}");
                actions = actions.child(
                    components::button_disabled(
                        SharedString::from(selector.clone()),
                        "Dismiss",
                        ButtonVariant::Ghost,
                        ButtonSize::Sm,
                        theme,
                        busy,
                    )
                    .debug_selector(move || selector.clone())
                    .when(!busy, |el| {
                        el.on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                            this.dismiss_living_doc_update(doc.clone(), key.clone(), cx)
                        }))
                    }),
                );
            }
            let selector = format!("living-docs-owed-{index}");
            pane = pane.child(
                ledger_delta(line.label.clone(), LedgerTone::Warn, theme)
                    .debug_selector(move || selector.clone())
                    .child(text)
                    .child(actions),
            );
        }

        if !detail.findings.is_empty() {
            pane = pane.child(ledger_group_heading(
                "Findings",
                Some((detail.findings.len(), LedgerTone::Bad)),
                theme,
            ));
        }
        for (index, finding) in detail.findings.iter().enumerate() {
            let (at, what) = ledger::finding_text(finding);
            let (doc, line) = (row.doc_id.clone(), finding.line);
            pane = pane.child(
                ledger_delta(at, LedgerTone::Bad, theme)
                    .child(div().flex_1().min_w_0().child(what))
                    .child(
                        small(
                            format!("living-docs-go-{index}"),
                            "Go",
                            ButtonVariant::Ghost,
                        )
                        .on_click(cx.listener(
                            move |this, _: &gpui::ClickEvent, window, cx| {
                                this.open_living_doc(&doc, Some(line), window, cx)
                            },
                        )),
                    ),
            );
        }

        pane = pane.child(ledger_group_heading("Exempt a commit", None, theme));
        for (index, exemption) in detail.exemptions.iter().enumerate() {
            let selector = format!("living-docs-exemption-{index}");
            pane = pane.child(
                ledger_note(ledger::exemption_text(exemption), theme)
                    .debug_selector(move || selector.clone()),
            );
        }
        if let Some(inputs) = &self.living_docs.inputs {
            let doc = row.doc_id.clone();
            let busy = self.living_docs.busy.contains(&format!("exempt:{doc}"));
            pane = pane.child(
                div()
                    .flex()
                    .gap(px(4.0))
                    .child(
                        div().flex_1().min_w_0().child(
                            outline_input_frame(&inputs.exempt_commit, theme)
                                .debug_selector(|| "living-docs-exempt-commit".into()),
                        ),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            outline_input_frame(&inputs.exempt_reason, theme)
                                .debug_selector(|| "living-docs-exempt-reason".into()),
                        ),
                    )
                    .child(
                        components::button_disabled(
                            "living-docs-exempt",
                            "Exempt",
                            ButtonVariant::Secondary,
                            ButtonSize::Sm,
                            theme,
                            busy,
                        )
                        .debug_selector(|| "living-docs-exempt".into())
                        .when(!busy, |el| {
                            el.on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                this.submit_living_doc_exempt(cx)
                            }))
                        }),
                    ),
            );
            if layout.hints {
                pane = pane.child(ledger_note("An exemption suppresses the debt for one commit only; it does not clear earlier debt.", theme));
            }
        }

        pane = pane.child(ledger_group_heading(
            "Watch paths",
            Some((wire.watch_globs.len(), LedgerTone::Neutral)),
            theme,
        ));
        let mut globs = div().flex().flex_wrap().gap(px(4.0));
        if wire.watch_globs.is_empty() {
            globs = globs.child(ledger_chip("none", LedgerTone::Neutral, theme));
        }
        for glob in &wire.watch_globs {
            globs = globs.child(ledger_chip(glob.clone(), LedgerTone::Neutral, theme));
        }
        pane = pane.child(globs.child(self.pane_edit_button(
            PaneEdit::AddGlob,
            "Add glob\u{2026}",
            theme,
            cx,
        )));
        pane = pane.children(self.pane_edit_input(PaneEdit::AddGlob, theme, cx));

        pane = pane.child(ledger_group_heading("Linked requirements", None, theme));
        let mut reqs = div().flex().flex_wrap().gap(px(4.0));
        if row.reqs.is_empty() {
            reqs = reqs.child(ledger_chip("none", LedgerTone::Neutral, theme));
        }
        for (req, current) in &row.reqs {
            reqs = reqs.child(ledger_chip(
                req.clone(),
                if *current {
                    LedgerTone::Ok
                } else {
                    LedgerTone::Warn
                },
                theme,
            ));
        }
        pane = pane.child(reqs.child(self.pane_edit_button(
            PaneEdit::LinkReq,
            "Link REQ\u{2026}",
            theme,
            cx,
        )));
        pane = pane.children(self.pane_edit_input(PaneEdit::LinkReq, theme, cx));

        let history = ledger::history_lines(&detail);
        if !history.is_empty() {
            if layout.history_open || self.living_docs.history_open {
                pane = pane.child(ledger_group_heading("History", None, theme));
                for (when, what) in history.into_iter().take(12) {
                    pane = pane.child(
                        div()
                            .flex()
                            .gap(px(6.0))
                            .child(ledger_note(when, theme).w(px(80.0)).flex_none())
                            .child(ledger_note(what, theme).text_color(theme.text)),
                    );
                }
            } else {
                pane = pane.child(
                    small(
                        "living-docs-history".into(),
                        "History\u{2026}",
                        ButtonVariant::Ghost,
                    )
                    .on_click(cx.listener(
                        |this, _: &gpui::ClickEvent, _, cx| {
                            this.living_docs.history_open = true;
                            cx.notify();
                        },
                    )),
                );
            }
        }

        let update_row = row.clone();
        let (open_doc, gone_doc) = (row.doc_id.clone(), row.doc_id.clone());
        let fix = if row.status == LivingDocLedgerStatus::Drifted {
            "Fix"
        } else {
            "Update"
        };
        let primary: &'static str = match (fix, layout.long_labels) {
            ("Fix", true) => "Fix in a chat",
            ("Fix", false) => "Fix",
            (_, true) => "Update in a chat",
            _ => "Update",
        };
        let mut actions = div().mt(px(6.0)).flex().items_center().gap(px(6.0)).child(
            components::button(
                "living-docs-update",
                primary,
                ButtonVariant::Primary,
                ButtonSize::Sm,
                theme,
            )
            .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                this.update_living_doc_in_chat(&update_row, cx)
            })),
        );
        actions = actions.child(
            components::button(
                "living-docs-open-file",
                if layout.long_labels {
                    "Open file"
                } else {
                    "Open"
                },
                ButtonVariant::Ghost,
                ButtonSize::Sm,
                theme,
            )
            .on_click(cx.listener(move |this, _: &gpui::ClickEvent, window, cx| {
                this.open_living_doc(&open_doc, None, window, cx)
            })),
        );
        actions = actions.child(div().flex_1());
        if row.registered {
            actions = actions.child(
                components::button(
                    "living-docs-unregister",
                    "Unregister",
                    ButtonVariant::Danger,
                    ButtonSize::Sm,
                    theme,
                )
                .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                    this.unregister_living_doc(gone_doc.clone(), cx)
                })),
            );
        }
        pane.child(actions).into_any_element()
    }

    fn pane_edit_button(
        &mut self,
        edit: PaneEdit,
        label: &'static str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = match edit {
            PaneEdit::AddGlob => "living-docs-add-glob",
            PaneEdit::LinkReq => "living-docs-link-req",
        };
        components::button(id, label, ButtonVariant::Ghost, ButtonSize::Sm, theme)
            .debug_selector(move || id.into())
            .on_click(cx.listener(move |this, _: &gpui::ClickEvent, window, cx| {
                this.living_docs.edit = if this.living_docs.edit == Some(edit) {
                    None
                } else {
                    Some(edit)
                };
                if let (Some(_), Some(inputs)) = (this.living_docs.edit, &this.living_docs.inputs) {
                    let input = inputs.pane_edit.clone();
                    clear(&input, cx);
                    let handle = gpui::Focusable::focus_handle(input.read(cx), cx);
                    window.focus(&handle, cx);
                }
                cx.notify();
            }))
            .into_any_element()
    }

    fn pane_edit_input(
        &mut self,
        edit: PaneEdit,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.living_docs.edit != Some(edit) {
            return None;
        }
        let input = self.living_docs.inputs.as_ref()?.pane_edit.clone();
        Some(
            div()
                .flex()
                .gap(px(4.0))
                .child(
                    div().flex_1().min_w_0().child(
                        outline_input_frame(&input, theme)
                            .debug_selector(|| "living-docs-pane-input".into()),
                    ),
                )
                .child(
                    components::button(
                        "living-docs-pane-add",
                        "Add",
                        ButtonVariant::Secondary,
                        ButtonSize::Sm,
                        theme,
                    )
                    .on_click(cx.listener(
                        |this, _: &gpui::ClickEvent, _, cx| this.submit_living_doc_pane_edit(cx),
                    )),
                )
                .into_any_element(),
        )
    }

    fn render_living_doc_register(
        &mut self,
        layout: &LedgerLayout,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(inputs) = &self.living_docs.inputs else {
            return div().into_any_element();
        };
        let hint = |text: &'static str| layout.hints.then_some(text);
        let owner = self
            .item()
            .map(|item| item.title.clone())
            .unwrap_or_default();
        let busy = self.living_docs.busy.contains("register");
        ledger_pane(layout.detail_width, theme)
            .debug_selector(|| "living-docs-register-form".into())
            .child(ledger_group_heading("Register a living doc", None, theme))
            .child(ledger_field(
                "Document",
                hint("A path inside the Space folder, or an artifact of this Space."),
                outline_input_frame(&inputs.register_doc, theme)
                    .debug_selector(|| "living-docs-register-doc".into())
                    .into_any_element(),
                theme,
            ))
            .child(ledger_field(
                "Owner item",
                None,
                ledger_note(owner, theme)
                    .text_color(theme.text)
                    .into_any_element(),
                theme,
            ))
            .child(ledger_field(
                "Watch paths",
                hint("Repo-relative globs; a landed commit under them owes this doc an update."),
                outline_input_frame(&inputs.register_globs, theme).into_any_element(),
                theme,
            ))
            .child(ledger_field(
                "Linked REQ",
                hint("Checked against the pinned plan's requirements."),
                outline_input_frame(&inputs.register_reqs, theme).into_any_element(),
                theme,
            ))
            .child(
                div()
                    .flex()
                    .gap(px(6.0))
                    .child(
                        components::button_disabled(
                            "living-docs-register",
                            "Register",
                            ButtonVariant::Primary,
                            ButtonSize::Sm,
                            theme,
                            busy,
                        )
                        .debug_selector(|| "living-docs-register".into())
                        .when(!busy, |el| {
                            el.on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                this.submit_living_doc_register(cx)
                            }))
                        }),
                    )
                    .when(!layout.register_form_open, |el| {
                        el.child(
                            components::button(
                                "living-docs-register-cancel",
                                "Cancel",
                                ButtonVariant::Ghost,
                                ButtonSize::Sm,
                                theme,
                            )
                            .on_click(cx.listener(
                                |this, _: &gpui::ClickEvent, _, cx| {
                                    this.living_docs.register_open = false;
                                    cx.notify();
                                },
                            )),
                        )
                    }),
            )
            .into_any_element()
    }
}

#[cfg(feature = "snapshot")]
impl WorkItemDetails {
    /// Open the Living docs section on the sample ledger, so the preview
    /// needs no engine.
    pub(crate) fn set_preview_living_docs(&mut self, cx: &mut Context<Self>) {
        use crate::work_outline::store::fixture_ids::{API, LAUNCH};
        let now = 1_800_000_000_000;
        let dir = self.state.read(cx).data_dir.clone();
        self.sections.ensure_loaded(dir.as_deref());
        self.sections.reveal(
            crate::work_outline::section_state::DetailKind::Project,
            "living-docs",
        );
        self.ensure_living_docs_inputs(cx);
        self.living_docs.started = true;
        self.living_docs.now_ms = Some(now);
        self.living_docs.ledger = Load::Ready(ledger::sample_reply(LAUNCH, API, now));
        self.living_docs.chosen = Some("repo:docs/plans/v031.md".into());
        cx.notify();
    }
}

/// The colour the table's edge fades end in: the surface the table sits on. As
/// the Item tab the details paint the right pane's fill (`panel_surface`), else
/// the page background.
fn living_docs_fade_fill(panel_surface: bool, theme: &Theme) -> gpui::Hsla {
    if panel_surface {
        theme.panel_bg()
    } else {
        theme.page_bg()
    }
}

#[cfg(test)]
mod fade_fill_tests {
    use crate::theme::{Appearance, Theme};
    use crate::ui_style::UiStyle;
    use mast_theme::{AccentSelection, SurfacePreference};

    use super::living_docs_fade_fill;

    #[test]
    fn edge_fades_end_in_the_surface_the_table_sits_on() {
        let pairs = [(Appearance::Light, "mast-light"), (Appearance::Dark, "mast-dark")];
        for (appearance, id) in pairs {
            let accent = AccentSelection::ThemeDefault;
            let base = Theme::for_selection(appearance, id, accent, SurfacePreference::ALL[0]);
            for style in [UiStyle::MINIMAL, UiStyle::GUIDED] {
                let theme = base.clone().with_ui_style(style);
                let layout = style.layout;
                let item_tab = living_docs_fade_fill(true, &theme);
                assert_eq!(item_tab, theme.panel_bg(), "{id} {layout:?}: Item tab");
                assert_ne!(item_tab, theme.page_bg(), "{id} {layout:?}: tinted pane");
                let page = living_docs_fade_fill(false, &theme);
                assert_eq!(page, theme.page_bg(), "{id} {layout:?}: page");
            }
        }
    }
}
