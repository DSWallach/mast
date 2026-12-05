//! The diff view: a project's hand-off contents as a table (ID, Gen B
//! approved, Now, Copies and what happens), opened from the Needs You card,
//! the Directives section and the compact line. A 760 px modal owned by the
//! Shell (`WorkOutlineModal::DirectiveDiff`).
//!
//! The ledger is the truth: rows, texts and copy states come from the shared
//! [`DirectivesStore`] and the diff since the approved base it loads. The
//! closing note ("What the successor was told") is computed from the set, not
//! stored.
use gpui::{
    AnyElement, Context, Entity, Focusable, SharedString, Subscription, WeakEntity, Window, div,
    prelude::*, px,
};
use mast_proto::directives::{ConflictPair, DirectiveView};

use crate::components::{ButtonSize, ButtonVariant};
use crate::composer::{ComposerInput, ComposerInputEvent};
use crate::state::AppState;
use crate::theme::Theme;
use crate::work_outline::directive_rows::{self as rows, DiffRow, Group};
use crate::work_outline::directives_model::{self as model, RowAction, Side};
use crate::work_outline::directives_store::{
    DirectivesEvent, DirectivesStore, IMPORT_KEY, Load, SurfaceId, SurfaceLease, store_for,
};

const WIDTHS: [f32; 4] = [76.0, 210.0, 210.0, 224.0];

/// One row as the table draws it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TableRow {
    /// `D-21`, or `D-7 -> D-3` when a replacer took its place.
    pub id_label: String,
    /// The wording at the approved base (`None` draws a dash).
    pub left: Option<String>,
    pub left_struck: bool,
    /// The wording now, or `- expired (<reason>)`.
    pub right: String,
    /// The row is only a proposal: its wording is shown as "Proposed: ...".
    pub proposed: bool,
}

pub(crate) fn table_row(row: &DiffRow) -> TableRow {
    let id_label = if row.group == Group::Dropped && !row.replacers.is_empty() {
        let replacers: Vec<&str> = row.replacers.iter().map(|(label, _)| label.as_str()).collect();
        format!("{} \u{2192} {}", row.label, replacers.join(", "))
    } else {
        row.label.clone()
    };
    let slug = row.view.as_ref().map(model::state_slug);
    let right = match row.group {
        Group::Dropped => match (row.replacers.first(), row.note.as_deref(), slug) {
            (Some((_, text)), _, _) => text.clone(),
            (None, Some(note), _) => match note.strip_prefix("Expired: ") {
                Some(reason) => format!("\u{2014} expired ({reason})"),
                None => format!("\u{2014} {}", note.to_lowercase()),
            },
            (None, None, Some("lapsed")) => "\u{2014} lapsed unreviewed".to_owned(),
            (None, None, Some("rejected")) => "\u{2014} rejected".to_owned(),
            (None, None, Some("superseded")) => "\u{2014} superseded".to_owned(),
            _ => "\u{2014}".to_owned(),
        },
        _ => row.text.clone(),
    };
    TableRow {
        id_label,
        left: row.old_text.clone().filter(|text| !text.is_empty()),
        left_struck: row.group == Group::Dropped,
        right,
        proposed: slug == Some("proposed"),
    }
}

/// A copy chip with the owed-update row its Dismiss removes, and the state of
/// that Dismiss in the store.
#[derive(Clone)]
struct CopyEntry {
    chip: model::CopyChip,
    owed: Option<model::OwedUpdate>,
    busy: bool,
    error: Option<String>,
}

/// Everything one table row draws, computed before any element is built.
struct Entry {
    row: DiffRow,
    table: TableRow,
    meta: Option<rows::RowMeta>,
    actions: model::RowActions,
    copies: Vec<CopyEntry>,
    busy: bool,
    error: Option<String>,
}

struct RowEdit {
    id: String,
    input: Entity<ComposerInput>,
    error: Option<String>,
    _submitted: Subscription,
}

