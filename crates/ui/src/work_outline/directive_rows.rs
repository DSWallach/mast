//! What the Needs You card, the diff view and the hand-off dialog share of a
//! directive diff: the rows of each group computed from the ledger and the
//! diff, the chips and title, the explicit ids Accept all sends, and the small
//! pieces every surface draws the same way (chips, a row's wording and meta
//! line, its buttons and its inline edit field).
//!
//! The ledger is the truth: nothing here reads the card's own fields except
//! for the one fallback that formats an `Auto-confirms at` epoch.
use std::collections::BTreeSet;

use gpui::{Context, Entity, Hsla, SharedString, Window, div, prelude::*, px};
use mast_proto::directives::{
    ApprovedBase, ConflictPair, ConflictSide, CopyStateKind, DirectiveDiff, DirectiveSetRevision, DirectiveSource,
    DirectiveStatus, DirectiveView,
};

use super::directives_model::{self as model, ChipTone, RowAction, Side, TimerKind};
use crate::components::{ButtonSize, ButtonVariant};
use crate::composer::ComposerInput;
use crate::theme::Theme;

// ── rows ────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Group {
    New,
    Dropped,
    Changed,
    /// Unchanged since the base: listed only when the diff view shows them.
    Carried,
}

impl Group {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::New => "New",
            Self::Dropped => "Dropped",
            Self::Changed => "Changed",
            Self::Carried => "Carried",
        }
    }

    pub(crate) fn slug(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Dropped => "dropped",
            Self::Changed => "changed",
            Self::Carried => "carried",
        }
    }

    /// New blue, dropped red, changed amber.
    pub(crate) fn color(self, theme: &Theme) -> Hsla {
        match self {
            Self::New => theme.accent,
            Self::Dropped => theme.danger,
            Self::Changed => theme.warning,
            Self::Carried => theme.text_muted,
        }
    }
}

/// One row of a diff, in the group it is listed under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiffRow {
    pub group: Group,
    pub id: String,
    pub label: String,
    /// The ledger row, when the read still lists it.
    pub view: Option<DirectiveView>,
    /// The wording a changed or dropped row left behind (struck through).
    pub old_text: Option<String>,
    /// The wording now (empty on a dropped row).
    pub text: String,
    /// The rows that replace a dropped one: `(label, text)`.
    pub replacers: Vec<(String, String)>,
    /// `Expired: <reason>` on a row that left the set by its condition.
    pub note: Option<String>,
}

/// Lapsed proposals the diff does not list. A proposal that lapsed was never
/// in an approved base, so the engine's diff leaves it out, yet it is the only
/// place "Accept anyway" can be reached.
///
/// Only lapses after `floor` (see `model::lapse_floor`) are listed, so an old
/// lapse does not come back every time the diff opens.
pub(crate) fn lapsed_unlisted<'a>(
    diff: &DirectiveDiff,
    views: &'a [DirectiveView],
    floor: i64,
) -> Vec<&'a DirectiveView> {
    let listed: BTreeSet<&str> = diff
        .added
        .iter()
        .map(String::as_str)
        .chain(diff.dropped.iter().map(|dropped| dropped.id.as_str()))
        .chain(diff.changed.iter().map(|changed| changed.id.as_str()))
        .chain(diff.carried.iter().map(String::as_str))
        .collect();
    let mut lapsed: Vec<&DirectiveView> = views
        .iter()
        .filter(|view| model::is_lapsed(view) && model::lapse_at(view) > floor && !listed.contains(view.id.as_str()))
        .collect();
    lapsed.sort_by_key(|view| (view.created_at, view.label.clone()));
    lapsed
}

