//! The pure data layer of the directive surfaces (the item-page section, the
//! Needs You card, the diff view and the hand-off dialog): no gpui, and the
//! clock is always an argument, so every rule is tested without sleeping.
//!
//! - [`partition`], [`pending_ids`], [`user_only_ids`]: what is in force,
//!   provisional, proposed or retired, and the explicit ids Accept all and
//!   Accept David's only send (never `acceptAll`).
//! - [`accept_chunks`]: groups of 64 with an operation id derived from the ids
//!   in the group, so a retry replays and a different group is a new write.
//! - [`row_actions`]: the buttons a row offers, exactly what the engine accepts.
//! - [`timer_for`], [`next_deadline`], [`next_refresh`]: the countdown chips and
//!   when the store reloads.
//! - [`conflict_choice`], [`successor_note`], [`copy_chips`], [`owed_update_for`]:
//!   the diff view's pieces, computed from the rows.
//! - [`classify`], [`failure_text`]: the error mapping of the acceptance page.

use std::collections::BTreeSet;
use std::fmt::Display;
use std::time::Duration;

use chrono::TimeZone;
use mast_proto::directives::{
    ApprovedBase, ConflictPair, CopyStateKind, DIRECTIVE_CARD_KEY_PREFIX, DirectiveCopy,
    DirectiveCopyKind, DirectiveDecision, DirectiveDecisionAction, DirectiveExpiry,
    DirectiveSource, DirectiveStatus, DirectiveView, UNREVIEWED_REASON, in_project_set, limits,
    text_hash,
};
use mast_proto::{
    UserActionRequestView, WorkOutlineError, WorkOutlineErrorCode, WorkOutlineSnapshot,
};

use super::actions::is_transport_failure;

/// Decisions per `ReviewDirectives` call.
pub(crate) const CHUNK_SIZE: usize = limits::MAX_DECISIONS;
/// Characters an edited directive may have.
pub(crate) const EDIT_MAX_CHARS: usize = limits::MAX_TEXT_CHARS;
/// Retired wordings "What the successor was told" lists.
pub(crate) const RETIRED_WORDINGS: usize = 10;
/// Shown where a host cannot serve the directive ledger or copy retirement.
pub(crate) const OLD_HOST_TEXT: &str = "Update Mast on that device";

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
/// Countdown display tick while any countdown is under an hour.
const SHORT_TICK: Duration = Duration::from_secs(60);
/// Countdown display tick otherwise.
const LONG_TICK: Duration = Duration::from_secs(10 * 60);
/// A transition reloads this long after its instant.
const TRANSITION_SLACK_MS: i64 = 1_000;
/// Retry when our clock says a row's time passed but the engine disagrees.
const OVERDUE_RETRY: Duration = Duration::from_secs(30);

// ── partition ───────────────────────────────────────────────────────────────

/// The rows of one set by state. Retired holds every row that is neither in
/// force nor pending: superseded, expired and rejected (including lapsed).
#[derive(Debug, Default)]
pub(crate) struct Partition<'a> {
    /// In force and not provisional: approved or confirmed by the clock.
    pub in_force: Vec<&'a DirectiveView>,
    /// David-cited rows awaiting review: legacy provisional, or ledger-v2
    /// rows still undoable.
    pub provisional: Vec<&'a DirectiveView>,
    /// Agent rows awaiting review: legacy proposals, or ledger-v2 rows in
    /// force unapproved.
    pub proposed: Vec<&'a DirectiveView>,
    pub retired: Vec<&'a DirectiveView>,
}

impl Partition<'_> {
    /// Rows awaiting review: provisional plus proposed.
    pub(crate) fn pending_count(&self) -> usize {
        self.provisional.len() + self.proposed.len()
    }
}

pub(crate) fn partition(views: &[DirectiveView]) -> Partition<'_> {
    let mut parts = Partition::default();
    for view in views {
        match (&view.status, view.provisional) {
            (DirectiveStatus::Active, _) if is_provisional(view) => parts.provisional.push(view),
            (DirectiveStatus::Active, _) if view.unapproved() => parts.proposed.push(view),
            (DirectiveStatus::Active, _) => parts.in_force.push(view),
            (DirectiveStatus::Proposed, _) => parts.proposed.push(view),
            _ => parts.retired.push(view),
        }
    }
    parts
}

/// A David-cited row awaiting review: legacy provisional, or a ledger-v2 row
/// still undoable (approved at creation, not yet accepted or seen).
fn is_provisional(view: &DirectiveView) -> bool {
    view.status == DirectiveStatus::Active && (view.provisional || view.undoable)
}

/// Awaiting review: David-cited (above), a legacy proposal, or a ledger-v2
/// row in force unapproved. A migrated legacy rule waiting for its migration
/// choice is not: Approve does not answer it (the engine refuses it), so
/// Accept all leaves it for David's own choice.
fn is_pending(view: &DirectiveView) -> bool {
    !view.migration_choice
        && (is_provisional(view) || view.unapproved() || view.status == DirectiveStatus::Proposed)
}