pub(crate) struct DirectiveDiffView {
    state: Entity<AppState>,
    shell: WeakEntity<crate::shell::Shell>,
    space_id: String,
    project: String,
    store: Entity<DirectivesStore>,
    lease: SurfaceLease,
    show_carried: bool,
    edit: Option<RowEdit>,
    _subscriptions: Vec<Subscription>,
}

impl DirectiveDiffView {
    pub(crate) fn new(
        state: Entity<AppState>,
        shell: WeakEntity<crate::shell::Shell>,
        space_id: String,
        project: String,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = store_for(&state, &space_id, Some(project.as_str()), cx);
        let observation = cx.observe(&store, |_, _, cx| cx.notify());
        let finished = cx.subscribe(&store, |this: &mut Self, _, event: &DirectivesEvent, cx| {
            this.finished(event, cx)
        });
        let lease = store.update(cx, |store, cx| store.open_surface(true, cx));
        Self {
            state,
            shell,
            space_id,
            project,
            store,
            lease,
            show_carried: false,
            edit: None,
            _subscriptions: vec![observation, finished],
        }
    }

    #[cfg(test)]
    pub(crate) fn store(&self) -> Entity<DirectivesStore> {
        self.store.clone()
    }

    #[cfg(test)]
    pub(crate) fn editing(&self) -> bool {
        self.edit.is_some()
    }

    fn surface(&self) -> SurfaceId {
        self.lease.id()
    }

    /// An action of the store finished: an edit field closes only on the reply
    /// that accepted it.
    fn finished(&mut self, event: &DirectivesEvent, cx: &mut Context<Self>) {
        let DirectivesEvent::Finished { key, ok, surface } = event;
        if *surface != self.surface() {
            return;
        }
        if *ok && self.edit.as_ref().is_some_and(|edit| &edit.id == key) {
            self.edit = None;
        }
        cx.notify();
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.shell
            .update(cx, |shell, cx| shell.close_directive_diff(window, cx))
            .ok();
    }

    fn row_action(
        &mut self,
        row_id: &str,
        action: RowAction,
        targets: Vec<String>,
        row_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if action == RowAction::Edit {
            let input = rows::new_edit_input(row_text.to_owned(), cx);
            let submitted = cx.subscribe(&input, |this: &mut Self, _, event, cx| {
                if matches!(event, ComposerInputEvent::Submitted) {
                    this.save_edit(cx);
                }
            });
            let handle = input.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
            self.edit = Some(RowEdit {
                id: row_id.to_owned(),
                input,
                error: None,
                _submitted: submitted,
            });
            cx.notify();
            return;
        }
        let decisions = model::decisions_for(action, &targets, None);
        let (surface, key) = (self.surface(), row_id.to_owned());
        self.store.update(cx, |store, cx| store.review_row(surface, key, decisions, cx));
    }

    /// Cancel writes nothing.
    fn cancel_edit(&mut self, cx: &mut Context<Self>) {
        self.edit = None;
        cx.notify();
    }

    fn save_edit(&mut self, cx: &mut Context<Self>) {
        let Some(edit) = &self.edit else { return };
        let id = edit.id.clone();
        let text = edit.input.read(cx).text().to_string().trim().to_owned();
        let problem = rows::edit_problem(&text);
        if let Some(edit) = &mut self.edit {
            edit.error = problem.clone();
        }
        if problem.is_some() {
            cx.notify();
            return;
        }
        let surface = self.surface();
        let decisions = vec![model::edit_decision(&id, &text)];
        self.store.update(cx, |store, cx| store.review_row(surface, id, decisions, cx));
    }

    fn dismiss(&mut self, entry: &CopyEntry, cx: &mut Context<Self>) {
        let surface = self.surface();
        match (entry.chip.dismiss, &entry.owed) {
            (Some(model::CopyDismiss::OwedUpdate), Some(owed)) => {
                let owed = owed.clone();
                self.store.update(cx, |store, cx| store.dismiss_owed_update(surface, owed, cx));
            }
            (Some(model::CopyDismiss::Copy), _) => {
                let ids = entry.chip.copy_ids.clone();
                self.store.update(cx, |store, cx| store.dismiss_copies(surface, ids, cx));
            }
            _ => {}
        }
    }

