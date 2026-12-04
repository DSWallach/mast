//! The Directives section of Work Item Details (and of the Space root): the
//! project's directive set as a table (ID, Kind, Directive, Source and since),
//! with each row's actions on hover, the retired rows behind a disclosure, the
//! "Which holds?" pairs, copy-state chips with their Dismiss buttons, the
//! per-project "Skip review" rule, and Open diff. A child module of
//! `details_panel`, so it uses the surface's private state directly.
//!
//! The ledger is the truth: every row, label and timer comes from the shared
//! [`DirectivesStore`]. The section is collapsible and never forced open; it
//! opens for the session (not stored) once per page open when the project has
//! rows to review and the user has no stored choice for it.
use std::collections::{HashMap, HashSet};

use gpui::{AnyElement, Context, Entity, Focusable, Hsla, SharedString, Subscription, Window, div, prelude::*, px};
use mast_proto::directives::{ConflictPair, DirectiveView};
use mast_proto::{WorkItemView, WorkOutlineSnapshot};

use super::{DetailsEvent, WorkItemDetails};
use crate::components::{SummaryChip, SummaryTone};
use crate::composer::{ComposerInput, ComposerInputEvent};
use crate::theme::Theme;
use crate::work_outline::directive_rows as rows;
use crate::work_outline::directives_model::{self as model, ChipTone, RowAction, Side};
use crate::work_outline::directives_store::{
    AUTO_ACCEPT_KEY, CardInfo, DirectivesEvent, DirectivesStore, IMPORT_KEY, Load, SurfaceLease,
    store_for,
};
use crate::work_outline::section_summaries;

impl WorkItemDetails {
    /// R20 route 2: the header chip of a project with an open directive
    /// review card, `Directives: 4 to review · confirms 5h` (no countdown in
    /// Compact). It reveals the Directives section. `None` without a card.
    pub(super) fn render_directive_chip(
        &self,
        item: &WorkItemView,
        snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let card = crate::work_outline::directive_routes::project_cards(&self.space_id, snapshot)
            .find(|card| card.project_id == item.id)?;
        let summary = crate::work_outline::directive_routes::DirectiveSummary::of([&card]);
        let countdown = !theme.ui_style.behavior.status_bar;
        let label = summary.chip_label(chrono::Utc::now().timestamp_millis(), countdown)?;
        Some(
            crate::components::directive_review_chip("work-item-directives-chip", label, theme)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.reveal_section("directives", cx);
                    cx.notify();
                }))
                .into_any_element(),
        )
    }
}

/// Rows shown before "Show all N".
pub(crate) const COLLAPSED_ROWS: usize = 4;

/// An open inline edit of one row.
pub(crate) struct RowEdit {
    id: String,
    input: Entity<ComposerInput>,
    error: Option<String>,
    _submitted: Subscription,
}

/// The section's state on one page (a new page starts it afresh).
#[derive(Default)]
pub(crate) struct DirectivesDetailsState {
    store: Option<Entity<DirectivesStore>>,
    lease: Option<SurfaceLease>,
    subscriptions: Vec<Subscription>,
    show_all: bool,
    retired_open: bool,
    edit: Option<RowEdit>,
    /// The once-per-page-open reveal has been decided.
    revealed: bool,
}

impl DirectivesDetailsState {
    #[cfg(test)]
    pub(crate) fn store(&self) -> Option<Entity<DirectivesStore>> {
        self.store.clone()
    }

    #[cfg(test)]
    pub(crate) fn revealed(&self) -> bool {
        self.revealed
    }
}

/// How a row's state dot is coloured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dot {
    InForce,
    Provisional,
    Off,
}

/// A copy chip with the owed-update row its Dismiss removes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RowChip {
    pub chip: model::CopyChip,
    pub owed: Option<model::OwedUpdate>,
}

/// Everything one row draws, computed from the ledger and nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RowModel {
    pub id: String,
    pub label: String,
    pub kind: &'static str,
    pub text: String,
    pub slug: &'static str,
    pub state: &'static str,
    pub source: String,
    pub since: String,
    pub timer: Option<model::TimerChip>,
    pub expiry: Option<String>,
    pub actions: model::RowActions,
    pub chips: Vec<RowChip>,
    pub busy: bool,
    pub error: Option<String>,
}