/// A provisional or proposed row of the project's set: the rows Accept all
/// approves. `project` is `None` for the Space-level set.
pub(crate) fn pending_ids(views: &[DirectiveView], project: Option<&str>) -> Vec<String> {
    views
        .iter()
        .filter(|view| in_project_set(view, project) && is_pending(view))
        .map(|view| view.id.clone())
        .collect()
}

/// The provisional (user-cited) rows only: what Accept David's only approves.
pub(crate) fn user_only_ids(views: &[DirectiveView], project: Option<&str>) -> Vec<String> {
    views
        .iter()
        .filter(|view| in_project_set(view, project) && !view.migration_choice && is_provisional(view))
        .map(|view| view.id.clone())
        .collect()
}

/// A row the resolver read as rejected because 7 days passed unreviewed.
pub(crate) fn is_lapsed(view: &DirectiveView) -> bool {
    matches!(&view.status, DirectiveStatus::Rejected { reason }
        if view.rejection.is_none() && reason.as_deref() == Some(UNREVIEWED_REASON))
}

/// A row that confirmed itself after 24 hours (no approval was written).
pub(crate) fn is_auto_confirmed(view: &DirectiveView) -> bool {
    view.status == DirectiveStatus::Active
        && view.auto_confirmed_at.is_some()
        && view.review.is_none()
}

// ── decisions and chunks ────────────────────────────────────────────────────

pub(crate) fn decision(id: &str, action: DirectiveDecisionAction) -> DirectiveDecision {
    DirectiveDecision {
        directive_id: id.to_owned(),
        action,
        text: None,
        supersedes: None,
        reason: None,
        expires_at: None,
    }
}

/// An edit keeps the row's `supersedes` links and also approves a pending row.
pub(crate) fn edit_decision(id: &str, text: &str) -> DirectiveDecision {
    DirectiveDecision {
        text: Some(text.to_owned()),
        ..decision(id, DirectiveDecisionAction::Edit)
    }
}

/// One `ReviewDirectives` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReviewChunk {
    pub operation_id: String,
    pub decisions: Vec<DirectiveDecision>,
}

/// The operation id of a review of `ids`: derived from the ids (sorted), so a
/// retry of the same group replays and another group is a different write.
pub(crate) fn chunk_operation_id(kind: &str, ids: &[String]) -> String {
    let mut sorted: Vec<&str> = ids.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    let hash = text_hash(&format!("{kind}|{}", sorted.join("|")));
    format!("review:{}", &hash[..40])
}

/// Approve exactly `ids`, 64 to a call.
pub(crate) fn accept_chunks(ids: &[String]) -> Vec<ReviewChunk> {
    ids.chunks(CHUNK_SIZE)
        .map(|chunk| ReviewChunk {
            operation_id: chunk_operation_id("approve", chunk),
            decisions: chunk
                .iter()
                .map(|id| decision(id, DirectiveDecisionAction::Approve))
                .collect(),
        })
        .collect()
}

/// The operation id of the follow-on `RecordDirectiveSetRevision`: the set's
/// hash and the base it was taken against, so a set that goes H, H2, H writes
/// a new revision the second time instead of replaying the first.
pub(crate) fn approved_base_op_id(
    project: Option<&str>,
    current_hash: &str,
    base: Option<&ApprovedBase>,
) -> String {
    let base_id = base.map_or("none", |base| base.revision_id.as_str());
    let hash = text_hash(&format!(
        "approved-base|{}|{current_hash}|{base_id}",
        project.unwrap_or("")
    ));
    format!("approved-base:{}", &hash[..40])
}

// ── row actions ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowAction {
    /// Confirm a provisional row, accept a proposal.
    Approve,
    Edit,
    /// Undo a provisional or confirmed row, reject a proposal.
    Reject,
    /// An approved row is retired, never rejected.
    Retire,
    /// A lapsed proposal is approved again.
    AcceptAnyway,
    /// A dropped row's replacer is rejected (the dropped row returns).
    UndoReplacement,
}

impl RowAction {
    /// The suffix of the row's button selector: `<row selector base>-<suffix>`.
    pub(crate) fn selector_suffix(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Edit => "edit",
            Self::Reject | Self::UndoReplacement => "reject",
            Self::Retire => "retire",
            Self::AcceptAnyway => "accept",
        }
    }
}

/// One button of a row: what it does, the ids it acts on (the row's own id,
/// or its pending replacers' ids on a dropped row) and its label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RowButton {
    pub action: RowAction,
    pub targets: Vec<String>,
    pub label: &'static str,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RowActions {
    pub buttons: Vec<RowButton>,
    /// The row's text is already in an instruction (shown beside the buttons).
    pub already_instruction: bool,
}

impl RowActions {
    pub(crate) fn button(&self, action: RowAction) -> Option<&RowButton> {
        self.buttons.iter().find(|button| button.action == action)
    }

    pub(crate) fn has(&self, action: RowAction) -> bool {
        self.button(action).is_some()
    }
}