/// The rows of `diff`, grouped New, Dropped, Changed (lapsed proposals the diff
/// omits join Dropped). `views` is the set the diff was taken from (the
/// store's rows).
pub(crate) fn diff_rows(diff: &DirectiveDiff, views: &[DirectiveView], floor: i64) -> Vec<DiffRow> {
    let find = |id: &str| views.iter().find(|view| view.id == id).cloned();
    let mut added: Vec<DiffRow> = diff
        .added
        .iter()
        .map(|id| {
            let view = find(id);
            DiffRow {
                group: Group::New,
                id: id.clone(),
                label: view.as_ref().map_or_else(|| id.clone(), |view| view.label.clone()),
                old_text: None,
                text: view.as_ref().map(|view| view.text.clone()).unwrap_or_default(),
                replacers: Vec::new(),
                note: None,
                view,
            }
        })
        .collect();
    added.sort_by_key(|row| {
        (row.view.as_ref().map_or(0, |view| view.created_at), row.label.clone())
    });
    let mut rows = added;
    for dropped in &diff.dropped {
        let view = find(&dropped.id);
        let replacers: Vec<(String, String)> = match &dropped.status {
            DirectiveStatus::Superseded { by, .. } => by
                .iter()
                .filter_map(|id| find(id))
                .map(|replacer| (replacer.label, replacer.text))
                .collect(),
            _ => Vec::new(),
        };
        let note = match &dropped.status {
            DirectiveStatus::Expired { reason } if !reason.is_empty() => {
                Some(format!("Expired: {reason}"))
            }
            DirectiveStatus::Expired { .. } => Some("Expired".to_owned()),
            _ => None,
        };
        let wording = if dropped.text.is_empty() {
            view.as_ref().map(|view| view.text.clone()).unwrap_or_default()
        } else {
            dropped.text.clone()
        };
        rows.push(DiffRow {
            group: Group::Dropped,
            id: dropped.id.clone(),
            label: if dropped.label.is_empty() { dropped.id.clone() } else { dropped.label.clone() },
            old_text: Some(wording),
            text: String::new(),
            replacers,
            note,
            view,
        });
    }
    for lapsed in lapsed_unlisted(diff, views, floor) {
        rows.push(DiffRow {
            group: Group::Dropped,
            id: lapsed.id.clone(),
            label: if lapsed.label.is_empty() { lapsed.id.clone() } else { lapsed.label.clone() },
            old_text: Some(lapsed.text.clone()),
            text: String::new(),
            replacers: Vec::new(),
            note: None,
            view: Some(lapsed.clone()),
        });
    }
    for changed in &diff.changed {
        let view = find(&changed.id);
        rows.push(DiffRow {
            group: Group::Changed,
            id: changed.id.clone(),
            label: if changed.label.is_empty() { changed.id.clone() } else { changed.label.clone() },
            old_text: changed.old_text.clone(),
            text: changed.new_text.clone(),
            replacers: Vec::new(),
            note: None,
            view,
        });
    }
    rows
}

/// The rows unchanged since the base (the diff view's "Show carried").
pub(crate) fn carried_rows(diff: &DirectiveDiff, views: &[DirectiveView]) -> Vec<DiffRow> {
    diff.carried
        .iter()
        .map(|id| {
            let view = views.iter().find(|view| &view.id == id).cloned();
            DiffRow {
                group: Group::Carried,
                id: id.clone(),
                label: view.as_ref().map_or_else(|| id.clone(), |view| view.label.clone()),
                old_text: None,
                text: view.as_ref().map(|view| view.text.clone()).unwrap_or_default(),
                replacers: Vec::new(),
                note: None,
                view,
            }
        })
        .collect()
}

/// What a diff would say when the compare call is not available: every
/// pending row as new.
pub(crate) fn fallback_diff(views: &[DirectiveView], project: Option<&str>) -> DirectiveDiff {
    DirectiveDiff {
        added: model::pending_ids(views, project),
        ..DirectiveDiff::default()
    }
}

/// The explicit ids Accept all sends (`user_only`: Accept David's only): the
/// pending rows among the New and Changed rows shown, never "everything
/// pending now".
pub(crate) fn shown_pending(rows: &[DiffRow], project: Option<&str>, user_only: bool) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let shown: Vec<DirectiveView> = rows
        .iter()
        .filter(|row| row.group != Group::Dropped)
        .filter_map(|row| row.view.clone())
        .filter(|view| seen.insert(view.id.clone()))
        .collect();
    if user_only {
        model::user_only_ids(&shown, project)
    } else {
        model::pending_ids(&shown, project)
    }
}

/// The counts a diff's chips show.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DiffChips {
    pub new: usize,
    pub dropped: usize,
    pub changed: usize,
    pub carried: usize,
    /// Hand-offs merged since the approved base (`L - B`), when more than one.
    pub merged: Option<u32>,
}

