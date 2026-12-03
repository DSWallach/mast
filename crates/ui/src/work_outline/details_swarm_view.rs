//! The Swarm section's layout (R21, R22; mockup 11, Swarm): Active Leads and
//! the verification matrix in the main column, quota, Living Docs and the
//! control loop beside them. Layout differences come from `StyleBehavior`:
//! `secondary_columns` (the mockup's `.mg`), `detail_columns` (`.g`) and
//! `side_column` (Compact stacks the side column below).
use gpui::{div, prelude::*, px, AnyElement, Context, Div, Hsla, SharedString};
use mast_proto::{DocDriftStatus, WorkOutlineSnapshot};

use super::*;
use crate::components::swarm_parts::*;
use crate::components::{button, ButtonSize, ButtonVariant, SummaryChip};
use crate::status_style::{dot_color, indicator_for_theme, Status};
use crate::theme::Theme;
use crate::work_outline::details_panel::DetailsEvent;

fn ticket_color(state: &TicketState, theme: &Theme) -> (Hsla, bool) {
    match state {
        TicketState::Buildable => (theme.text_muted, true),
        TicketState::BlockedByTickets => (theme.text_faint, true),
        TicketState::BlockedByQuestions(_) => (theme.warning, false),
        TicketState::NotInPlan => (theme.danger, false),
    }
}

fn ticket_word(state: &TicketState) -> String {
    match state {
        TicketState::Buildable => "buildable".into(),
        TicketState::BlockedByTickets => "waits for other tickets".into(),
        TicketState::BlockedByQuestions(ids) => format!("blocked on {}", ids.join(", ")),
        TicketState::NotInPlan => "not in the plan".into(),
    }
}

fn doc_color(status: Option<DocDriftStatus>, theme: &Theme) -> (Hsla, bool) {
    match status {
        Some(DocDriftStatus::Fresh) => (theme.success, false),
        Some(DocDriftStatus::OwedUpdate) => (theme.warning, false),
        Some(DocDriftStatus::DriftDetected) => (theme.danger, false),
        Some(DocDriftStatus::PendingReview) | None => (theme.text_muted, true),
    }
}