fn button(action: RowAction, targets: Vec<String>, label: &'static str) -> RowButton {
    RowButton { action, targets, label }
}

/// The buttons `view` offers (acceptance page, section 4). `views` is the set
/// the row belongs to, for a dropped row's replacers.
pub(crate) fn row_actions(view: &DirectiveView, views: &[DirectiveView]) -> RowActions {
    let own = || vec![view.id.clone()];
    let mut buttons = Vec::new();
    match &view.status {
        DirectiveStatus::Active if view.provisional => {
            buttons.push(button(RowAction::Approve, own(), "Confirm"));
            buttons.push(button(RowAction::Edit, own(), "Edit"));
            buttons.push(button(RowAction::Reject, own(), "Undo"));
        }
        // Ledger v2: David's own words, in force; Accept closes the undo
        // window, Undo rejects it and restores what it replaced.
        DirectiveStatus::Active if view.undoable => {
            buttons.push(button(RowAction::Approve, own(), "Accept"));
            buttons.push(button(RowAction::Edit, own(), "Edit"));
            buttons.push(button(RowAction::Reject, own(), "Undo"));
        }
        // Ledger v2: an agent's row in force at lower weight until accepted.
        DirectiveStatus::Active if view.unapproved() => {
            buttons.push(button(RowAction::Approve, own(), "Accept"));
            buttons.push(button(RowAction::Edit, own(), "Edit"));
            buttons.push(button(RowAction::Reject, own(), "Reject"));
        }
        DirectiveStatus::Active if is_auto_confirmed(view) => {
            buttons.push(button(RowAction::Reject, own(), "Undo"));
        }
        DirectiveStatus::Active => {
            buttons.push(button(RowAction::Edit, own(), "Edit"));
            buttons.push(button(RowAction::Retire, own(), "Retire"));
        }
        DirectiveStatus::Proposed => {
            buttons.push(button(RowAction::Approve, own(), "Accept"));
            buttons.push(button(RowAction::Edit, own(), "Edit"));
            buttons.push(button(RowAction::Reject, own(), "Reject"));
        }
        DirectiveStatus::Rejected { .. } if is_lapsed(view) => {
            buttons.push(button(RowAction::AcceptAnyway, own(), "Accept anyway"));
        }
        DirectiveStatus::Superseded { by, .. } => {
            let replacers: Vec<&DirectiveView> = by
                .iter()
                .filter_map(|id| views.iter().find(|candidate| &candidate.id == id))
                .collect();
            let confirm: Vec<String> = replacers
                .iter()
                .filter(|replacer| is_provisional(replacer))
                .map(|replacer| replacer.id.clone())
                .collect();
            let undo: Vec<String> = replacers
                .iter()
                .filter(|replacer| is_provisional(replacer) || is_auto_confirmed(replacer))
                .map(|replacer| replacer.id.clone())
                .collect();
            if !confirm.is_empty() {
                buttons.push(button(RowAction::Approve, confirm, "Confirm"));
            }
            if !undo.is_empty() {
                buttons.push(button(RowAction::UndoReplacement, undo, "Undo replacement"));
            }
        }
        _ => {}
    }
    RowActions {
        buttons,
        already_instruction: matches!(view.source, DirectiveSource::Instruction { .. }),
    }
}

/// The decisions a button sends. `edit_text` is the new wording of an Edit.
pub(crate) fn decisions_for(
    action: RowAction,
    targets: &[String],
    edit_text: Option<&str>,
) -> Vec<DirectiveDecision> {
    targets
        .iter()
        .map(|id| match action {
            RowAction::Approve | RowAction::AcceptAnyway => {
                decision(id, DirectiveDecisionAction::Approve)
            }
            RowAction::Reject | RowAction::UndoReplacement => {
                decision(id, DirectiveDecisionAction::Reject)
            }
            RowAction::Retire => decision(id, DirectiveDecisionAction::Retire),
            RowAction::Edit => edit_decision(id, edit_text.unwrap_or_default()),
        })
        .collect()
}

/// The state a row's marker carries: `<row selector base>-state-<slug>`.
pub(crate) fn state_slug(view: &DirectiveView) -> &'static str {
    match &view.status {
        DirectiveStatus::Active if view.provisional => "provisional",
        DirectiveStatus::Active if view.undoable => "undoable",
        DirectiveStatus::Active if view.unapproved() => "unapproved",
        DirectiveStatus::Active => "active",
        DirectiveStatus::Proposed => "proposed",
        DirectiveStatus::Superseded { .. } => "superseded",
        DirectiveStatus::Expired { .. } => "expired",
        DirectiveStatus::Rejected { .. } if is_lapsed(view) => "lapsed",
        DirectiveStatus::Rejected { .. } => "rejected",
    }
}

/// How a row's state reads in its meta line.
pub(crate) fn state_label(view: &DirectiveView) -> &'static str {
    match state_slug(view) {
        "provisional" => "in force \u{00b7} provisional",
        "undoable" => "in force \u{00b7} undoable",
        "unapproved" => "in force \u{00b7} unapproved, lower weight",
        "active" => "in force",
        "proposed" => "proposed \u{00b7} not in force",
        "superseded" => "superseded",
        "expired" => "expired",
        "lapsed" => "lapsed unreviewed",
        _ => "rejected",
    }
}