pub(crate) fn diff_chips(
    diff: &DirectiveDiff,
    base: Option<&ApprovedBase>,
    latest: Option<&DirectiveSetRevision>,
) -> DiffChips {
    let merged = match (base, latest) {
        (Some(base), Some(latest)) if latest.generation.saturating_sub(base.generation) > 1 => {
            Some(latest.generation - base.generation)
        }
        _ => None,
    };
    DiffChips {
        new: diff.added.len(),
        dropped: diff.dropped.len(),
        changed: diff.changed.len(),
        carried: diff.carried.len(),
        merged,
    }
}

/// `Hand-off contents: generation B -> now`, plain `Hand-off contents` without
/// an approved base, `Import N directives` when every pending row was imported.
pub(crate) fn card_title(views: &[DirectiveView], base: Option<&ApprovedBase>) -> String {
    let parts = model::partition(views);
    let pending: Vec<&DirectiveView> =
        parts.provisional.iter().chain(parts.proposed.iter()).copied().collect();
    if !pending.is_empty()
        && pending.iter().all(|view| matches!(view.source, DirectiveSource::Import { .. }))
    {
        return format!("Import {} directives", pending.len());
    }
    match base {
        Some(base) => format!("Hand-off contents: generation {} \u{2192} now", base.generation),
        None => "Hand-off contents".to_owned(),
    }
}

/// The facts strip: when David-cited changes confirm themselves (only while a
/// provisional row exists) and that agent proposals are not in force. `fact_at`
/// is the card's `Auto-confirms at` epoch, used before the ledger has loaded.
/// The card's strip: when the rows citing David confirm themselves, and
/// whether agent proposals wait on him.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CardFacts {
    pub confirm: Option<String>,
    pub agent_proposals: bool,
}

impl CardFacts {
    pub(crate) const AGENT_LINE: &'static str = "Agent proposals are not in force until you accept them.";

    pub(crate) fn is_empty(&self) -> bool {
        self.confirm.is_none() && !self.agent_proposals
    }
}

pub(crate) fn facts_lines(views: &[DirectiveView], now_ms: i64, fact_at: Option<i64>) -> CardFacts {
    let parts = model::partition(views);
    let at = model::earliest_confirm(views)
        .or_else(|| fact_at.filter(|_| views.is_empty()));
    CardFacts {
        confirm: at.map(|at| {
            format!(
                "Your cited changes confirm themselves in {} ({}).",
                model::countdown(at - now_ms),
                model::date_label(at)
            )
        }),
        agent_proposals: !parts.proposed.is_empty(),
    }
}

// ── a row's meta line ───────────────────────────────────────────────────────

pub(crate) struct RowMeta {
    pub kind: &'static str,
    pub topic: String,
    pub state: &'static str,
    pub slug: &'static str,
    pub source: String,
    pub verified: bool,
    pub copies: usize,
    pub timer: Option<model::TimerChip>,
    pub expiry: Option<String>,
    pub already_instruction: bool,
}

pub(crate) fn row_meta(
    view: &DirectiveView,
    now_ms: i64,
    chat_title: &dyn Fn(&str) -> Option<String>,
) -> RowMeta {
    let chat = match &view.source {
        DirectiveSource::Agent { chat_id } => chat_title(chat_id.as_str()),
        _ => None,
    };
    let verified = matches!(view.source, DirectiveSource::UserMessage { .. });
    let mut source = model::source_label(&view.source, chat.as_deref());
    if verified || matches!(view.source, DirectiveSource::User {}) {
        source = format!("{source} \u{00b7} {}", model::date_label(view.created_at));
    }
    let timer = model::timer_for(view, now_ms);
    let show_expiry = timer.as_ref().is_none_or(|timer| timer.kind != TimerKind::Expires);
    let expiry = model::expiry_text(view, &chrono::Local, &|_| None).filter(|_| show_expiry);
    RowMeta {
        kind: view.kind.as_str(),
        topic: view.topic.clone(),
        state: model::state_label(view),
        slug: model::state_slug(view),
        source,
        verified,
        copies: view
            .copies
            .iter()
            .filter(|copy| !matches!(copy.state.kind, CopyStateKind::Retired | CopyStateKind::Dismissed))
            .count(),
        timer,
        expiry,
        already_instruction: matches!(view.source, DirectiveSource::Instruction { .. }),
    }
}