pub(super) fn state_color(state: ReqState, theme: &Theme) -> Hsla {
    match state {
        ReqState::Traced => theme.accent,
        ReqState::DocsOwed | ReqState::Blocked => theme.warning,
        ReqState::Gap => theme.danger,
        ReqState::DocsNotRead => theme.text_muted,
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The section header's summary chips, once the section has been read.
pub(super) fn swarm_summary(leads: usize, reqs: Option<&[ReqRow]>) -> Vec<SummaryChip> {
    let mut chips = vec![SummaryChip::neutral(plural(leads, "Lead", "Leads"))];
    if let Some(rows) = reqs {
        let counts = ReqCounts::of(rows);
        chips.push(SummaryChip::neutral(format!(
            "{} / {} REQ traced",
            counts.traced,
            rows.len()
        )));
        if counts.gap > 0 {
            chips.push(SummaryChip::attention(plural(counts.gap, "gap", "gaps")));
        }
        if counts.docs_not_read > 0 {
            chips.push(SummaryChip::neutral("docs not read"));
        }
    }
    chips
}

impl WorkItemDetails {
    pub(super) fn swarm_body(
        &mut self,
        snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let behavior = theme.ui_style.behavior;
        let leads = lead_rows(snapshot, &self.item_id, &self.swarm.digests, &self.chats);
        let main = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .flex_1()
            .min_w(px(if behavior.side_column { 420.0 } else { 0.0 }))
            .child(self.render_leads(&leads, theme, cx))
            .child(self.render_matrix(theme, cx));
        let side = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .when(behavior.side_column, |side| side.flex_none().w(px(280.0)))
            .child(self.render_quota(theme))
            .child(self.render_docs_block(theme))
            .when(behavior.detail_columns, |side| {
                side.child(render_control_loop(theme))
            });
        let columns = div()
            .flex()
            .gap(px(10.0))
            .when(behavior.side_column, |row| {
                row.flex_row().flex_wrap().items_start()
            })
            .when(!behavior.side_column, |col| col.flex_col())
            .child(main)
            .child(side);
        div()
            .debug_selector(|| "details-swarm".into())
            .flex()
            .flex_col()
            .children(crate::components::help_card(
                "swarm",
                "Swarm",
                "Use the verification matrix to trace each requirement to its tickets, commands and docs. Click a row to see what clears a gap.",
                theme,
                cx,
            ))
            .child(columns)
            .into_any_element()
    }

    fn render_leads(&self, leads: &[LeadRow], theme: &Theme, cx: &mut Context<Self>) -> Div {
        let behavior = theme.ui_style.behavior;
        let now = chrono::Utc::now();
        let working = leads
            .iter()
            .filter(|lead| lead.status == Status::Working)
            .count();
        let blockers: usize = leads.iter().map(|lead| lead.blockers).sum();
        let header = swarm_block_header("Active Leads".into(), theme)
            .child(swarm_chip(
                format!("{working} working"),
                dot_color(Status::Working, theme),
                false,
                theme,
            ))
            .when(behavior.secondary_columns && blockers > 0, |h| {
                h.child(swarm_chip(
                    plural(blockers, "blocker", "blockers"),
                    theme.warning,
                    false,
                    theme,
                ))
            });
        let mut block = swarm_block("swarm-leads", theme).child(header);
        if leads.is_empty() {
            return block.child(swarm_note("No Leads running.", theme));
        }
        block = block.child(
            swarm_table_head(theme)
                .child(swarm_cell(12.0))
                .child(swarm_grow_cell().child("Lead"))
                .child(swarm_cell(140.0).child("Item"))
                .child(swarm_cell(64.0).child("Workers"))
                .when(behavior.detail_columns, |h| {
                    h.child(swarm_cell(180.0).child("Digest"))
                })
                .child(swarm_cell(52.0).child("Updated"))
                .child(swarm_cell(48.0)),
        );
        for (ix, lead) in leads.iter().enumerate() {
            let title = if lead.chat_title.trim().is_empty() {
                format!("Lead \u{00b7} {}", lead.item_title)
            } else {
                lead.chat_title.clone()
            };
            let workers = div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(3.0))
                        .child(indicator_for_theme(Status::Working, theme))
                        .child(lead.workers_working.to_string()),
                )
                .when(
                    lead.workers_waiting > 0 && behavior.secondary_columns,
                    |w| {
                        w.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(3.0))
                                .child(indicator_for_theme(Status::Waiting, theme))
                                .child(lead.workers_waiting.to_string()),
                        )
                    },
                );
            let digest = if lead.summary.is_empty() {
                "No digest yet".to_owned()
            } else {
                lead.summary.lines().next().unwrap_or("").to_owned()
            };
            let updated = if lead.activity > 0 {
                crate::work_outline::required_actions::age_label(lead.activity, now)
            } else {
                "\u{2014}".into()
            };
            let open =
                lead.chat_id.clone().map(|chat_id| {
                    button(
                        ("swarm-lead-open", ix),
                        "Open",
                        ButtonVariant::Ghost,
                        ButtonSize::Sm,
                        theme,
                    )
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(DetailsEvent::OpenChat(chat_id.clone()))
                    }))
                });
            let selector = format!("swarm-lead-{ix}");
            block = block.child(
                swarm_table_row(("swarm-lead", ix), None, theme)
                    .debug_selector(move || selector.clone())
                    .child(swarm_cell(12.0).child(indicator_for_theme(lead.status, theme)))
                    .child(
                        swarm_grow_cell().child(div().truncate().child(SharedString::from(title))),
                    )
                    .child(
                        swarm_cell(140.0).text_color(theme.text_muted).child(
                            div()
                                .truncate()
                                .child(SharedString::from(lead.item_title.clone())),
                        ),
                    )
                    .child(swarm_cell(64.0).child(workers))
                    .when(behavior.detail_columns, |row| {
                        row.child(
                            swarm_cell(180.0)
                                .text_color(theme.text_muted)
                                .child(div().truncate().child(SharedString::from(digest))),
                        )
                    })
                    .child(
                        swarm_cell(52.0)
                            .text_color(theme.text_muted)
                            .child(SharedString::from(updated)),
                    )
                    .child(swarm_cell(48.0).children(open)),
            );
        }
        // Digests, per-Lead burn and REQ ownership have no source in the app yet.
        block.when(behavior.secondary_columns, |b| {
            b.child(swarm_note(
                "Lead digests, burn per hour and REQ ownership aren't reported to the app yet.",
                theme,
            ))
        })
    }

    fn render_matrix(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let behavior = theme.ui_style.behavior;
        let header = swarm_block_header("Verification matrix".into(), theme);
        let (MatrixState::Ready(_), Some(reqs)) = (&self.swarm.matrix, self.swarm.reqs.as_deref())
        else {
            let line = matrix_empty_line(&self.swarm.matrix).unwrap_or_default();
            return swarm_block("swarm-matrix", theme)
                .child(header)
                .child(swarm_note(line, theme));
        };
        let counts = ReqCounts::of(reqs);
        let header = header
            .when(behavior.detail_columns, |h| {
                h.child(
                    div()
                        .text_color(theme.text_muted)
                        .child(SharedString::from(format!(
                            "pinned plan \u{00b7} {}",
                            plural(reqs.len(), "requirement", "requirements")
                        ))),
                )
            })
            .child(div().flex_1())
            .child(swarm_chip(
                format!("{} traced", counts.traced),
                theme.accent,
                false,
                theme,
            ))
            .when(counts.docs_owed > 0, |h| {
                h.child(swarm_chip(
                    format!("{} docs owed", counts.docs_owed),
                    theme.warning,
                    false,
                    theme,
                ))
            })
            .when(counts.blocked > 0, |h| {
                h.child(swarm_chip(
                    format!("{} blocked", counts.blocked),
                    theme.warning,
                    false,
                    theme,
                ))
            })
            .when(counts.gap > 0, |h| {
                h.child(swarm_chip(
                    plural(counts.gap, "gap", "gaps"),
                    theme.danger,
                    false,
                    theme,
                ))
            })
            .when(counts.docs_not_read > 0, |h| {
                h.child(swarm_chip(
                    format!("{} not read", counts.docs_not_read),
                    theme.text_muted,
                    false,
                    theme,
                ))
            });

        let filter = self.swarm.filter.effective(behavior.secondary_columns);
        let mut filters = swarm_block_strip(theme)
            .border_b_1()
            .border_color(theme.border);
        for chip in MatrixFilter::ALL {
            if chip.secondary() && !behavior.secondary_columns {
                continue;
            }
            filters = filters.child(
                swarm_filter_chip(
                    chip.selector(),
                    chip.label(),
                    filter_count(reqs, chip),
                    chip == filter,
                    theme,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.swarm.filter = chip;
                    cx.notify();
                })),
            );
        }
        filters = filters.child(div().flex_1());
        if behavior.secondary_columns {
            let mut tip = format!(
                "{} traced \u{00b7} {} docs owed \u{00b7} {} blocked \u{00b7} {}",
                counts.traced,
                counts.docs_owed,
                counts.blocked,
                plural(counts.gap, "gap", "gaps")
            );
            if counts.docs_not_read > 0 {
                tip.push_str(&format!(" \u{00b7} {} not read", counts.docs_not_read));
            }
            filters = filters.child(swarm_segment_bar(
                &[
                    (counts.traced, theme.accent),
                    (counts.docs_owed, theme.warning.opacity(0.6)),
                    (counts.blocked, theme.warning),
                    (counts.gap, theme.danger),
                    (counts.docs_not_read, theme.text_faint),
                ],
                tip.into(),
                theme,
            ));
        }
        filters = filters.child(
            button(
                "swarm-open-plan",
                "Open plan",
                ButtonVariant::Ghost,
                ButtonSize::Sm,
                theme,
            )
            .debug_selector(|| "swarm-open-plan".into())
            .on_click(cx.listener(|this, _, window, cx| this.open_swarm_plan(window, cx))),
        );

        let acceptance = if behavior.labels == crate::ui_style::LabelMode::All {
            "Acceptance commands"
        } else {
            "Acceptance"
        };
        let head = swarm_table_head(theme)
            .child(swarm_cell(56.0).child("REQ"))
            .child(swarm_grow_cell().child("Requirement"))
            .child(swarm_cell(96.0).child("Tickets"))
            .when(behavior.secondary_columns, |h| {
                h.child(swarm_cell(150.0).child(acceptance))
                    .child(swarm_cell(150.0).child("Docs"))
            })
            .child(swarm_cell(84.0).child("State"))
            .child(swarm_cell(20.0));
        let mut block = swarm_block("swarm-matrix", theme)
            .child(header)
            .when_some(docs_not_read_note(&self.swarm.docs), |b, note| {
                b.child(
                    swarm_note(note, theme)
                        .debug_selector(|| "swarm-docs-not-read".into())
                        .border_b_1()
                        .border_color(theme.border),
                )
            })
            .child(filters)
            .child(head);

        let (shown, matching) = matrix_page(
            reqs,
            filter,
            !behavior.secondary_columns,
            self.swarm.show_all,
        );
        if shown.is_empty() {
            block = block.child(swarm_note(
                format!("No requirements match {}.", filter.label()),
                theme,
            ));
        }
        for (ix, row) in shown.iter().enumerate() {
            let expanded = self.swarm.expanded.as_deref() == Some(row.req_id.as_str());
            block = block.child(self.render_req_row(ix, row, expanded, theme, cx));
            if expanded {
                block = block.child(self.render_req_detail(row, theme, cx));
            }
        }
        if matching > shown.len() {
            block = block.child(
                swarm_block_strip(theme).child(
                    button(
                        "swarm-show-all",
                        format!("Show all {matching}"),
                        ButtonVariant::Ghost,
                        ButtonSize::Sm,
                        theme,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.swarm.show_all = true;
                        cx.notify();
                    })),
                ),
            );
        }
        block
    }

    fn render_req_row(
        &self,
        ix: usize,
        row: &ReqRow,
        expanded: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let behavior = theme.ui_style.behavior;
        let wash = (row.state == ReqState::Gap).then(|| theme.warning.opacity(0.10));
        let tickets = div()
            .flex()
            .gap(px(3.0))
            .children(row.tickets.iter().map(|ticket| {
                let (color, outline) = ticket_color(&ticket.state, theme);
                swarm_chip(ticket.id.clone(), color, outline, theme)
            }));
        let commands = match row.commands.as_slice() {
            [] => swarm_mono("\u{2014}", theme).text_color(theme.text_faint),
            [one] => swarm_mono(one.clone(), theme).text_color(theme.text_muted),
            [first, rest @ ..] => {
                swarm_mono(format!("{first} +{}", rest.len()), theme).text_color(theme.text_muted)
            }
        };
        let docs = match row.docs.first() {
            None => div().text_color(theme.text_faint).child("\u{2014}"),
            Some(doc) => {
                let (color, outline) = doc_color(doc.status, theme);
                let label = match (
                    doc.status,
                    behavior.labels == crate::ui_style::LabelMode::All,
                ) {
                    (Some(status), true) if status != DocDriftStatus::Fresh => {
                        format!("{} \u{00b7} {}", doc.doc, doc_status_word(status))
                    }
                    _ => doc.doc.clone(),
                };
                div()
                    .flex()
                    .gap(px(3.0))
                    .min_w_0()
                    .child(swarm_chip(label, color, outline, theme).truncate())
                    .when(row.docs.len() > 1, |d| {
                        d.child(
                            div()
                                .text_color(theme.text_muted)
                                .child(SharedString::from(format!("+{}", row.docs.len() - 1))),
                        )
                    })
            }
        };
        let state_word = match (
            row.state,
            behavior.labels == crate::ui_style::LabelMode::All,
            row.questions.first(),
        ) {
            (ReqState::Gap | ReqState::Blocked, true, Some(q)) => {
                format!("{} \u{00b7} {q}", row.state.label())
            }
            (state, _, _) => state.label().to_owned(),
        };
        let req_id = row.req_id.clone();
        let selector = format!("swarm-req-{}", row.req_id);
        swarm_table_row(("swarm-req", ix), wash, theme)
            .debug_selector(move || selector.clone())
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.swarm.expanded = if this.swarm.expanded.as_deref() == Some(req_id.as_str()) {
                    None
                } else {
                    Some(req_id.clone())
                };
                cx.notify();
            }))
            .child(swarm_cell(56.0).child(swarm_mono(row.req_id.clone(), theme)))
            .child(
                swarm_grow_cell()
                    .child(div().truncate().child(SharedString::from(row.text.clone()))),
            )
            .child(swarm_cell(96.0).child(tickets))
            .when(behavior.secondary_columns, |r| {
                r.child(swarm_cell(150.0).child(commands))
                    .child(swarm_cell(150.0).child(docs))
            })
            .child(swarm_cell(84.0).child(swarm_chip(
                state_word,
                state_color(row.state, theme),
                false,
                theme,
            )))
            .child(
                swarm_cell(20.0)
                    .text_color(theme.text_muted)
                    .child(if expanded { "\u{25be}" } else { "\u{25b8}" }),
            )
    }

    /// The expanded row: the proof behind each cell, then the actions that
    /// clear it. Compact moves the commands and docs columns in here.
    fn render_req_detail(&self, row: &ReqRow, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let selector = format!("swarm-req-detail-{}", row.req_id);
        let line = |label: &str, text: String| {
            div()
                .flex()
                .gap(px(6.0))
                .child(
                    div()
                        .flex_none()
                        .w(px(72.0))
                        .text_color(theme.text_faint)
                        .child(SharedString::from(label.to_owned())),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(theme.text_muted)
                        .child(SharedString::from(text)),
                )
        };
        let none = || "none".to_owned();
        let tickets = if row.tickets.is_empty() {
            none()
        } else {
            row.tickets
                .iter()
                .map(|t| {
                    if t.title.is_empty() {
                        format!("{} ({})", t.id, ticket_word(&t.state))
                    } else {
                        format!("{} {} ({})", t.id, t.title, ticket_word(&t.state))
                    }
                })
                .collect::<Vec<_>>()
                .join(" \u{00b7} ")
        };
        let commands = if row.commands.is_empty() {
            none()
        } else {
            format!(
                "{} \u{2014} no run results reach the app yet",
                row.commands.join(" \u{00b7} ")
            )
        };
        let docs = if row.docs.is_empty() {
            none()
        } else {
            row.docs
                .iter()
                .map(|d| match d.status {
                    Some(status) => format!("{} ({})", d.doc, doc_status_word(status)),
                    None if row.docs_read => format!("{} (not a Living Doc)", d.doc),
                    None => format!("{} (status not read)", d.doc),
                })
                .collect::<Vec<_>>()
                .join(" \u{00b7} ")
        };
        let mut actions = crate::components::outline_action_row(theme).child(
            button(
                "swarm-detail-open-plan",
                "Open plan",
                ButtonVariant::Secondary,
                ButtonSize::Sm,
                theme,
            )
            .on_click(cx.listener(|this, _, window, cx| this.open_swarm_plan(window, cx))),
        );
        for (ix, question) in row.questions.iter().enumerate() {
            actions = actions.child(
                button(
                    ("swarm-detail-answer", ix),
                    format!("Answer {question}"),
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    theme,
                )
                .on_click(cx.listener(|this, _, window, cx| this.open_swarm_plan(window, cx))),
            );
        }
        swarm_block_body(3.0, theme)
            .debug_selector(move || selector.clone())
            .py(px(8.0))
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.inset_bg())
            .child(
                div()
                    .text_color(theme.text)
                    .child(SharedString::from(format!(
                        "{} \u{00b7} {}",
                        row.req_id, row.text
                    ))),
            )
            .when(!row.reasons.is_empty(), |d| {
                d.child(line("Why", row.reasons.join("; ")))
            })
            .child(line("Tickets", tickets))
            .child(line("Commands", commands))
            .child(line("Docs", docs))
            .child(actions)
    }

    fn open_swarm_plan(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) {
        if let Some(id) = self.pinned_plan_id(&self.item_id, cx) {
            self.open_artifact(id, window, cx);
        }
    }

    fn render_quota(&self, theme: &Theme) -> Div {
        let behavior = theme.ui_style.behavior;
        let title = if behavior.labels == crate::ui_style::LabelMode::All {
            "Quota and token burn"
        } else {
            "Quota"
        };
        let mut header = swarm_block_header(title.into(), theme);
        let mut block_rows = swarm_block_body(4.0, theme);
        match &self.swarm.headroom {
            Load::Idle | Load::Loading => {
                block_rows = block_rows.child(swarm_note("Reading quota\u{2026}", theme).px_0())
            }
            Load::Failed => {
                block_rows = block_rows.child(swarm_note("Quota unavailable.", theme).px_0())
            }
            Load::Ready(headroom) => {
                let rows = quota_rows(headroom);
                if let Some((label, used)) = fullest_quota(&rows) {
                    let color = if used >= 0.8 {
                        theme.danger
                    } else if used >= 0.6 {
                        theme.warning
                    } else {
                        theme.text_muted
                    };
                    header = header
                        .child(div().flex_1())
                        .child(swarm_chip(label, color, false, theme));
                }
                let now = chrono::Utc::now();
                let mut projections = Vec::new();
                for row in &rows {
                    if let Some(note) = quota_note(row) {
                        block_rows = block_rows.child(swarm_note(note, theme).px_0());
                        continue;
                    }
                    let (_, letter) = provider_name(&row.provider);
                    let windows: Vec<QuotaWindowRow> = if row.windows.is_empty() {
                        vec![QuotaWindowRow {
                            label: row.window.clone(),
                            used: row.used,
                            resets_at: None,
                        }]
                    } else {
                        row.windows.clone()
                    };
                    for window in &windows {
                        let color = if window.used >= 0.8 {
                            theme.danger
                        } else if window.used >= 0.6 {
                            theme.warning
                        } else {
                            theme.accent
                        };
                        let reset = window.resets_at.map(|at| reset_label(at, now));
                        block_rows = block_rows.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(swarm_provider_badge(letter, theme))
                                .child(
                                    div()
                                        .flex_none()
                                        .w(px(56.0))
                                        .text_color(theme.text_muted)
                                        .truncate()
                                        .child(SharedString::from(window.label.clone())),
                                )
                                .child(swarm_meter(window.used, color, theme))
                                .child(
                                    swarm_mono(format!("{:.0}%", window.used * 100.0), theme)
                                        .flex_none()
                                        .w(px(34.0)),
                                )
                                .when(behavior.secondary_columns, |r| {
                                    r.child(
                                        div()
                                            .flex_none()
                                            .w(px(52.0))
                                            .whitespace_nowrap()
                                            .text_color(theme.text_faint)
                                            .children(reset.map(SharedString::from)),
                                    )
                                }),
                        );
                        if let Some(text) = window_projection(&row.provider, window, now) {
                            projections.push(text);
                        }
                    }
                }
                if behavior.secondary_columns {
                    block_rows = block_rows
                        .child(
                            div()
                                .pt(px(6.0))
                                .text_color(theme.text_faint)
                                .child("Burn \u{00b7} last hour"),
                        )
                        .child(
                            swarm_note("Token burn per Lead isn't reported to the app yet.", theme)
                                .px_0(),
                        );
                }
                if behavior.detail_columns {
                    for text in projections.into_iter().take(2) {
                        block_rows = block_rows.child(swarm_note(text, theme).px_0());
                    }
                }
            }
        }
        swarm_block("swarm-quota", theme)
            .child(header)
            .child(block_rows)
    }

    fn render_docs_block(&self, theme: &Theme) -> Div {
        let behavior = theme.ui_style.behavior;
        let mut header = swarm_block_header("Living docs".into(), theme);
        let body = swarm_block_body(2.0, theme);
        let body = match &self.swarm.docs {
            Load::Ready(rows) if !rows.is_empty() => {
                let docs = doc_freshness(rows);
                header = header
                    .child(div().flex_1())
                    .child(swarm_chip(
                        format!("{} fresh", docs.fresh),
                        theme.success,
                        false,
                        theme,
                    ))
                    .when(docs.owed + docs.review > 0, |h| {
                        h.child(swarm_chip(
                            format!("{} owed", docs.owed + docs.review),
                            theme.warning,
                            false,
                            theme,
                        ))
                    })
                    .when(docs.drift > 0, |h| {
                        h.child(swarm_chip(
                            format!("{} drifted", docs.drift),
                            theme.danger,
                            false,
                            theme,
                        ))
                    });
                let shown = if behavior.detail_columns { 4 } else { 3 };
                let mut body =
                    body.children(docs.attention.iter().take(shown).map(|(doc_id, status)| {
                        let (color, outline) = doc_color(Some(*status), theme);
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(div().flex_none().size(px(6.0)).rounded_full().bg(color))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(SharedString::from(doc_display(doc_id).to_owned())),
                            )
                            .child(swarm_chip(doc_status_word(*status), color, outline, theme))
                    }));
                if docs.attention.is_empty() {
                    body = body.child(swarm_note("Every Living Doc is fresh.", theme).px_0());
                } else if docs.attention.len() > shown {
                    body = body.child(
                        swarm_note(
                            format!("{} more need attention.", docs.attention.len() - shown),
                            theme,
                        )
                        .px_0(),
                    );
                }
                body
            }
            other => {
                body.child(swarm_note(docs_empty_line(other).unwrap_or_default(), theme).px_0())
            }
        };
        swarm_block("swarm-docs", theme).child(header).child(body)
    }
}

/// Guided: the spec loop's stage strip. The app has no read of the loop's
/// stage yet, so every stage is drawn neutral with a note saying so.
fn render_control_loop(theme: &Theme) -> Div {
    swarm_block("swarm-control-loop", theme)
        .child(swarm_block_header("Control loop".into(), theme))
        .child(
            swarm_block_strip(theme).children(
                SPEC_STAGES
                    .iter()
                    .map(|stage| swarm_chip(*stage, theme.text_muted, true, theme)),
            ),
        )
        .child(swarm_note(
            "The loop's stage isn't reported to the app yet.",
            theme,
        ))
}
