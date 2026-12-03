//! The routes a directive change reaches David by (R20), as data. The engine
//! raises one FYI card per project (`directives:<project>`) and keyed notices
//! when rows confirm by the clock or lapse; every route below reads those
//! requests from the Work Outline snapshot, so no route opens a ledger:
//!
//! 1. the Needs you entry counts blocking requests apart from FYI;
//! 2. the project header and the Manager chat's top bar carry a chip;
//! 3. the Compact status bar and the menu bar item carry the same count;
//! 4. the Hand off dialog strip (`shell/hand_off_directives.rs`);
//! 5. the per-project confirm and lapse notices name the action that answers them;
//! 6. the item's one-line Directives entry (`directive_card.rs`, compact form).
//!
//! Directive changes are FYI: counted, chipped and listed, never bannered.
use mast_proto::directives::{
    DIRECTIVE_AUTOCONFIRM_NOTICE_PREFIX, DIRECTIVE_CARD_KEY_PREFIX, DIRECTIVE_LAPSED_NOTICE_PREFIX,
};
use mast_proto::work_outline::WorkOutlineSnapshot;
use mast_proto::work_outline_user_actions::UserActionRequestView;

use super::directives_model as model;
use super::required_actions::{NeedsGroup, SpaceSnapshot, pending_instruction_proposals};

const MINUTE_MS: i64 = 60_000;

/// One project's open review card, read from its request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectCard {
    pub space_id: String,
    pub project_id: String,
    pub request_id: String,
    /// New plus Changed rows, as the card's facts name them.
    pub pending: usize,
    /// When the earliest row citing David confirms itself.
    pub confirm_at: Option<i64>,
}

fn is_card(request: &UserActionRequestView) -> bool {
    request.is_open()
        && !request.deduped
        && request
            .dedupe_key
            .as_deref()
            .is_some_and(|key| key.starts_with(DIRECTIVE_CARD_KEY_PREFIX))
}

/// The open directive review cards of one Space, on items that are not archived.
pub(crate) fn project_cards<'a>(
    space_id: &'a str,
    snapshot: &'a WorkOutlineSnapshot,
) -> impl Iterator<Item = ProjectCard> + 'a {
    snapshot
        .user_action_requests
        .iter()
        .filter(|request| is_card(request))
        .filter(|request| {
            snapshot
                .item(&request.work_item_id)
                .is_some_and(|item| item.archived_at.is_none())
        })
        .map(move |request| ProjectCard {
            space_id: space_id.to_owned(),
            project_id: request.work_item_id.clone(),
            request_id: request.id.clone(),
            pending: model::card_pending_count(&request.facts).unwrap_or(0),
            confirm_at: model::card_auto_confirm_at(&request.facts),
        })
}

/// The card of the project whose Manager chat is `chat_id`: the Manager
/// chat's top bar carries the chip (route 2). Other chats carry none.
pub(crate) fn manager_card(
    space_id: &str,
    snapshot: &WorkOutlineSnapshot,
    chat_id: &str,
) -> Option<ProjectCard> {
    let project = snapshot
        .standing_roles
        .iter()
        .find(|role| {
            role.role == mast_proto::StandingRoleKind::Manager
                && role.current_chat_id.as_deref() == Some(chat_id)
        })?
        .scope_item_id
        .clone();
    project_cards(space_id, snapshot).find(|card| card.project_id == project)
}

/// What the chips and the bars show: cards counted together.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DirectiveSummary {
    /// Open cards (one per project).
    pub cards: usize,
    /// Rows to review across them.
    pub pending: usize,
    /// The nearest self-confirm among them.
    pub confirm_at: Option<i64>,
}