// ── drawing ─────────────────────────────────────────────────────────────────

pub(crate) fn text(label: impl Into<SharedString>, size: f32, color: Hsla) -> gpui::Div {
    div()
        .text_size(crate::typography::ui_rems(size))
        .text_color(color)
        .child(label.into())
}

pub(crate) fn chip(label: impl Into<SharedString>, color: Hsla) -> gpui::Div {
    div()
        .flex_none()
        .px(px(5.0))
        .py(px(1.0))
        .rounded_full()
        .border_1()
        .border_color(color.opacity(0.5))
        .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
        .text_color(color)
        .child(label.into())
}

pub(crate) fn chip_color(tone: ChipTone, theme: &Theme) -> Hsla {
    match tone {
        ChipTone::Neutral => theme.text_muted,
        ChipTone::Good => theme.success,
        ChipTone::Warn => theme.warning,
        ChipTone::Bad => theme.danger,
    }
}

pub(crate) fn timer_color(kind: TimerKind, theme: &Theme) -> Hsla {
    match kind {
        TimerKind::Provisional | TimerKind::Proposed => theme.accent,
        TimerKind::Confirmed => theme.success,
        TimerKind::Lapsed => theme.warning,
        TimerKind::Expires => theme.text_muted,
    }
}

fn dot_color(slug: &str, theme: &Theme) -> Hsla {
    match slug {
        "active" => theme.success,
        "provisional" => theme.warning,
        _ => theme.text_faint,
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    if count == 1 { format!("{count} {one}") } else { format!("{count} {many}") }
}

/// The chips of a diff: `N new`, `N dropped`, `N changed`, `N carried`.
pub(crate) fn chips_row(chips: &DiffChips, suffix: &str, theme: &Theme) -> gpui::Div {
    let one = |slug: &'static str, count: usize, label: &'static str, color: Hsla| {
        let selector = format!("directive-chip-{slug}{suffix}");
        chip(format!("{count} {label}"), color).debug_selector(move || selector)
    };
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(5.0))
        .child(one("new", chips.new, "new", Group::New.color(theme)))
        .child(one("dropped", chips.dropped, "dropped", Group::Dropped.color(theme)))
        .child(one("changed", chips.changed, "changed", Group::Changed.color(theme)))
        // Compact keeps the three counts that need a decision.
        .when(!theme.ui_style.behavior.status_bar, |el| {
            el.child(one("carried", chips.carried, "carried", theme.text_muted))
        })
}

/// A row's wording (replaced wording struck through) and its meta chips, with
/// no buttons. Callers wrap it with the id and the buttons. `base` is the
/// surface's own selector prefix for the row (`<surface>-row-<label>`), so the
/// state and timer selectors (`<base>-state-<slug>`, `<base>-timer`) never
/// repeat across surfaces or cards.
pub(crate) fn row_body(row: &DiffRow, meta: &RowMeta, base: &str, theme: &Theme) -> gpui::Div {
    let mut wording = div()
        .min_w_0()
        .flex()
        .flex_wrap()
        .items_baseline()
        .gap(px(4.0))
        .text_size(crate::typography::ui_rems(crate::settings::widgets::ROW_DESCRIPTION_SIZE))
        .text_color(theme.text);
    if let Some(old) = row.old_text.as_ref().filter(|old| !old.is_empty()) {
        wording = wording.child(
            div()
                .line_through()
                .text_color(theme.text_muted)
                .child(SharedString::from(old.clone())),
        );
    }
    if !row.text.is_empty() {
        wording = wording.child(div().min_w_0().child(SharedString::from(row.text.clone())));
    }
    for (replacer_label, replacer_text) in &row.replacers {
        wording = wording.child(div().text_color(theme.text_muted).child(SharedString::from(format!(
            "\u{2192} superseded by {replacer_label} \u{201c}{replacer_text}\u{201d}"
        ))));
    }
    let state_selector = format!("{base}-state-{}", meta.slug);
    let timer_selector = format!("{base}-timer");
    // Compact drops the topic, the source and the copies from the meta line.
    let full = !theme.ui_style.behavior.status_bar;
    let mut chips = div().flex().flex_wrap().items_center().gap(px(4.0));
    chips = chips.child(chip(meta.kind, theme.text_muted));
    if full && !meta.topic.is_empty() {
        chips = chips.child(chip(meta.topic.clone(), theme.text_faint).font_family(theme.font_mono.clone()));
    }
    chips = chips.child(
        div()
            .debug_selector(move || state_selector)
            .flex()
            .items_center()
            .gap(px(3.0))
            .child(div().size(px(7.0)).flex_none().rounded_full().bg(dot_color(meta.slug, theme)))
            .child(text(meta.state, 10.5, theme.text_muted)),
    );
    if full {
        chips = chips.child(chip(
            meta.source.clone(),
            if meta.verified { theme.accent } else { theme.text_muted },
        ));
    }
    if full && meta.copies > 0 {
        chips = chips.child(chip(
            plural(meta.copies, "copy to retire", "copies to retire"),
            theme.warning,
        ));
    }
    if let Some(timer) = &meta.timer {
        chips = chips.child(
            chip(timer.text.clone(), timer_color(timer.kind, theme))
                .debug_selector(move || timer_selector),
        );
    }
    if let Some(expiry) = &meta.expiry {
        chips = chips.child(text(expiry.clone(), 10.5, theme.text_muted));
    }
    if meta.already_instruction {
        chips = chips.child(text("already an instruction", 10.5, theme.text_faint));
    }
    div()
        .flex_1()
        .min_w(px(0.0))
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(wording)
        .when_some(row.note.clone(), |el, note| el.child(text(note, 10.5, theme.text_muted)))
        .child(chips)
}