/// What a row needs from outside the ledger.
pub(crate) struct RowEnv<'a> {
    pub now_ms: i64,
    pub chat_title: &'a dyn Fn(&str) -> Option<String>,
    pub item_title: &'a dyn Fn(&str) -> Option<String>,
    pub device_name: &'a dyn Fn(&str) -> String,
    pub retire_capable: &'a dyn Fn(&str) -> bool,
}

/// The row of `view` in the set `views`.
pub(crate) fn row_model(view: &DirectiveView, views: &[DirectiveView], env: &RowEnv<'_>) -> RowModel {
    let chat = match &view.source {
        mast_proto::directives::DirectiveSource::Agent { chat_id } => (env.chat_title)(chat_id.as_str()),
        _ => None,
    };
    let chips = model::copy_chips(view, env.device_name, env.retire_capable)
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
            RowChip { chip, owed }
        })
        .collect();
    RowModel {
        id: view.id.clone(),
        label: view.label.clone(),
        kind: view.kind.as_str(),
        text: view.text.clone(),
        slug: model::state_slug(view),
        state: model::state_label(view),
        source: model::source_label(&view.source, chat.as_deref()),
        since: model::date_label(view.created_at),
        timer: model::timer_for(view, env.now_ms),
        expiry: model::expiry_text(view, &chrono::Local, env.item_title),
        actions: model::row_actions(view, views),
        chips,
        busy: false,
        error: None,
    }
}

/// Rows shown in the table: pending first, then in force; retired rows live
/// behind the "Retired (N)" disclosure.
pub(crate) fn visible_and_retired(views: &[DirectiveView]) -> (Vec<&DirectiveView>, Vec<&DirectiveView>) {
    let parts = model::partition(views);
    let mut visible = parts.provisional.clone();
    visible.extend(parts.proposed.iter().copied());
    visible.extend(parts.in_force.iter().copied());
    (visible, parts.retired)
}

/// The rows to draw: all of them, or the first [`COLLAPSED_ROWS`].
pub(crate) fn shown_count(total: usize, show_all: bool) -> usize {
    if show_all { total } else { total.min(COLLAPSED_ROWS) }
}

/// The summary chips of the closed section for a load state.
pub(crate) fn summary_for(load: &Load, views: &[DirectiveView], latest_revision: Option<&str>) -> Vec<SummaryChip> {
    match load {
        Load::HostTooOld(_) => vec![SummaryChip::new("update needed", SummaryTone::Warning)],
        Load::Idle | Load::Loading if views.is_empty() => Vec::new(),
        Load::Failed(_) if views.is_empty() => vec![SummaryChip::new("unavailable", SummaryTone::Warning)],
        _ => {
            let parts = model::partition(views);
            section_summaries::directives_summary(
                parts.in_force.len(),
                parts.provisional.len(),
                parts.proposed.len(),
                latest_revision,
            )
        }
    }
}

fn text(label: impl Into<SharedString>, size: f32, color: Hsla) -> gpui::Div {
    div()
        .text_size(crate::typography::ui_rems(size))
        .text_color(color)
        .child(label.into())
}

fn chip(label: impl Into<SharedString>, color: Hsla) -> gpui::Div {
    rows::chip(label, color)
}

fn tone_color(tone: SummaryTone, theme: &Theme) -> Hsla {
    match tone {
        SummaryTone::Neutral => theme.text_muted,
        SummaryTone::Attention => theme.accent,
        SummaryTone::Success => theme.success,
        SummaryTone::Warning => theme.warning,
    }
}

fn chip_color(tone: ChipTone, theme: &Theme) -> Hsla {
    match tone {
        ChipTone::Neutral => theme.text_muted,
        ChipTone::Good => theme.success,
        ChipTone::Warn => theme.warning,
        ChipTone::Bad => theme.danger,
    }
}

fn dot_of(slug: &str) -> Dot {
    match slug {
        "active" => Dot::InForce,
        "provisional" => Dot::Provisional,
        _ => Dot::Off,
    }
}