/// "Source" cell: who the directive came from. `chat_title` names an agent's
/// Chat when it is known.
pub(crate) fn source_label(source: &DirectiveSource, chat_title: Option<&str>) -> String {
    match source {
        DirectiveSource::UserMessage { .. } => "David (cited)".to_owned(),
        DirectiveSource::User {} => "David".to_owned(),
        DirectiveSource::Agent { .. } => {
            format!("{} (no David message)", chat_title.unwrap_or("agent"))
        }
        DirectiveSource::Import { .. } => "import".to_owned(),
        DirectiveSource::Instruction { .. } => "instruction".to_owned(),
        DirectiveSource::Unknown => "unknown".to_owned(),
    }
}

// ── timers ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimerKind {
    Provisional,
    Confirmed,
    Proposed,
    Lapsed,
    Expires,
}

/// A row's timer chip (acceptance page, section 6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TimerChip {
    pub kind: TimerKind,
    pub text: String,
    /// The instant the chip counts to or reports.
    pub at_ms: i64,
}

/// `5h 12m`, `6d 3h`, `42m`, `under a minute`.
pub(crate) fn countdown(remaining_ms: i64) -> String {
    let minutes = remaining_ms.max(0) / MINUTE_MS;
    if minutes < 1 {
        "under a minute".to_owned()
    } else if minutes < 60 {
        format!("{minutes}m")
    } else if minutes < 24 * 60 {
        format!("{}h {}m", minutes / 60, minutes % 60)
    } else {
        format!("{}d {}h", minutes / (24 * 60), (minutes % (24 * 60)) / 60)
    }
}

/// A date in `tz` as the rest of the app writes it (`Nov 29, 3:02 PM`).
pub(crate) fn date_in<Tz: TimeZone>(ms: i64, tz: &Tz) -> String
where
    Tz::Offset: Display,
{
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|utc| utc.with_timezone(tz).format("%b %-d, %-I:%M %p").to_string())
        .unwrap_or_default()
}

/// The date shown on this device, in its local time zone.
pub(crate) fn date_label(ms: i64) -> String {
    date_in(ms, &chrono::Local)
}

/// The instant a provisional row confirms itself.
pub(crate) fn confirm_at(view: &DirectiveView) -> i64 {
    view.created_at.saturating_add(limits::AUTO_CONFIRM_MS)
}

/// The instant an unreviewed proposal lapses.
pub(crate) fn lapse_at(view: &DirectiveView) -> i64 {
    view.created_at.saturating_add(limits::UNREVIEWED_EXPIRY_MS)
}

/// The earliest lapse instant worth listing: after the approved base was taken,
/// or, with no base, within the last 7 days. An older lapse is long gone from
/// the review.
pub(crate) fn lapse_floor(base: Option<&ApprovedBase>, now_ms: i64) -> i64 {
    base.map_or_else(|| now_ms.saturating_sub(limits::UNREVIEWED_EXPIRY_MS), |base| base.approved_at)
}

/// The chip of `view` at `now_ms`, in this device's time zone.
pub(crate) fn timer_for(view: &DirectiveView, now_ms: i64) -> Option<TimerChip> {
    timer_in(view, now_ms, &chrono::Local)
}

/// [`timer_for`] in an explicit time zone.
pub(crate) fn timer_in<Tz: TimeZone>(view: &DirectiveView, now_ms: i64, tz: &Tz) -> Option<TimerChip>
where
    Tz::Offset: Display,
{
    let chip = |kind, text: String, at_ms| Some(TimerChip { kind, text, at_ms });
    match &view.status {
        DirectiveStatus::Active if view.provisional => {
            let due = confirm_at(view);
            return chip(
                TimerKind::Provisional,
                format!("provisional \u{00b7} confirms in {}", countdown(due - now_ms)),
                due,
            );
        }
        DirectiveStatus::Active if is_auto_confirmed(view) => {
            let at = view.auto_confirmed_at.unwrap_or_default();
            return chip(
                TimerKind::Confirmed,
                format!("confirmed automatically \u{00b7} {}", date_in(at, tz)),
                at,
            );
        }
        DirectiveStatus::Proposed => {
            let due = lapse_at(view);
            return chip(
                TimerKind::Proposed,
                format!("not in force \u{00b7} expires in {}", countdown(due - now_ms)),
                due,
            );
        }
        DirectiveStatus::Rejected { .. } if is_lapsed(view) => {
            let at = lapse_at(view);
            return chip(
                TimerKind::Lapsed,
                format!("lapsed unreviewed \u{00b7} {}", date_in(at, tz)),
                at,
            );
        }
        _ => {}
    }
    match (&view.status, &view.expires_when) {
        (DirectiveStatus::Active | DirectiveStatus::Proposed, Some(DirectiveExpiry::At { at })) => {
            chip(TimerKind::Expires, format!("expires {}", date_in(*at, tz)), *at)
        }
        (
            DirectiveStatus::Active | DirectiveStatus::Proposed,
            Some(DirectiveExpiry::ItemCompleted { .. }),
        ) => chip(TimerKind::Expires, "until item completes".to_owned(), 0),
        _ => None,
    }
}