/// A row's buttons, one per action the engine accepts. `on_action` runs the
/// action on the owning entity; a busy row's buttons are disabled. `base` is
/// the row's selector prefix, the buttons are `<base>-<action>`.
pub(crate) fn row_buttons<T: 'static>(
    base: &str,
    actions: &model::RowActions,
    busy: bool,
    theme: &Theme,
    cx: &mut Context<T>,
    on_action: impl Fn(&mut T, RowAction, Vec<String>, &mut Window, &mut Context<T>) + Clone + 'static,
) -> gpui::Div {
    let behavior = &theme.ui_style.behavior;
    let guided = behavior.labels == crate::ui_style::LabelMode::All;
    let mut buttons = div().flex().flex_none().items_center().gap(px(4.0));
    // Compact edits from the Directives section; the card keeps the decisions.
    let shown = actions
        .buttons
        .iter()
        .filter(|button| !(behavior.status_bar && button.action == RowAction::Edit));
    for (ix, button) in shown.enumerate() {
        let id: SharedString = format!("{base}-{}", button.action.selector_suffix()).into();
        let selector = id.to_string();
        let (action, targets) = (button.action, button.targets.clone());
        let on_action = on_action.clone();
        let label = if action == RowAction::UndoReplacement && !guided { "Undo" } else { button.label };
        buttons = buttons.child(
            crate::components::button_disabled(
                id,
                label,
                if ix == 0 { ButtonVariant::Secondary } else { ButtonVariant::Ghost },
                ButtonSize::Sm,
                theme,
                busy,
            )
            .debug_selector(move || selector)
            .when(!busy, |el| {
                el.on_click(cx.listener(move |this, _, window, cx| {
                    on_action(this, action, targets.clone(), window, cx)
                }))
            }),
        );
    }
    buttons
}

/// The inline field of an Edit: Save and Cancel under it, the problem (or the
/// engine's refusal) below. `base` is the row's selector prefix, the buttons
/// are `<base>-save` and `<base>-cancel`.
pub(crate) fn edit_field<T: 'static>(
    base: &str,
    input: &Entity<ComposerInput>,
    error: Option<String>,
    theme: &Theme,
    cx: &mut Context<T>,
    save: impl Fn(&mut T, &mut Context<T>) + 'static,
    cancel: impl Fn(&mut T, &mut Context<T>) + 'static,
) -> gpui::Div {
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
                    .on_click(cx.listener(move |this, _, _, cx| save(this, cx))),
                )
                .child(
                    crate::work_outline::hints::details_button(
                        SharedString::from(cancel_selector.clone()),
                        "Cancel",
                        theme,
                    )
                    .debug_selector(move || cancel_selector)
                    .on_click(cx.listener(move |this, _, _, cx| cancel(this, cx))),
                ),
        )
        .when_some(error, |el, error| el.child(text(error, 11.0, theme.warning)))
}