impl WorkItemDetails {
    /// The shared store of this page's set, opened once for this page.
    fn directives_store(&mut self, project: Option<&str>, cx: &mut Context<Self>) -> Entity<DirectivesStore> {
        if let Some(store) = &self.directives.store {
            return store.clone();
        }
        let store = store_for(&self.state, &self.space_id, project, cx);
        let observation = cx.observe(&store, |_, _, cx| cx.notify());
        let finished = cx.subscribe(&store, |this: &mut Self, _, event: &DirectivesEvent, cx| {
            this.directives_finished(event, cx)
        });
        let lease = store.update(cx, |store, cx| store.open_surface(false, cx));
        self.directives.store = Some(store.clone());
        self.directives.lease = Some(lease);
        self.directives.subscriptions = vec![observation, finished];
        store
    }

    /// An action of this page's store finished: an edit field closes only on
    /// the reply that accepted it.
    fn directives_finished(&mut self, event: &DirectivesEvent, cx: &mut Context<Self>) {
        let DirectivesEvent::Finished { key, ok, surface } = event;
        if self.directives.lease.as_ref().map(SurfaceLease::id) != Some(*surface) {
            return;
        }
        if *ok && self.directives.edit.as_ref().is_some_and(|edit| &edit.id == key) {
            self.directives.edit = None;
        }
        cx.notify();
    }

    fn directives_surface(&self) -> Option<crate::work_outline::directives_store::SurfaceId> {
        self.directives.lease.as_ref().map(SurfaceLease::id)
    }