/// `until <item> completes` with the item's title, or `expires <date>`: the
/// expiry line of a row, whatever its lifecycle chip says.
pub(crate) fn expiry_text<Tz: TimeZone>(
    view: &DirectiveView,
    tz: &Tz,
    title_of: &dyn Fn(&str) -> Option<String>,
) -> Option<String>
where
    Tz::Offset: Display,
{
    match &view.expires_when {
        Some(DirectiveExpiry::At { at }) => Some(format!("expires {}", date_in(*at, tz))),
        Some(DirectiveExpiry::ItemCompleted { work_item_id }) => Some(format!(
            "until {} completes",
            title_of(work_item_id.as_str()).unwrap_or_else(|| "item".to_owned())
        )),
        _ => None,
    }
}

/// The instant `view` next changes by the clock, if it will.
fn view_deadlines(view: &DirectiveView) -> [Option<i64>; 2] {
    let lifecycle = match &view.status {
        DirectiveStatus::Active if view.provisional => Some(confirm_at(view)),
        DirectiveStatus::Proposed => Some(lapse_at(view)),
        _ => None,
    };
    let expiry = match (&view.status, &view.expires_when) {
        (DirectiveStatus::Active | DirectiveStatus::Proposed, Some(DirectiveExpiry::At { at })) => {
            Some(*at)
        }
        _ => None,
    };
    [lifecycle, expiry]
}

/// The earliest instant after `now_ms` at which a row changes state by the
/// clock: a provisional row confirming, a proposal lapsing, an `At` expiry.
pub(crate) fn next_deadline(views: &[DirectiveView], now_ms: i64) -> Option<i64> {
    views
        .iter()
        .flat_map(view_deadlines)
        .flatten()
        .filter(|at| *at > now_ms)
        .min()
}

/// How long until the store reloads: the next display tick (a minute while a
/// countdown is under an hour, ten minutes otherwise) or the next transition
/// plus a second, whichever is first. `None` when nothing counts down.
pub(crate) fn next_refresh(views: &[DirectiveView], now_ms: i64) -> Option<Duration> {
    let lifecycle: Vec<i64> = views.iter().filter_map(|view| view_deadlines(view)[0]).collect();
    // Our clock says a row's time passed but the engine still reads it as
    // pending: ask again soon instead of going quiet on stale data.
    if lifecycle.iter().any(|at| *at <= now_ms) {
        return Some(OVERDUE_RETRY);
    }
    let deadline = next_deadline(views, now_ms)?;
    let near = lifecycle.iter().any(|at| at - now_ms < HOUR_MS);
    let tick = if near { SHORT_TICK } else { LONG_TICK };
    let to_deadline = Duration::from_millis((deadline - now_ms + TRANSITION_SLACK_MS) as u64);
    Some(tick.min(to_deadline))
}

/// The earliest confirm instant among provisional rows, for the card's
/// `David-cited changes auto-confirm in <earliest>` strip.
pub(crate) fn earliest_confirm(views: &[DirectiveView]) -> Option<i64> {
    // Only legacy provisional rows confirm themselves; a v2 row never does.
    views.iter().filter(|view| view.status == DirectiveStatus::Active && view.provisional).map(confirm_at).min()
}

// ── conflicts ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Side {
    Left,
    Right,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConflictChoice {
    /// One `ReviewDirectives` call with these decisions.
    Decisions(Vec<DirectiveDecision>),
    /// The chosen side is not a row and the other is not pending: nothing to
    /// write, the user edits it in Instructions.
    EditInInstructions,
}

/// A stable key of a pair, to hide it for the session.
pub(crate) fn conflict_key(pair: &ConflictPair) -> String {
    let side = |side: &mast_proto::directives::ConflictSide| {
        side.directive_id
            .clone()
            .or_else(|| side.locator.clone())
            .unwrap_or_else(|| side.label.clone())
    };
    format!("{}|{}", side(&pair.left), side(&pair.right))
}