/// "Which holds?": two statements that may contradict, one button per side and
/// a Dismiss that hides the pair for the session. `prefix` names the selectors
/// (`<prefix>-<ix>`, `<prefix>-<ix>-left`, `<prefix>-<ix>-dismiss`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn conflict_block<T: 'static>(
    pair: &ConflictPair,
    ix: usize,
    prefix: &str,
    note: Option<String>,
    error: Option<String>,
    theme: &Theme,
    cx: &mut Context<T>,
    on_pick: impl Fn(&mut T, ConflictPair, Side, &mut Context<T>) + Clone + 'static,
    on_hide: impl Fn(&mut T, ConflictPair, &mut Context<T>) + 'static,
) -> gpui::Div {
    let side = |side: &ConflictSide| {
        let origin = side.locator.clone().filter(|locator| !locator.is_empty());
        let label = if side.label.is_empty() { "instruction".to_owned() } else { side.label.clone() };
        div()
            .flex()
            .flex_col()
            .gap(px(1.0))
            .child(text(side.text.clone(), 11.5, theme.text))
            .child(text(
                match origin {
                    Some(origin) => format!("{label} \u{00b7} {origin}"),
                    None => label,
                },
                10.0,
                theme.text_faint,
            ))
    };
    let pick = |which: Side, name: &'static str| {
        let selector = format!("{prefix}-{ix}-{name}");
        let owned = pair.clone();
        let on_pick = on_pick.clone();
        crate::components::outline_small_button(selector.clone(), "Keep this", theme)
            .debug_selector(move || selector)
            .on_click(cx.listener(move |this, _, _, cx| on_pick(this, owned.clone(), which, cx)))
    };
    let selector = format!("{prefix}-{ix}");
    let hide_selector = format!("{prefix}-{ix}-dismiss");
    let hidden = pair.clone();
    div()
        .debug_selector(move || selector)
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(text("Which holds?", 11.0, theme.warning))
                .child(
                    crate::components::outline_small_button(hide_selector.clone(), "Dismiss", theme)
                        .debug_selector(move || hide_selector)
                        .on_click(cx.listener(move |this, _, _, cx| on_hide(this, hidden.clone(), cx))),
                ),
        )
        .child(
            div()
                .flex()
                .gap(px(8.0))
                .child(div().flex_1().min_w(px(0.0)).flex().flex_col().gap(px(2.0)).child(side(&pair.left)).child(pick(Side::Left, "left")))
                .child(div().flex_1().min_w(px(0.0)).flex().flex_col().gap(px(2.0)).child(side(&pair.right)).child(pick(Side::Right, "right"))),
        )
        .when_some(note, |el, note| el.child(text(note, 10.5, theme.text_muted)))
        .when_some(error, |el, error| el.child(text(error, 10.5, theme.warning)))
}

/// A copy chip's Dismiss button, disabled while its call is in flight.
pub(crate) fn dismiss_button<T: 'static>(
    id: String,
    busy: bool,
    theme: &Theme,
    cx: &mut Context<T>,
    on_click: impl Fn(&mut T, &mut Context<T>) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let selector = id.clone();
    crate::components::button_disabled(id, "Dismiss", ButtonVariant::Secondary, ButtonSize::Sm, theme, busy)
        .debug_selector(move || selector)
        .when(!busy, |el| el.on_click(cx.listener(move |this, _, _, cx| on_click(this, cx))))
}

/// A new single-line input holding `text`.
pub(crate) fn new_edit_input<T: 'static>(text: String, cx: &mut Context<T>) -> Entity<ComposerInput> {
    let input = cx.new(|cx| {
        ComposerInput::with_context("Directive", crate::composer::PALETTE_SEARCH_CONTEXT, cx)
            .with_single_line()
            .with_text_metrics(12.0, 18.0)
    });
    input.update(cx, |input, cx| input.set_text(text, cx));
    input
}