    fn hide(&mut self, pair: &ConflictPair, cx: &mut Context<Self>) {
        self.store.update(cx, |store, cx| store.hide_conflict(pair, cx));
    }

    fn choose(&mut self, pair: ConflictPair, side: Side, cx: &mut Context<Self>) {
        let surface = self.surface();
        self.store.update(cx, |store, cx| store.choose_conflict(surface, &pair, side, cx));
    }

    /// Everything the table draws, read from the store and the app state.
    fn entries(&self, diff_rows: Vec<DiffRow>, views: &[DirectiveView], now_ms: i64, cx: &Context<Self>) -> Vec<Entry> {
        let state = self.state.read(cx);
        let store = self.store.read(cx);
        let chat_title = |id: &str| {
            state
                .chats
                .iter()
                .find(|chat| chat.id == id)
                .and_then(|chat| chat.title.clone())
        };
        let device_name = |id: &str| state.device_name(id).map_or_else(|| id.to_owned(), str::to_owned);
        let retire_capable = |id: &str| state.device_supports(id, mast_proto::capabilities::DIRECTIVE_RETIRE_V1);
        diff_rows
            .into_iter()
            .map(|row| {
                let table = table_row(&row);
                let (meta, actions, copies) = match &row.view {
                    Some(view) => {
                        let copies: Vec<CopyEntry> = model::copy_chips(view, &device_name, &retire_capable)
                            .into_iter()
                            .map(|chip| {
                                let owed = match chip.dismiss {
                                    Some(model::CopyDismiss::OwedUpdate) => chip
                                        .copy_ids
                                        .first()
                                        .and_then(|id| view.copies.iter().find(|copy| &copy.id == id))
                                        .and_then(|copy| model::owed_update_for(view, copy)),
                                    _ => None,
                                };
                                let key = model::dismiss_key(&chip, owed.as_ref());
                                CopyEntry {
                                    busy: key.as_deref().is_some_and(|key| store.is_busy(key)),
                                    error: key.as_deref().and_then(|key| store.error(key)).map(str::to_owned),
                                    chip,
                                    owed,
                                }
                            })
                            .collect();
                        (
                            Some(rows::row_meta(view, now_ms, &chat_title)),
                            model::row_actions(view, views),
                            copies,
                        )
                    }
                    None => (None, model::RowActions::default(), Vec::new()),
                };
                Entry {
                    busy: store.is_busy(&row.id),
                    error: store.error(&row.id).map(str::to_owned),
                    row,
                    table,
                    meta,
                    actions,
                    copies,
                }
            })
            .collect()
    }

    fn project_title(&self, cx: &Context<Self>) -> String {
        let state = self.state.read(cx);
        let load = state.work_outline(&self.space_id);
        load.snapshot()
            .and_then(|snapshot| snapshot.item(&self.project))
            .map(|item| item.title.clone())
            .unwrap_or_else(|| "Project".to_owned())
    }
}

fn cell(width: f32) -> gpui::Div {
    div()
        .flex_none()
        .w(px(width))
        .px(px(6.0))
        .py(px(5.0))
        .flex()
        .flex_col()
        .gap(px(2.0))
        .min_w(px(0.0))
        .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
}

fn short(id: &str) -> String {
    id.chars().take(8).collect()
}