/// What choosing `chosen` in "Which holds?" writes. A side with a
/// `directiveId` is approved, superseding the other side's row when it has
/// one. A side without one (a live instruction or a memory file) rejects the
/// other side when that is a pending row; otherwise nothing can be written.
pub(crate) fn conflict_choice(
    pair: &ConflictPair,
    chosen: Side,
    views: &[DirectiveView],
) -> ConflictChoice {
    let (winner, other) = match chosen {
        Side::Left => (&pair.left, &pair.right),
        Side::Right => (&pair.right, &pair.left),
    };
    match (&winner.directive_id, &other.directive_id) {
        (Some(winner_id), other_id) => {
            let mut approve = decision(winner_id, DirectiveDecisionAction::Approve);
            if let Some(other_id) = other_id {
                let mut links: Vec<String> = views
                    .iter()
                    .find(|view| &view.id == winner_id)
                    .map(|view| view.supersedes.clone())
                    .unwrap_or_default();
                if !links.contains(other_id) && links.len() < limits::MAX_SUPERSEDES {
                    links.push(other_id.clone());
                }
                approve.supersedes = Some(links);
            }
            ConflictChoice::Decisions(vec![approve])
        }
        (None, Some(other_id)) => {
            let pending = views.iter().any(|view| &view.id == other_id && is_pending(view));
            if pending {
                ConflictChoice::Decisions(vec![decision(other_id, DirectiveDecisionAction::Reject)])
            } else {
                ConflictChoice::EditInInstructions
            }
        }
        (None, None) => ConflictChoice::EditInInstructions,
    }
}

// ── "What the successor was told" ───────────────────────────────────────────

fn label_list(labels: &[&str]) -> String {
    labels.join(", ")
}

/// The closing note of the diff view, computed from the set: which directives
/// are in force, which are only proposed, and the retired wordings to ignore.
pub(crate) fn successor_note(views: &[DirectiveView]) -> String {
    let in_force: Vec<&str> = views
        .iter()
        .filter(|view| view.status == DirectiveStatus::Active)
        .map(|view| view.label.as_str())
        .collect();
    let proposed: Vec<&str> = views
        .iter()
        .filter(|view| view.status == DirectiveStatus::Proposed)
        .map(|view| view.label.as_str())
        .collect();
    let retired: Vec<String> = views
        .iter()
        .filter(|view| view.status.is_retired() && view.ever_in_force())
        .take(RETIRED_WORDINGS)
        .map(|view| format!("'{}'", view.text))
        .collect();
    let mut sentences = Vec::new();
    match in_force.len() {
        0 => sentences.push("No directives are in force.".to_owned()),
        1 => sentences.push(format!("{} is in force.", in_force[0])),
        _ => sentences.push(format!("{} are in force.", label_list(&in_force))),
    }
    match proposed.len() {
        0 => {}
        1 => sentences.push(format!("{} is proposed, not in force.", proposed[0])),
        _ => sentences.push(format!("{} are proposed, not in force.", label_list(&proposed))),
    }
    if !retired.is_empty() {
        sentences.push(format!("Retired: {}.", retired.join(", ")));
        sentences.push("Ignore that wording wherever it appears.".to_owned());
    }
    sentences.join(" ")
}

// ── copies ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChipTone {
    Neutral,
    Good,
    Warn,
    Bad,
}

/// Which call a chip's Dismiss button sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CopyDismiss {
    /// `DismissDirectiveCopy` for each of the chip's copies.
    Copy,
    /// `DismissOwedUpdate` for the chip's document.
    OwedUpdate,
}

/// A copy's state chip with its Dismiss button, if it has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CopyChip {
    pub label: String,
    pub tone: ChipTone,
    pub dismiss: Option<CopyDismiss>,
    /// The copies behind the chip (several `overCap` copies read as one).
    pub copy_ids: Vec<String>,
    /// Where the copy lives (empty for a collapsed `overCap` chip).
    pub locator: String,
}