/// What is wrong with an edit before it is sent, if anything.
pub(crate) fn edit_problem(text: &str) -> Option<String> {
    if text.is_empty() {
        Some("Write the directive first".to_owned())
    } else if text.chars().count() > model::EDIT_MAX_CHARS {
        Some(format!("Directives are limited to {} characters", model::EDIT_MAX_CHARS))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const NOW: i64 = 2_000_000_000_000;

    pub(crate) fn view(id: &str, label: &str, state: &str, created_at: i64) -> DirectiveView {
        let (status, extra): (Value, Value) = match state {
            "proposed" => (json!({"state": "proposed"}), json!({"source": {"kind": "agent", "chatId": "c1"}})),
            "provisional" => (
                json!({"state": "active"}),
                json!({"provisional": true, "source": {"kind": "userMessage", "chatId": "c", "messageId": "m"}}),
            ),
            "superseded" => (json!({"state": "superseded", "by": ["n"], "at": 5}), json!({"review": {"at": 1}})),
            "expired" => (json!({"state": "expired", "reason": "item done"}), json!({"review": {"at": 1}})),
            "lapsed" => (
                json!({"state": "rejected", "reason": "unreviewed"}),
                json!({"source": {"kind": "agent", "chatId": "c1"}}),
            ),
            _ => (json!({"state": "active"}), json!({"review": {"at": 1}})),
        };
        let mut value = json!({
            "id": id, "label": label, "text": format!("rule {id}"), "createdAt": created_at,
            "projectItemId": "p", "scope": {"scope": "workItem", "workItemId": "p"}, "status": status,
        });
        for (key, entry) in extra.as_object().unwrap() {
            value[key.as_str()] = entry.clone();
        }
        serde_json::from_value(value).unwrap()
    }

    fn sample() -> (Vec<DirectiveView>, DirectiveDiff) {
        let views = vec![
            view("n", "D-3", "approved", 10),
            view("s", "D-7", "superseded", 5),
            view("e", "D-12", "expired", 6),
            view("u", "D-21", "provisional", 30),
            view("a", "D-22", "proposed", 20),
            view("c", "D-5", "provisional", 8),
        ];
        let diff: DirectiveDiff = serde_json::from_value(json!({
            "added": ["u", "a"],
            "dropped": [
                {"id": "s", "label": "D-7", "text": "old slots", "status": {"state": "superseded", "by": ["n"], "at": 5}},
                {"id": "e", "label": "D-12", "text": "flag model", "status": {"state": "expired", "reason": "item done"}},
            ],
            "changed": [{"id": "c", "label": "D-5", "oldText": "no names", "newText": "no attribution"}],
            "carried": ["n"],
        }))
        .unwrap();
        (views, diff)
    }

    #[test]
    fn rows_are_grouped_new_dropped_changed_and_new_rows_are_oldest_first() {
        let (views, diff) = sample();
        let rows = diff_rows(&diff, &views, i64::MIN);
        let order: Vec<(Group, &str)> = rows.iter().map(|row| (row.group, row.label.as_str())).collect();
        assert_eq!(
            order,
            [
                (Group::New, "D-22"),
                (Group::New, "D-21"),
                (Group::Dropped, "D-7"),
                (Group::Dropped, "D-12"),
                (Group::Changed, "D-5"),
            ]
        );
        let dropped = &rows[2];
        assert_eq!(dropped.old_text.as_deref(), Some("old slots"));
        assert_eq!(dropped.replacers, [("D-3".to_owned(), "rule n".to_owned())]);
        assert_eq!(rows[3].note.as_deref(), Some("Expired: item done"));
        assert_eq!(rows[4].old_text.as_deref(), Some("no names"));
        assert_eq!(rows[4].text, "no attribution");
    }

    #[test]
    fn a_lapsed_proposal_the_diff_omits_is_listed_under_dropped() {
        let (mut views, diff) = sample();
        views.push(view("l", "D-30", "lapsed", 40));
        let rows = diff_rows(&diff, &views, i64::MIN);
        let lapsed = rows.iter().find(|row| row.label == "D-30").expect("the lapsed row is listed");
        assert_eq!(lapsed.group, Group::Dropped);
        assert_eq!(lapsed.old_text.as_deref(), Some("rule l"));
        assert!(model::row_actions(lapsed.view.as_ref().unwrap(), &views).has(model::RowAction::AcceptAnyway));
        assert_eq!(lapsed_unlisted(&diff, &views, i64::MIN).len(), 1);
        assert!(shown_pending(&rows, Some("p"), false).iter().all(|id| id != "l"), "a lapsed row is never pending");

        let mut listed = diff.clone();
        listed.added.push("l".to_owned());
        assert!(lapsed_unlisted(&listed, &views, i64::MIN).is_empty(), "a row the diff already lists is not added twice");
        assert_eq!(diff_rows(&listed, &views, i64::MIN).iter().filter(|row| row.label == "D-30").count(), 1);
    }

    #[test]
    fn a_lapse_before_the_floor_is_not_listed() {
        let (mut views, diff) = sample();
        views.push(view("l", "D-30", "lapsed", 40));
        let lapse = model::lapse_at(views.last().unwrap());
        assert_eq!(lapsed_unlisted(&diff, &views, lapse - 1).len(), 1, "a lapse after the floor is listed");
        assert!(lapsed_unlisted(&diff, &views, lapse).is_empty(), "a lapse at or before the floor is not");
        assert!(diff_rows(&diff, &views, lapse).iter().all(|row| row.label != "D-30"));
    }

    #[test]
    fn the_floor_is_the_base_time_or_the_last_seven_days() {
        let base = ApprovedBase { revision_id: "r".into(), generation: 3, approved_at: 5_000 };
        assert_eq!(model::lapse_floor(Some(&base), 9_999_999_999), 5_000);
        let seven_days = 7 * 24 * 3_600_000;
        assert_eq!(model::lapse_floor(None, 10 * seven_days), 9 * seven_days);
    }

    #[test]
    fn accept_ids_are_the_pending_rows_shown_and_user_only_leaves_agent_rows() {
        let (views, diff) = sample();
        let rows = diff_rows(&diff, &views, i64::MIN);
        let all = shown_pending(&rows, Some("p"), false);
        assert_eq!(all, ["a", "u", "c"].map(str::to_owned), "New then Changed, oldest first, never a dropped row");
        let user = shown_pending(&rows, Some("p"), true);
        assert_eq!(user, ["u", "c"].map(str::to_owned));
        let only_changed = shown_pending(&rows[4..], Some("p"), false);
        assert_eq!(only_changed, ["c".to_owned()], "a row not shown is never sent");
    }

    #[test]
    fn chips_and_title_follow_the_base() {
        let (views, diff) = sample();
        let base = ApprovedBase { revision_id: "r7".into(), generation: 7, approved_at: 1 };
        let latest: DirectiveSetRevision = serde_json::from_value(json!({"id": "r9", "generation": 9})).unwrap();
        let chips = diff_chips(&diff, Some(&base), Some(&latest));
        assert_eq!((chips.new, chips.dropped, chips.changed, chips.carried, chips.merged), (2, 2, 1, 1, Some(2)));
        let adjacent: DirectiveSetRevision = serde_json::from_value(json!({"id": "r8", "generation": 8})).unwrap();
        assert_eq!(diff_chips(&diff, Some(&base), Some(&adjacent)).merged, None, "one hand-off is not a merge");
        assert_eq!(card_title(&views, Some(&base)), "Hand-off contents: generation 7 \u{2192} now");
        assert_eq!(card_title(&views, None), "Hand-off contents");
        let mut imports = vec![view("i", "D-1", "proposed", 1)];
        imports[0].source = DirectiveSource::Import { locator: "x".into() };
        assert_eq!(card_title(&imports, Some(&base)), "Import 1 directives");
    }

    #[test]
    fn the_facts_strip_follows_the_pending_rows() {
        let (views, _) = sample();
        let facts = facts_lines(&views, NOW, None);
        assert!(facts.confirm.as_deref().is_some_and(|line| line.starts_with("Your cited changes confirm themselves in ")));
        assert!(facts.agent_proposals);
        let settled = vec![view("n", "D-3", "approved", 1)];
        assert!(facts_lines(&settled, NOW, Some(NOW)).is_empty(), "no provisional row, no strip");
        let early = facts_lines(&[], NOW, Some(NOW + 60_000 * 90));
        assert!(early.confirm.is_some() && !early.agent_proposals, "before the ledger loads the card's epoch is used");
    }
}