impl Render for DirectiveDiffView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).for_popup();
        let theme = &theme;
        self.store.update(cx, |store, cx| store.watch_window_focus(window, cx));
        let project_title = self.project_title(cx);
        let (load, views, diff, base, latest, now_ms, conflicts, scan_note, scan_error) = {
            let store = self.store.read(cx);
            let diff = match store.diff() {
                Some(diff) => diff.clone(),
                None if matches!(store.load(), Load::Ready) => {
                    rows::fallback_diff(store.views(), Some(self.project.as_str()))
                }
                None => Default::default(),
            };
            (
                store.load().clone(),
                store.views().to_vec(),
                diff,
                store.approved_base().cloned(),
                store.latest_revision().cloned(),
                store.now_ms(),
                store.conflicts().into_iter().cloned().collect::<Vec<ConflictPair>>(),
                store.note(IMPORT_KEY).map(str::to_owned),
                store.error(IMPORT_KEY).map(str::to_owned),
            )
        };
        let pending = model::partition(&views).pending_count();
        let floor = model::lapse_floor(base.as_ref(), now_ms);
        let mut shown = rows::diff_rows(&diff, &views, floor);
        let carried = rows::carried_rows(&diff, &views);
        if self.show_carried {
            shown.extend(carried.iter().cloned());
        }
        let entries = self.entries(shown, &views, now_ms, cx);
        let host_can_retire = self.store.read(cx).host_can_retire(cx);

        let base_label = base.as_ref().map_or_else(|| "none".to_owned(), |base| short(&base.revision_id));
        let current_label = latest.as_ref().map_or_else(|| "now".to_owned(), |latest| short(&latest.id));
        let crumbs = format!(
            "{project_title} \u{00b7} Directives \u{00b7} {base_label} \u{2192} {current_label}{}",
            if pending > 0 { " (provisional)" } else { "" }
        );
        let base_chip = match &base {
            Some(base) => format!("gen {} \u{00b7} approved {}", base.generation, model::date_label(base.approved_at)),
            None => "no approved base".to_owned(),
        };
        let holder = latest.as_ref().and_then(|latest| latest.holder_chat_id.clone()).and_then(|chat_id| {
            self.state
                .read(cx)
                .chats
                .iter()
                .find(|chat| chat.id == chat_id)
                .and_then(|chat| chat.title.clone())
        });
        let now_chip = match (&latest, holder) {
            (Some(latest), Some(holder)) => format!("gen {} \u{00b7} {holder} \u{00b7} now", latest.generation),
            (Some(latest), None) => format!("gen {} \u{00b7} now", latest.generation),
            (None, _) => "now".to_owned(),
        };
        let mut chips = rows::diff_chips(&diff, base.as_ref(), latest.as_ref());
        chips.dropped += rows::lapsed_unlisted(&diff, &views, floor).len();
        let carried_count = carried.len();
        let show_carried = self.show_carried;

        let header = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                rows::text(crumbs, 11.0, theme.text_muted).debug_selector(|| "directive-diff-crumbs".into()),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(5.0))
                    .child(rows::chip(base_chip, theme.text_muted).debug_selector(|| "directive-diff-base-chip".into()))
                    .child(rows::chip(now_chip, theme.text_muted).debug_selector(|| "directive-diff-now-chip".into()))
                    .child(rows::chips_row(&chips, "", theme))
                    .child(div().flex_1())
                    .when_some(chips.merged, |el, merged| {
                        el.child(
                            rows::chip(format!("{merged} hand-offs merged"), theme.text_muted)
                                .debug_selector(|| "directive-chip-merged".into()),
                        )
                    })
                    .child(
                        crate::work_outline::hints::details_button(
                            "directive-diff-show-carried",
                            if show_carried { "Hide carried" } else { "Show carried" },
                            theme,
                        )
                        .debug_selector(|| "directive-diff-show-carried".into())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_carried = !this.show_carried;
                            cx.notify();
                        })),
                    )
                    .child(rows::text(format!("({carried_count})"), 10.5, theme.text_faint)),
            );

        let mut table = div().flex().flex_col().child(
            div()
                .flex()
                .bg(theme.element_hover.opacity(0.5))
                .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
                .text_color(theme.text_muted)
                .child(cell(WIDTHS[0]).child("ID"))
                .child(cell(WIDTHS[1]).child(SharedString::from(match &base {
                    Some(base) => format!("Gen {} (approved)", base.generation),
                    None => "Base".to_owned(),
                })))
                .child(cell(WIDTHS[2]).child("Now"))
                .child(cell(WIDTHS[3]).child("Copies and what happens")),
        );
        match &load {
            Load::HostTooOld(note) => {
                table = table.child(
                    rows::text(note.clone(), 11.0, theme.text_muted).debug_selector(|| "directive-diff-old-host".into()),
                );
            }
            Load::Failed(error) if entries.is_empty() => {
                table = table.child(rows::text(error.clone(), 11.0, theme.warning));
            }
            Load::Idle | Load::Loading if entries.is_empty() => {
                table = table.child(rows::text("Loading directives\u{2026}", 11.0, theme.text_faint));
            }
            _ if entries.is_empty() => {
                table = table.child(rows::text("Nothing changed since the approved base", 11.0, theme.text_muted));
            }
            _ => {}
        }
        for entry in &entries {
            table = table.child(self.render_entry(entry, theme, cx));
        }

        let note = model::successor_note(&views);
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(table)
            .child(
                div()
                    .px(px(10.0))
                    .py(px(6.0))
                    .border_l_2()
                    .border_color(theme.accent)
                    .bg(theme.element_hover.opacity(0.5))
                    .debug_selector(|| "directive-diff-note".into())
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(rows::text("What the successor was told", 10.5, theme.text_muted).font_weight(gpui::FontWeight::SEMIBOLD))
                    .child(rows::text(note, 11.5, theme.text)),
            )
            .child(
                rows::text("Live chats get this at their next turn", 10.5, theme.text_faint)
                    .debug_selector(|| "directive-diff-live-chats".into()),
            );
        for (ix, pair) in conflicts.iter().enumerate() {
            let key = format!("conflict:{}", model::conflict_key(pair));
            let (note, error) = {
                let store = self.store.read(cx);
                (store.note(&key).map(str::to_owned), store.error(&key).map(str::to_owned))
            };
            body = body.child(rows::conflict_block(
                pair,
                ix,
                "directive-diff-conflict",
                note,
                error,
                theme,
                cx,
                |this: &mut Self, pair, side, cx| this.choose(pair, side, cx),
                |this: &mut Self, pair, cx| this.hide(&pair, cx),
            ));
        }
        let scan = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .child(
                crate::components::button_disabled(
                    "directive-diff-scan",
                    "Scan for directives",
                    ButtonVariant::Secondary,
                    ButtonSize::Sm,
                    theme,
                    !host_can_retire,
                )
                .debug_selector(|| "directive-diff-scan".into())
                .when(host_can_retire, |el| {
                    el.on_click(cx.listener(|this, _, _, cx| {
                        let surface = this.surface();
                        this.store.update(cx, |store, cx| store.import(surface, cx));
                    }))
                }),
            )
            .when_some(scan_note, |el, note| {
                el.child(rows::text(note, 11.0, theme.text_muted).debug_selector(|| "directive-diff-scan-note".into()))
            })
            .when_some(scan_error, |el, error| el.child(rows::text(error, 11.0, theme.warning)));
        body = body.child(scan);

        crate::popover::dialog_card(theme)
            .w(px(760.0))
            .debug_selector(|| "directive-diff-dialog".into())
            .gap(px(10.0))
            .child(header)
            .children(crate::components::explainer(&crate::guided_help::DIRECTIVE_DIFF, theme, cx))
            .child(
                div()
                    .id("directive-diff-scroll")
                    .max_h(px(520.0))
                    .overflow_y_scroll()
                    .debug_selector(|| "directive-diff-scroll-area".into())
                    .child(body),
            )
            .child(
                div().flex().justify_end().child(
                    crate::work_outline::hints::details_button("directive-diff-close", "Close", theme)
                        .debug_selector(|| "directive-diff-close".into())
                        .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                ),
            )
    }
}