/// The state chips of `view`'s copies. `device_name` names a device for
/// "pending on <device>"; `retire_capable` says whether a device's engine can
/// retire copies (an older one reads "peer cannot retire").
pub(crate) fn copy_chips(
    view: &DirectiveView,
    device_name: &dyn Fn(&str) -> String,
    retire_capable: &dyn Fn(&str) -> bool,
) -> Vec<CopyChip> {
    let mut chips = Vec::new();
    let over_cap: Vec<&DirectiveCopy> = view
        .copies
        .iter()
        .filter(|copy| copy.state.kind == CopyStateKind::OverCap)
        .collect();
    for copy in &view.copies {
        let own = vec![copy.id.clone()];
        let chip = |label: String, tone, dismiss| CopyChip {
            label,
            tone,
            dismiss,
            copy_ids: own.clone(),
            locator: copy.locator.clone(),
        };
        let reason = || {
            copy.retirement
                .as_ref()
                .and_then(|retirement| retirement.reason.clone())
                .filter(|reason| !reason.is_empty())
                .unwrap_or_else(|| "no reason given".to_owned())
        };
        match copy.state.kind {
            CopyStateKind::Active => {}
            CopyStateKind::Pending => {
                let device = copy.state.device_id.as_deref().or(copy.device_id.as_deref());
                if copy.kind == DirectiveCopyKind::Instruction {
                    chips.push(chip(
                        "proposal pending in Proposed instructions".to_owned(),
                        ChipTone::Neutral,
                        Some(CopyDismiss::Copy),
                    ));
                } else if device.is_some_and(|device| !retire_capable(device)) {
                    chips.push(chip("peer cannot retire".to_owned(), ChipTone::Warn, None));
                } else {
                    let label = match device {
                        Some(device) => format!("pending on {}", device_name(device)),
                        None => "pending".to_owned(),
                    };
                    chips.push(chip(label, ChipTone::Neutral, None));
                }
            }
            CopyStateKind::Retired => chips.push(chip("retired".to_owned(), ChipTone::Good, None)),
            CopyStateKind::Owed => chips.push(chip(
                "doc owes an update".to_owned(),
                ChipTone::Warn,
                Some(CopyDismiss::OwedUpdate),
            )),
            CopyStateKind::Refused => {
                chips.push(chip(format!("refused: {}", reason()), ChipTone::Bad, None));
            }
            CopyStateKind::Missing => chips.push(chip("missing".to_owned(), ChipTone::Neutral, None)),
            CopyStateKind::Unrelated => {
                chips.push(chip("unrelated".to_owned(), ChipTone::Neutral, None));
            }
            CopyStateKind::ChangedDuringWrite => chips.push(chip(
                "changed while writing, will retry".to_owned(),
                ChipTone::Warn,
                None,
            )),
            CopyStateKind::EditedSinceRetire => {
                chips.push(chip("edited since".to_owned(), ChipTone::Warn, None));
            }
            CopyStateKind::OrphanedDevice => chips.push(chip(
                "device not paired".to_owned(),
                ChipTone::Warn,
                Some(CopyDismiss::Copy),
            )),
            CopyStateKind::Dismissed => {
                chips.push(chip("dismissed".to_owned(), ChipTone::Neutral, None));
            }
            CopyStateKind::UnsupportedKind => {
                chips.push(chip("unsupported kind".to_owned(), ChipTone::Neutral, None));
            }
            CopyStateKind::OverCap => {
                if over_cap.first().is_some_and(|first| first.id == copy.id) {
                    chips.push(CopyChip {
                        label: format!("{} more not processed", over_cap.len()),
                        tone: ChipTone::Warn,
                        dismiss: Some(CopyDismiss::Copy),
                        copy_ids: over_cap.iter().map(|copy| copy.id.clone()).collect(),
                        locator: String::new(),
                    });
                }
            }
            CopyStateKind::Unknown => chips.push(chip("unknown".to_owned(), ChipTone::Neutral, None)),
        }
    }
    chips
}

/// The owed-update row a Dismiss on an `owed` copy removes, and the device
/// that hosts the document's ledger: the one a `file:<deviceId>:` id names,
/// else the copy's owner. `None` device: the project's own host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OwedUpdate {
    pub doc_id: String,
    pub key: String,
    pub device_id: Option<String>,
}

/// The store's action key of a copy chip's Dismiss: its busy flag and its
/// error are read under it.
pub(crate) fn dismiss_key(chip: &CopyChip, owed: Option<&OwedUpdate>) -> Option<String> {
    match (chip.dismiss?, owed) {
        (CopyDismiss::OwedUpdate, Some(owed)) => Some(owed_dismiss_key(owed)),
        (CopyDismiss::OwedUpdate, None) => None,
        (CopyDismiss::Copy, _) => copy_dismiss_key(&chip.copy_ids),
    }
}

pub(crate) fn copy_dismiss_key(copy_ids: &[String]) -> Option<String> {
    copy_ids.first().map(|id| format!("copy:{id}"))
}

pub(crate) fn owed_dismiss_key(owed: &OwedUpdate) -> String {
    format!("owed:{}:{}", owed.doc_id, owed.key)
}

pub(crate) fn owed_update_for(view: &DirectiveView, copy: &DirectiveCopy) -> Option<OwedUpdate> {
    let owner = copy.device_id.clone().unwrap_or_default();
    let doc_id = mast_engine::directives::retire::doc_id_for(copy, &owner)?;
    let device_id = mast_engine::living_docs::parse_file_doc_id(&doc_id)
        .map(|(device, _)| device.to_owned())
        .or_else(|| copy.device_id.clone())
        .filter(|device| !device.is_empty());
    Some(OwedUpdate {
        doc_id,
        key: format!("directive:{}", view.id),
        device_id,
    })
}

// ── Needs You card of a project ─────────────────────────────────────────────

/// The open card of `project` (a Needs You request keyed `directives:<id>`).
pub(crate) fn card_request<'a>(
    snapshot: &'a WorkOutlineSnapshot,
    project: &str,
) -> Option<&'a UserActionRequestView> {
    let key = format!("{DIRECTIVE_CARD_KEY_PREFIX}{project}");
    snapshot.user_action_requests.iter().find(|request| {
        request.work_item_id == project
            && request.is_unresolved()
            && request.dedupe_key.as_deref() == Some(key.as_str())
    })
}

/// Changes when the card's id, text or facts do (a reload trigger, never data).
pub(crate) fn card_signature(request: &UserActionRequestView) -> String {
    card_signature_of(&request.id, &request.text, &request.facts)
}

/// [`card_signature`] from the parts a Required Actions row carries.
pub(crate) fn card_signature_of(
    id: &str,
    text: &str,
    facts: &[mast_proto::work_outline_user_actions::RequestFact],
) -> String {
    let facts: Vec<String> = facts
        .iter()
        .map(|fact| format!("{}={}", fact.label, fact.value))
        .collect();
    format!("{id}|{text}|{}", facts.join(";"))
}