    fn begin_directive_edit(&mut self, id: String, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| {
            ComposerInput::with_context("Directive", crate::composer::PALETTE_SEARCH_CONTEXT, cx)
                .with_single_line()
                .with_text_metrics(12.0, 18.0)
        });
        input.update(cx, |input, cx| input.set_text(text, cx));
        let submitted = cx.subscribe(&input, |this: &mut Self, _, event, cx| {
            if matches!(event, ComposerInputEvent::Submitted) {
                this.save_directive_edit(cx);
            }
        });
        let handle = input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        self.directives.edit = Some(RowEdit {
            id,
            input,
            error: None,
            _submitted: submitted,
        });
        cx.notify();
    }

    pub(super) fn cancel_directive_edit(&mut self, cx: &mut Context<Self>) {
        self.directives.edit = None;
        cx.notify();
    }

    /// Save sends one `edit` decision (which also approves a pending row). The
    /// field closes when the reply says it applied.
    fn save_directive_edit(&mut self, cx: &mut Context<Self>) {
        let Some(edit) = &self.directives.edit else { return };
        let id = edit.id.clone();
        let text = edit.input.read(cx).text().to_string().trim().to_owned();
        let problem = if text.is_empty() {
            Some("Write the directive first".to_owned())
        } else if text.chars().count() > model::EDIT_MAX_CHARS {
            Some(format!("Directives are limited to {} characters", model::EDIT_MAX_CHARS))
        } else {
            None
        };
        if let Some(edit) = &mut self.directives.edit {
            edit.error = problem.clone();
        }
        if problem.is_some() {
            cx.notify();
            return;
        }
        let (Some(store), Some(surface)) = (self.directives.store.clone(), self.directives_surface()) else {
            return;
        };
        let decisions = vec![model::edit_decision(&id, &text)];
        store.update(cx, |store, cx| store.review_row(surface, id, decisions, cx));
    }

    fn directive_row_action(
        &mut self,
        row_id: String,
        action: RowAction,
        targets: Vec<String>,
        row_text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if action == RowAction::Edit {
            self.begin_directive_edit(row_id, row_text, window, cx);
            return;
        }
        let (Some(store), Some(surface)) = (self.directives.store.clone(), self.directives_surface()) else {
            return;
        };
        let decisions = model::decisions_for(action, &targets, None);
        store.update(cx, |store, cx| store.review_row(surface, row_id, decisions, cx));
    }

    fn dismiss_directive_chip(&mut self, chip: &RowChip, cx: &mut Context<Self>) {
        let (Some(store), Some(surface)) = (self.directives.store.clone(), self.directives_surface()) else {
            return;
        };
        match (chip.chip.dismiss, &chip.owed) {
            (Some(model::CopyDismiss::OwedUpdate), Some(owed)) => {
                let owed = owed.clone();
                store.update(cx, |store, cx| store.dismiss_owed_update(surface, owed, cx));
            }
            (Some(model::CopyDismiss::Copy), _) => {
                let ids = chip.chip.copy_ids.clone();
                store.update(cx, |store, cx| store.dismiss_copies(surface, ids, cx));
            }
            _ => {}
        }
    }

    fn choose_directive_conflict(&mut self, pair: ConflictPair, side: Side, cx: &mut Context<Self>) {
        let (Some(store), Some(surface)) = (self.directives.store.clone(), self.directives_surface()) else {
            return;
        };
        store.update(cx, |store, cx| store.choose_conflict(surface, &pair, side, cx));
    }

    /// Hide a "Which holds?" pair for this session.
    fn hide_directive_conflict(&mut self, pair: &ConflictPair, cx: &mut Context<Self>) {
        if let Some(store) = self.directives.store.clone() {
            store.update(cx, |store, cx| store.hide_conflict(pair, cx));
        }
    }

    /// Reload the page's directives whenever its window is activated again.
    pub(super) fn watch_directives_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(store) = self.directives.store.clone() {
            store.update(cx, |store, cx| store.watch_window_focus(window, cx));
        }
    }

    /// An inline edit field is open (Escape closes it before the page).
    pub(super) fn directive_edit_open(&self) -> bool {
        self.directives.edit.is_some()
    }

    /// The Directives section. `item` is the project, or `None` on the Space
    /// root; a plain item has none.
    pub(super) fn render_directives_section(
        &mut self,
        item: Option<&WorkItemView>,
        snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let project = match item {
            Some(item) if item.is_project => Some(item.id.clone()),
            Some(_) => return None,
            None => None,
        };
        let store = self.directives_store(project.as_deref(), cx);
        let card = project.as_deref().and_then(|project| model::card_request(snapshot, project)).map(|request| CardInfo {
            id: request.id.clone(),
            signature: model::card_signature(request),
        });
        store.update(cx, |store, cx| store.note_card(card, cx));

        let (load, views, latest, now_ms, busy, errors, conflicts, import_note, import_error, auto_error) = {
            let store = store.read(cx);
            let views = store.views().to_vec();
            let busy: HashSet<String> = views.iter().filter(|view| store.is_busy(&view.id)).map(|view| view.id.clone()).collect();
            let errors: HashMap<String, String> = views
                .iter()
                .filter_map(|view| store.error(&view.id).map(|error| (view.id.clone(), error.to_owned())))
                .collect();
            (
                store.load().clone(),
                views,
                store.latest_revision().map(|revision| revision.id.clone()),
                store.now_ms(),
                busy,
                errors,
                store.conflicts().into_iter().cloned().collect::<Vec<ConflictPair>>(),
                store.note(IMPORT_KEY).map(str::to_owned),
                store.error(IMPORT_KEY).map(str::to_owned),
                store.error(AUTO_ACCEPT_KEY).map(str::to_owned),
            )
        };
        let auto_accept = item.is_some_and(|item| item.directive_auto_accept);
        store.update(cx, |store, _| store.note_auto_accept(auto_accept));
        let skip_busy = store.read(cx).is_busy(AUTO_ACCEPT_KEY);

        let (visible, retired) = visible_and_retired(&views);
        let pending = model::partition(&views).pending_count();
        let rows: Vec<RowModel> = {
            let state = self.state.read(cx);
            let chats = &self.chats;
            let chat_title = |id: &str| chats.iter().find(|chat| chat.id == id).map(|chat| chat.title.clone());
            let item_title = |id: &str| snapshot.item(id).map(|item| item.title.clone());
            let device_name = |id: &str| state.device_name(id).map_or_else(|| id.to_owned(), str::to_owned);
            let retire_capable = |id: &str| state.device_supports(id, mast_proto::capabilities::DIRECTIVE_RETIRE_V1);
            let env = RowEnv {
                now_ms,
                chat_title: &chat_title,
                item_title: &item_title,
                device_name: &device_name,
                retire_capable: &retire_capable,
            };
            visible
                .iter()
                .chain(retired.iter())
                .map(|view| {
                    let mut row = row_model(view, &views, &env);
                    row.busy = busy.contains(&view.id);
                    row.error = errors.get(&view.id).cloned();
                    row
                })
                .collect()
        };
        let visible_count = visible.len();
        let retired_rows: Vec<RowModel> = rows[visible_count..].to_vec();
        let visible_rows: Vec<RowModel> = rows[..visible_count].to_vec();

        let ready = matches!(load, Load::Ready);
        if project.is_some() && ready && pending > 0 && !self.directives.revealed {
            self.directives.revealed = true;
            let dir = self.state.read(cx).data_dir.clone();
            self.sections.ensure_loaded(dir.as_deref());
            let kind = self.detail_kind();
            if self.sections.choice(kind, "directives").is_none() {
                self.reveal_section("directives", cx);
            }
        }

        let summary = summary_for(&load, &views, latest.as_deref());
        let chips = summary.clone();
        let space_id = self.space_id.clone();
        let diff_project = project.clone();
        let is_project = project.is_some();
        let section = self.section("directives", "Directives", summary, false, theme, cx, move |this, cx| {
            let mut body = crate::components::outline_detail_section(theme);
            match &load {
                Load::HostTooOld(note) => {
                    return body
                        .child(text(note.clone(), 11.0, theme.text_muted).debug_selector(|| "directives-old-host".into()))
                        .into_any_element();
                }
                Load::Idle | Load::Loading if visible_rows.is_empty() && retired_rows.is_empty() => {
                    return body.child(text("Loading directives\u{2026}", 11.0, theme.text_faint)).into_any_element();
                }
                Load::Failed(error) if visible_rows.is_empty() && retired_rows.is_empty() => {
                    return body
                        .child(text(error.clone(), 11.0, theme.warning).debug_selector(|| "directives-error".into()))
                        .into_any_element();
                }
                _ => {}
            }
            body = body.child(
                div()
                    .debug_selector(|| "directives-chips".into())
                    .flex()
                    .flex_wrap()
                    .gap(px(4.0))
                    .children(chips.iter().map(|summary| chip(summary.label.clone(), tone_color(summary.tone, theme)))),
            );
            if let Load::Failed(error) = &load {
                body = body.child(text(error.clone(), 11.0, theme.warning));
            }
            if visible_rows.is_empty() && retired_rows.is_empty() {
                body = body.child(text("No directives yet.", 11.5, theme.text_muted));
            }
            let shown = shown_count(visible_rows.len(), this.directives.show_all);
            for (ix, row) in visible_rows.iter().take(shown).enumerate() {
                body = body.child(this.render_directive_row(row, ix, theme, cx));
            }
            if visible_rows.len() > shown {
                let total = visible_rows.len();
                body = body.child(
                    div().flex().child(
                        crate::components::outline_small_button("directives-show-all", format!("Show all {total}"), theme)
                            .debug_selector(|| "directives-show-all".into())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.directives.show_all = true;
                                cx.notify();
                            })),
                    ),
                );
            }
            let mut buttons = crate::components::outline_action_row(theme).flex_wrap();
            if !retired_rows.is_empty() {
                let open = this.directives.retired_open;
                buttons = buttons.child(
                    crate::components::outline_small_button(
                        "directives-retired-toggle",
                        format!("Retired ({})", retired_rows.len()),
                        theme,
                    )
                    .debug_selector(|| "directives-retired-toggle".into())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.directives.retired_open = !open;
                        cx.notify();
                    })),
                );
            }
            if is_project && !this.embedded {
                let space_id = space_id.clone();
                let project_id = diff_project.clone().unwrap_or_default();
                buttons = buttons.child(
                    crate::work_outline::hints::details_button("directives-open-diff", "Open diff", theme)
                        .debug_selector(|| "directives-open-diff".into())
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(DetailsEvent::OpenDirectiveDiff {
                                space_id: space_id.clone(),
                                item_id: project_id.clone(),
                            })
                        })),
                );
            }
            let empty = visible_rows.is_empty() && retired_rows.is_empty();
            if empty || !is_project {
                buttons = buttons.child(
                    crate::work_outline::hints::details_button("directives-scan", "Scan for directives", theme)
                        .debug_selector(|| "directives-scan".into())
                        .on_click(cx.listener(|this, _, _, cx| {
                            let (Some(store), Some(surface)) = (this.directives.store.clone(), this.directives_surface()) else {
                                return;
                            };
                            store.update(cx, |store, cx| store.import(surface, cx));
                        })),
                );
            }
            body = body.child(buttons);
            if let Some(note) = &import_note {
                body = body.child(text(note.clone(), 11.0, theme.text_muted).debug_selector(|| "directives-scan-note".into()));
            }
            if let Some(error) = &import_error {
                body = body.child(text(error.clone(), 11.0, theme.warning));
            }
            if !visible_rows.is_empty() || !retired_rows.is_empty() {
                body = body.child(text("Undo any change from its row", 10.5, theme.text_faint));
            }
            if this.directives.retired_open {
                for (ix, row) in retired_rows.iter().enumerate() {
                    body = body.child(this.render_directive_row(row, visible_rows.len() + ix, theme, cx));
                }
            }
            for (ix, pair) in conflicts.iter().enumerate() {
                body = body.child(this.render_conflict_pair(pair, ix, theme, cx));
            }
            if is_project {
                body = body.child(this.render_skip_review(auto_accept, skip_busy, auto_error.clone(), theme, cx));
            }
            body.into_any_element()
        });
        Some(
            crate::components::outline_section("work-item-directives", theme)
                .child(section)
                .into_any_element(),
        )
    }

    fn render_directive_row(&mut self, row: &RowModel, ix: usize, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let group: SharedString = format!("directives-row-group-{ix}").into();
        let base = format!("directives-row-{}", row.label);
        let editing = self
            .directives
            .edit
            .as_ref()
            .filter(|edit| edit.id == row.id)
            .map(|edit| (edit.input.clone(), edit.error.clone()));
        let dot_color = match dot_of(row.slug) {
            Dot::InForce => theme.success,
            Dot::Provisional => theme.warning,
            Dot::Off => theme.text_faint,
        };
        let state_selector = format!("{base}-state-{}", row.slug);
        let mut actions = div()
            .flex()
            .flex_none()
            .gap(px(4.0))
            .opacity(0.0)
            .group_hover(group.clone(), |style| style.opacity(1.0));
        if editing.is_none() {
            for button in &row.actions.buttons {
                let id: SharedString = format!("{base}-{}", button.action.selector_suffix()).into();
                let selector = id.to_string();
                let (row_id, action, targets, row_text) =
                    (row.id.clone(), button.action, button.targets.clone(), row.text.clone());
                let busy = row.busy;
                actions = actions.child(
                    crate::components::button_disabled(
                        id,
                        button.label,
                        crate::components::ButtonVariant::Secondary,
                        crate::components::ButtonSize::Sm,
                        theme,
                        busy,
                    )
                    .debug_selector(move || selector)
                    .when(!busy, |el| {
                        el.on_click(cx.listener(move |this, _, window, cx| {
                            this.directive_row_action(
                                row_id.clone(),
                                action,
                                targets.clone(),
                                row_text.clone(),
                                window,
                                cx,
                            )
                        }))
                    }),
                );
            }
        }
        let body: AnyElement = match &editing {
            Some((input, error)) => {
                let save_selector = format!("{base}-save");
                let cancel_selector = format!("{base}-cancel");
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(crate::components::outline_input_frame(input, theme))
                    .child(
                        div()
                            .flex()
                            .gap(px(6.0))
                            .child(
                                crate::work_outline::hints::details_button(
                                    SharedString::from(save_selector.clone()),
                                    "Save",
                                    theme,
                                )
                                .debug_selector(move || save_selector)
                                .on_click(cx.listener(|this, _, _, cx| this.save_directive_edit(cx))),
                            )
                            .child(
                                crate::work_outline::hints::details_button(
                                    SharedString::from(cancel_selector.clone()),
                                    "Cancel",
                                    theme,
                                )
                                .debug_selector(move || cancel_selector)
                                .on_click(cx.listener(|this, _, _, cx| this.cancel_directive_edit(cx))),
                            ),
                    )
                    .when_some(error.clone(), |el, error| el.child(text(error, 11.0, theme.warning)))
                    .into_any_element()
            }
            None => text(row.text.clone(), 11.5, theme.text)
                .flex_1()
                .min_w(px(0.0))
                .into_any_element(),
        };
        let mut meta = div().flex().flex_wrap().items_center().gap(px(6.0)).pl(px(52.0));
        meta = meta.child(text(format!("{} \u{00b7} {}", row.source, row.since), 10.5, theme.text_muted));
        meta = meta.child(text(row.state, 10.5, theme.text_faint));
        if let Some(timer) = &row.timer {
            let color = match timer.kind {
                model::TimerKind::Provisional | model::TimerKind::Proposed => theme.accent,
                model::TimerKind::Confirmed => theme.success,
                model::TimerKind::Lapsed => theme.warning,
                model::TimerKind::Expires => theme.text_muted,
            };
            meta = meta.child(chip(timer.text.clone(), color).debug_selector({
                let selector = format!("{base}-timer");
                move || selector
            }));
        }
        if let Some(expiry) = &row.expiry
            && row.timer.as_ref().is_none_or(|timer| timer.kind != model::TimerKind::Expires)
        {
            meta = meta.child(text(expiry.clone(), 10.5, theme.text_muted));
        }
        if row.actions.already_instruction {
            meta = meta.child(text("already an instruction", 10.5, theme.text_faint));
        }
        let mut chip_row = div().flex().flex_wrap().items_center().gap(px(6.0)).pl(px(52.0));
        for (chip_ix, row_chip) in row.chips.iter().enumerate() {
            let color = chip_color(row_chip.chip.tone, theme);
            let mut one = div().flex().items_center().gap(px(4.0));
            if !row_chip.chip.locator.is_empty() {
                one = one.child(text(row_chip.chip.locator.clone(), 10.0, theme.text_faint));
            }
            one = one.child(chip(row_chip.chip.label.clone(), color));
            if row_chip.chip.dismiss.is_some() {
                let dismiss_id = format!("{base}-dismiss-{chip_ix}");
                let key = model::dismiss_key(&row_chip.chip, row_chip.owed.as_ref());
                let (busy, dismiss_error) = match (&key, &self.directives.store) {
                    (Some(key), Some(store)) => {
                        let store = store.read(cx);
                        (store.is_busy(key), store.error(key).map(str::to_owned))
                    }
                    _ => (false, None),
                };
                let owned = row_chip.clone();
                one = one.child(rows::dismiss_button(dismiss_id.clone(), busy, theme, cx, move |this: &mut Self, cx| {
                    this.dismiss_directive_chip(&owned, cx)
                }));
                if let Some(error) = dismiss_error {
                    let selector = format!("{dismiss_id}-error");
                    one = one.child(text(error, 10.5, theme.warning).debug_selector(move || selector));
                }
            }
            chip_row = chip_row.child(one);
        }
        let error = row.error.clone();
        let error_selector = format!("{base}-error");
        div()
            .id(SharedString::from(format!("directives-row-at-{ix}")))
            .group(group)
            .debug_selector({
                let selector = base;
                move || selector
            })
            .flex()
            .flex_col()
            .gap(px(2.0))
            .py(px(3.0))
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex_none()
                            .w(px(46.0))
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .debug_selector(move || state_selector)
                                    .size(px(7.0))
                                    .flex_none()
                                    .rounded_full()
                                    .bg(dot_color),
                            )
                            .child(text(row.label.clone(), 10.5, theme.text_muted)),
                    )
                    .child(text(row.kind, 10.0, theme.text_faint).flex_none().w(px(52.0)))
                    .child(body)
                    .child(actions),
            )
            .child(meta)
            .when(!row.chips.is_empty(), |el| el.child(chip_row))
            .when_some(error, |el, error| {
                el.child(
                    text(error, 11.0, theme.warning)
                        .pl(px(52.0))
                        .debug_selector(move || error_selector),
                )
            })
            .into_any_element()
    }

    /// "Which holds?": two statements that may contradict, and one button per side.
    fn render_conflict_pair(&mut self, pair: &ConflictPair, ix: usize, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let side = |side: &mast_proto::directives::ConflictSide| {
            let origin = side.locator.clone().filter(|locator| !locator.is_empty());
            let label = if side.label.is_empty() { "instruction".to_owned() } else { side.label.clone() };
            let mut line = div().flex().flex_col().gap(px(1.0)).flex_1().min_w(px(0.0));
            line = line.child(text(side.text.clone(), 11.5, theme.text));
            line.child(text(
                match origin {
                    Some(origin) => format!("{label} \u{00b7} {origin}"),
                    None => label,
                },
                10.0,
                theme.text_faint,
            ))
        };
        let pick = |which: Side, name: &'static str| {
            let selector = format!("directives-conflict-{ix}-{name}");
            let owned = pair.clone();
            crate::components::outline_small_button(selector.clone(), "Keep this", theme)
                .debug_selector(move || selector)
                .on_click(cx.listener(move |this, _, _, cx| this.choose_directive_conflict(owned.clone(), which, cx)))
        };
        let note_key = format!("conflict:{}", model::conflict_key(pair));
        let note = self
            .directives
            .store
            .as_ref()
            .and_then(|store| store.read(cx).note(&note_key).map(str::to_owned));
        let error = self
            .directives
            .store
            .as_ref()
            .and_then(|store| store.read(cx).error(&note_key).map(str::to_owned));
        div()
            .debug_selector(move || format!("directives-conflict-{ix}"))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .py(px(3.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(text("Which holds?", 11.0, theme.warning))
                    .child({
                        let (selector, hidden) = (format!("directives-conflict-{ix}-dismiss"), pair.clone());
                        crate::components::outline_small_button(selector.clone(), "Dismiss", theme)
                            .debug_selector(move || selector)
                            .on_click(cx.listener(move |this, _, _, cx| this.hide_directive_conflict(&hidden, cx)))
                    }),
            )
            .child(
                div()
                    .flex()
                    .gap(px(8.0))
                    .child(div().flex_1().flex().flex_col().gap(px(2.0)).child(side(&pair.left)).child(pick(Side::Left, "left")))
                    .child(div().flex_1().flex().flex_col().gap(px(2.0)).child(side(&pair.right)).child(pick(Side::Right, "right"))),
            )
            .when_some(note, |el, note| el.child(text(note, 10.5, theme.text_muted)))
            .when_some(error, |el, error| el.child(text(error, 10.5, theme.warning)))
            .into_any_element()
    }

    /// The quiet toggle under the buttons: changes citing David raise no
    /// review card while it is on; they stay in force and confirm by the clock.
    fn render_skip_review(
        &mut self,
        on: bool,
        busy: bool,
        error: Option<String>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let toggle = div()
            .id("directives-skip-review")
            .debug_selector(|| "directives-skip-review".into())
            .flex()
            .items_center()
            .gap(px(6.0))
            .when(!busy, |el| el.cursor_pointer())
            .child(
                div()
                    .when(on, |el| el.debug_selector(|| "directives-skip-review-on".into()))
                    .child(crate::components::outline_checkbox(on, false, theme)),
            )
            .child(text(
                "Skip review for changes citing David (they confirm after 24 hours)",
                10.5,
                theme.text_muted,
            ))
            .when(!busy, |el| {
                el.on_click(cx.listener(move |this, _, _, cx| {
                    let (Some(store), Some(surface)) = (this.directives.store.clone(), this.directives_surface()) else {
                        return;
                    };
                    store.update(cx, |store, cx| store.set_auto_accept(surface, !on, cx));
                }))
            });
        div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(toggle)
            .when_some(error, |el, error| el.child(text(error, 10.5, theme.warning)))
            .into_any_element()
    }
}

#[cfg(test)]
#[path = "details_directives_tests.rs"]
mod tests;