impl DirectiveDiffView {
    fn render_entry(&mut self, entry: &Entry, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let base = format!("directive-diff-row-{}", entry.row.label);
        let editing = self
            .edit
            .as_ref()
            .filter(|edit| edit.id == entry.row.id)
            .map(|edit| (edit.input.clone(), edit.error.clone()));
        let table = &entry.table;
        let left = match &table.left {
            Some(text) => {
                let line = rows::text(text.clone(), 11.5, theme.text_muted);
                if table.left_struck { line.line_through() } else { line }
            }
            None => rows::text("\u{2014}", 11.5, theme.text_faint),
        };
        let mut right = cell(WIDTHS[2]);
        match &editing {
            Some((input, problem)) => {
                right = right.child(rows::edit_field(
                    &base,
                    input,
                    problem.clone(),
                    theme,
                    cx,
                    |this: &mut Self, cx| this.save_edit(cx),
                    |this: &mut Self, cx| this.cancel_edit(cx),
                ));
            }
            None => {
                let text = if table.proposed {
                    format!("Proposed: {}", table.right)
                } else {
                    table.right.clone()
                };
                right = right.child(rows::text(text, 11.5, theme.text));
            }
        }
        if let Some(meta) = &entry.meta {
            let state_selector = format!("{base}-state-{}", meta.slug);
            let timer_selector = format!("{base}-timer");
            let mut line = div().flex().flex_wrap().items_center().gap(px(4.0)).child(
                div()
                    .debug_selector(move || state_selector)
                    .child(rows::chip(meta.state, theme.text_muted)),
            );
            if let Some(timer) = &meta.timer {
                line = line.child(
                    rows::chip(timer.text.clone(), rows::timer_color(timer.kind, theme))
                        .debug_selector(move || timer_selector),
                );
            }
            right = right.child(line);
        }
        if editing.is_none() && !entry.actions.buttons.is_empty() {
            let (row_id, row_text) = (
                entry.row.id.clone(),
                entry.row.view.as_ref().map(|view| view.text.clone()).unwrap_or_default(),
            );
            right = right.child(rows::row_buttons(
                &base,
                &entry.actions,
                entry.busy,
                theme,
                cx,
                move |this: &mut Self, action, targets, window, cx| {
                    this.row_action(&row_id, action, targets, &row_text, window, cx)
                },
            ));
        }
        if let Some(error) = &entry.error {
            right = right.child(
                rows::text(error.clone(), 11.0, theme.warning).debug_selector({
                    let selector = format!("{base}-error");
                    move || selector
                }),
            );
        }

        let mut copies = cell(WIDTHS[3]);
        if entry.copies.is_empty() {
            let hint = match entry.row.view.as_ref().map(model::state_slug) {
                Some("proposed") => "Not in force until accepted",
                _ if entry.row.group == Group::New => "No copies yet",
                _ => "No copies",
            };
            copies = copies.child(rows::text(hint, 10.5, theme.text_faint));
        }
        for (chip_ix, copy) in entry.copies.iter().enumerate() {
            let mut line = div().flex().flex_wrap().items_center().gap(px(4.0));
            if !copy.chip.locator.is_empty() {
                line = line.child(
                    rows::text(copy.chip.locator.clone(), 10.0, theme.text_faint)
                        .font_family(theme.font_mono.clone()),
                );
            }
            line = line.child(rows::chip(copy.chip.label.clone(), rows::chip_color(copy.chip.tone, theme)));
            if copy.chip.dismiss.is_some() {
                let dismiss_id = format!("{base}-dismiss-{chip_ix}");
                let owned = copy.clone();
                line = line.child(rows::dismiss_button(
                    dismiss_id.clone(),
                    copy.busy,
                    theme,
                    cx,
                    move |this: &mut Self, cx| this.dismiss(&owned, cx),
                ));
                if let Some(error) = &copy.error {
                    let selector = format!("{dismiss_id}-error");
                    line = line.child(rows::text(error.clone(), 10.5, theme.warning).debug_selector(move || selector));
                }
            }
            copies = copies.child(line);
        }
        div()
            .debug_selector({
                let selector = base;
                move || selector
            })
            .flex()
            .items_start()
            .border_t_1()
            .border_color(theme.border)
            .child(
                cell(WIDTHS[0])
                    .font_family(theme.font_mono.clone())
                    .text_color(theme.text_muted)
                    .child(SharedString::from(table.id_label.clone())),
            )
            .child(cell(WIDTHS[1]).child(left))
            .child(right)
            .child(copies)
            .into_any_element()
    }
}

#[cfg(test)]
#[path = "directive_diff_tests.rs"]
mod tests;