/// The pending-row count a card's facts name: `New` plus `Changed`.
pub(crate) fn card_pending_count(
    facts: &[mast_proto::work_outline_user_actions::RequestFact],
) -> Option<usize> {
    let count = |label: &str| {
        facts
            .iter()
            .find(|fact| fact.label == label)
            .and_then(|fact| fact.value.trim().parse::<usize>().ok())
    };
    let new = count(mast_proto::directives::CARD_FACT_NEW);
    let changed = count(mast_proto::directives::CARD_FACT_CHANGED);
    (new.is_some() || changed.is_some()).then(|| new.unwrap_or(0) + changed.unwrap_or(0))
}

/// The `Auto-confirms at` fact as a UTC epoch in milliseconds, when it parses.
pub(crate) fn card_auto_confirm_at(
    facts: &[mast_proto::work_outline_user_actions::RequestFact],
) -> Option<i64> {
    facts
        .iter()
        .find(|fact| fact.label == mast_proto::directives::CARD_FACT_AUTO_CONFIRMS_AT)
        .and_then(|fact| fact.value.trim().parse::<i64>().ok())
        .filter(|at| *at > 0)
}

// ── errors ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailureKind {
    /// A row moved since it was shown (`Invalid`): reload and show its state.
    Changed,
    /// The project is gone (`NotFound`, `CrossSpace`, `Archived`).
    Gone,
    /// The host cannot do it yet.
    OldHost,
    WritesDisabled,
    Unauthorized,
    TooLong,
    /// The document is not hosted on the addressed device.
    NotHosted,
    /// Transport failed after the retries.
    Network,
    Other,
}

pub(crate) fn classify(error: &WorkOutlineError) -> FailureKind {
    if is_transport_failure(error) {
        return FailureKind::Network;
    }
    if error.message.contains("notHostedHere") {
        return FailureKind::NotHosted;
    }
    match error.code {
        WorkOutlineErrorCode::Invalid => FailureKind::Changed,
        WorkOutlineErrorCode::NotFound
        | WorkOutlineErrorCode::CrossSpace
        | WorkOutlineErrorCode::Archived => FailureKind::Gone,
        WorkOutlineErrorCode::Unsupported | WorkOutlineErrorCode::Capability => FailureKind::OldHost,
        WorkOutlineErrorCode::WritesDisabled => FailureKind::WritesDisabled,
        WorkOutlineErrorCode::Unauthorized => FailureKind::Unauthorized,
        WorkOutlineErrorCode::LimitExceeded => FailureKind::TooLong,
        _ => FailureKind::Other,
    }
}

/// The line under the row (or batch) that failed. `batch` is the number of
/// rows an atomic batch tried to change.
pub(crate) fn failure_text(
    kind: FailureKind,
    error: &WorkOutlineError,
    batch: Option<usize>,
) -> String {
    match kind {
        FailureKind::Changed => match batch {
            Some(1) => "1 row changed. Review again.".to_owned(),
            Some(count) => format!("{count} rows changed. Review again."),
            None => "This row changed. Showing its current state.".to_owned(),
        },
        FailureKind::Gone => "This project no longer exists".to_owned(),
        FailureKind::OldHost => OLD_HOST_TEXT.to_owned(),
        FailureKind::WritesDisabled => "Changes are turned off on this device".to_owned(),
        FailureKind::Unauthorized => "Only you can review directives".to_owned(),
        FailureKind::TooLong => {
            format!("Directives are limited to {EDIT_MAX_CHARS} characters")
        }
        FailureKind::NotHosted => "Not hosted here".to_owned(),
        FailureKind::Network | FailureKind::Other if error.message.is_empty() => {
            error.code.as_str().to_owned()
        }
        FailureKind::Network | FailureKind::Other => error.message.clone(),
    }
}

/// The line `ImportDirectives` leaves: what it found, or that nothing changed.
pub(crate) fn import_text(created: usize, unchanged: u32) -> String {
    match (created, unchanged) {
        (0, 0) => "Found 0".to_owned(),
        (0, unchanged) => format!("unchanged {unchanged}"),
        (created, 0) => format!("Found {created}"),
        (created, unchanged) => format!("Found {created}, unchanged {unchanged}"),
    }
}

/// `import_text` naming the device the scan ran on, when its name is known.
pub(crate) fn import_text_on(created: usize, unchanged: u32, device: Option<&str>) -> String {
    let text = import_text(created, unchanged);
    match device {
        Some(device) if !device.is_empty() => format!("{text} on {device}"),
        _ => text,
    }
}

/// The ids of `views` as a set, for comparing what a surface showed.
pub(crate) fn id_set(views: &[DirectiveView]) -> BTreeSet<&str> {
    views.iter().map(|view| view.id.as_str()).collect()
}

#[cfg(test)]
#[path = "directives_model_tests.rs"]
mod tests;