impl DirectiveSummary {
    pub(crate) fn of<'a>(cards: impl IntoIterator<Item = &'a ProjectCard>) -> Self {
        cards
            .into_iter()
            .fold(Self::default(), |mut summary, card| {
                summary.cards += 1;
                summary.pending += card.pending;
                summary.confirm_at = match (summary.confirm_at, card.confirm_at) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                summary
            })
    }

    /// Every open card in `spaces`.
    pub(crate) fn of_spaces(spaces: &[SpaceSnapshot]) -> Self {
        let cards: Vec<ProjectCard> = spaces
            .iter()
            .flat_map(|space| project_cards(&space.space_id, &space.snapshot).collect::<Vec<_>>())
            .collect();
        Self::of(&cards)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.cards == 0
    }

    /// The countdown to the nearest self-confirm (`5h`), while it is ahead.
    pub(crate) fn countdown(&self, now_ms: i64) -> Option<String> {
        self.confirm_at
            .filter(|at| *at > now_ms)
            .map(|at| short_countdown(at - now_ms))
    }

    /// Route 2, the header chip: `Directives: 4 to review · confirms 5h`.
    /// `countdown` is off in Compact. `None` when no card is open.
    pub(crate) fn chip_label(&self, now_ms: i64, countdown: bool) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let mut label = if self.pending > 0 {
            format!("Directives: {} to review", self.pending)
        } else {
            "Directives: review".to_owned()
        };
        if countdown && let Some(left) = self.countdown(now_ms) {
            label.push_str(&format!(" \u{00b7} confirms {left}"));
        }
        Some(label)
    }

    /// Route 3, the Compact status bar item: `directives 4 · 5h`.
    pub(crate) fn status_label(&self, now_ms: i64, countdown: bool) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let mut label = format!("directives {}", self.pending);
        if countdown && let Some(left) = self.countdown(now_ms) {
            label.push_str(&format!(" \u{00b7} {left}"));
        }
        Some(label)
    }

    /// Route 3, the menu bar line: the chip's words, always with the countdown.
    pub(crate) fn menu_line(&self, now_ms: i64) -> Option<String> {
        self.chip_label(now_ms, true)
    }
}

/// `12m`, `5h`, `2d`: the bars' short countdown (the card rows keep the long form).
pub(crate) fn short_countdown(remaining_ms: i64) -> String {
    let minutes = remaining_ms.max(0) / MINUTE_MS;
    if minutes < 1 {
        "<1m".to_owned()
    } else if minutes < 60 {
        format!("{minutes}m")
    } else if minutes < 24 * 60 {
        format!("{}h", minutes / 60)
    } else {
        format!("{}d", minutes / (24 * 60))
    }
}

/// Route 1: the Needs you entry's counts. FYI (notices, directive cards,
/// FYI-priority requests) is counted apart so it never reads as a stuck worker.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct NeedsYouSplit {
    /// Everything that is not FYI: blocking, ready to merge, native inputs and
    /// instruction proposals.
    pub waiting: usize,
    pub fyi: usize,
}

impl NeedsYouSplit {
    pub(crate) fn total(&self) -> usize {
        self.waiting + self.fyi
    }

    /// The grey chip beside the entry: `+1 FYI`.
    pub(crate) fn fyi_label(&self) -> Option<String> {
        (self.fyi > 0).then(|| format!("+{} FYI", self.fyi))
    }
}

/// Split what `needs_you_count` counts into waiting and FYI.
pub(crate) fn needs_you_split(spaces: &[SpaceSnapshot], native: usize) -> NeedsYouSplit {
    let mut split = NeedsYouSplit {
        waiting: native + pending_instruction_proposals(spaces).count(),
        fyi: 0,
    };
    for request in spaces
        .iter()
        .flat_map(|space| space.snapshot.user_action_requests.iter())
        .filter(|request| request.is_unresolved())
    {
        if NeedsGroup::of(request.effective_kind(), request.priority) == NeedsGroup::Fyi {
            split.fyi += 1;
        } else {
            split.waiting += 1;
        }
    }
    split
}

/// Route 5: the engine's per-project directive notices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirectiveNotice {
    /// `D-57 confirmed itself after 24 hours`: Undo is still possible.
    AutoConfirmed,
    /// `2 proposed directives lapsed unreviewed: …`: Accept anyway brings them back.
    Lapsed,
}

impl DirectiveNotice {
    pub(crate) fn of_key(key: Option<&str>) -> Option<Self> {
        let key = key?;
        if key.starts_with(DIRECTIVE_AUTOCONFIRM_NOTICE_PREFIX) {
            Some(Self::AutoConfirmed)
        } else if key.starts_with(DIRECTIVE_LAPSED_NOTICE_PREFIX) {
            Some(Self::Lapsed)
        } else {
            None
        }
    }

    /// The notice's action. The notice carries labels, not ids, so the action
    /// opens the project's Directives section on the rows it names, where the
    /// row's own Undo or Accept anyway answers it.
    pub(crate) fn action_label(self) -> &'static str {
        match self {
            Self::AutoConfirmed => "Undo",
            Self::Lapsed => "Accept anyway",
        }
    }

    pub(crate) fn slug(self) -> &'static str {
        match self {
            Self::AutoConfirmed => "undo",
            Self::Lapsed => "accept-anyway",
        }
    }
}

#[cfg(test)]
#[path = "directive_routes_tests.rs"]
mod tests;
