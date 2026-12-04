use std::sync::Arc;

use mast_proto::directives::{CARD_FACT_AUTO_CONFIRMS_AT, CARD_FACT_CHANGED, CARD_FACT_NEW};
use mast_proto::work_outline_user_actions::{
    RequestFact, UserActionKind, UserActionPriority, UserActionRequestView,
};

use super::*;
use crate::work_outline::required_actions::fixture::{NOW, request, resolve};
use crate::work_outline::store::fixture_ids::{API, CHAT_API, CHAT_UI, UI};

const HOUR: i64 = 3_600_000;

fn fact(label: &str, value: impl ToString) -> RequestFact {
    RequestFact {
        label: label.into(),
        value: value.to_string(),
    }
}

fn card(
    id: &str,
    project: &str,
    new: usize,
    changed: usize,
    confirm_at: Option<i64>,
) -> UserActionRequestView {
    let mut card = request(id, "s1", project, "", "Hand-off contents");
    card.kind = Some(UserActionKind::Review);
    card.priority = Some(UserActionPriority::Fyi);
    card.dedupe_key = Some(format!("directives:{project}"));
    card.facts = vec![fact(CARD_FACT_NEW, new), fact(CARD_FACT_CHANGED, changed)];
    if let Some(at) = confirm_at {
        card.facts.push(fact(CARD_FACT_AUTO_CONFIRMS_AT, at));
    }
    card
}

fn spaces(requests: Vec<UserActionRequestView>) -> Vec<SpaceSnapshot> {
    let mut snapshot = crate::work_outline::store::fixture_snapshot("s1");
    snapshot.user_action_requests = requests;
    vec![SpaceSnapshot {
        space_id: "s1".into(),
        label: "Space".into(),
        snapshot: Arc::new(snapshot),
    }]
}

/// Every open card in `spaces`.
fn summary_of(spaces: &[SpaceSnapshot]) -> DirectiveSummary {
    let cards: Vec<ProjectCard> = spaces
        .iter()
        .flat_map(|space| project_cards(&space.space_id, &space.snapshot).collect::<Vec<_>>())
        .collect();
    DirectiveSummary::of(&cards)
}

#[test]
fn cards_read_counts_and_countdown_from_facts() {
    let spaces = spaces(vec![
        card("c-api", API, 2, 1, Some(NOW + 5 * HOUR + 12 * 60_000)),
        card("c-ui", UI, 1, 0, Some(NOW + 9 * HOUR)),
        request("plain", "s1", UI, CHAT_UI, "Pick one"),
    ]);
    let cards: Vec<ProjectCard> = project_cards("s1", &spaces[0].snapshot).collect();
    assert_eq!(cards.len(), 2);
    assert_eq!((cards[0].project_id.as_str(), cards[0].pending), (API, 3));
    let summary = summary_of(&spaces);
    assert_eq!((summary.cards, summary.pending), (2, 4));
    assert_eq!(summary.confirm_at, Some(NOW + 5 * HOUR + 12 * 60_000));
    assert_eq!(
        summary.chip_label(NOW, true).as_deref(),
        Some("Directives: 4 to review \u{b7} confirms 5h")
    );
    assert_eq!(
        summary.chip_label(NOW, false).as_deref(),
        Some("Directives: 4 to review")
    );
    assert_eq!(summary.menu_line(NOW), summary.chip_label(NOW, true));
}

#[test]
fn no_card_means_no_chip_and_a_passed_countdown_is_dropped() {
    let empty = summary_of(&spaces(vec![]));
    assert!(empty.is_empty());
    assert_eq!(empty.chip_label(NOW, true), None);
    let summary = summary_of(&spaces(vec![card("c", API, 1, 0, Some(NOW - 1))]));
    assert_eq!(
        summary.chip_label(NOW, true).as_deref(),
        Some("Directives: 1 to review")
    );
}

#[test]
fn closed_deduped_and_other_keys_are_not_cards() {
    let mut closed = card("closed", API, 1, 0, None);
    resolve(&mut closed, NOW, None);
    let mut deduped = card("dup", API, 1, 0, None);
    deduped.deduped = true;
    let mut notice = card("notice", UI, 1, 0, None);
    notice.dedupe_key = Some(format!("directive-autoconfirm:{UI}"));
    assert!(summary_of(&spaces(vec![closed, deduped, notice])).is_empty());
}

#[test]
fn only_the_project_managers_chat_gets_the_card() {
    let mut snapshot = crate::work_outline::store::fixture_snapshot("s1");
    snapshot.user_action_requests =
        vec![card("c-api", API, 1, 0, None), card("c-ui", UI, 2, 0, None)];
    snapshot.standing_roles.push(mast_proto::StandingRole {
        id: mast_proto::standing_role_id(mast_proto::StandingRoleKind::Manager, API),
        role: mast_proto::StandingRoleKind::Manager,
        scope_item_id: API.into(),
        current_chat_id: Some(CHAT_API.into()),
        chain: vec![CHAT_API.into()],
        fallback_chain: Vec::new(),
        state: mast_proto::StandingRoleState::Idle,
        worker_model: None,
        read_only: None,
        disabled_at_ms: None,
    });
    assert_eq!(
        manager_card("s1", &snapshot, CHAT_API).map(|card| card.request_id),
        Some("c-api".into())
    );
    assert_eq!(
        manager_card("s1", &snapshot, CHAT_UI),
        None,
        "a worker chat carries no chip"
    );
    snapshot
        .user_action_requests
        .retain(|request| request.id != "c-api");
    assert_eq!(
        manager_card("s1", &snapshot, CHAT_API),
        None,
        "no card, no chip"
    );
}

#[test]
fn needs_you_counts_fyi_apart() {
    let mut blocking = request("b", "s1", API, CHAT_API, "Which provider?");
    blocking.priority = Some(UserActionPriority::Blocking);
    let mut notice = request(
        "n",
        "s1",
        UI,
        CHAT_UI,
        "D-57 confirmed itself after 24 hours",
    );
    notice.kind = Some(UserActionKind::Notice);
    let split = needs_you_split(
        &spaces(vec![
            blocking,
            request("ask", "s1", UI, CHAT_UI, "Ok?"),
            notice,
            card("c", API, 1, 0, None),
        ]),
        1,
    );
    assert_eq!(split, NeedsYouSplit { waiting: 3, fyi: 2 });
    assert_eq!(split.total(), 5);
    assert_eq!(split.fyi_label().as_deref(), Some("+2 FYI"));
    assert_eq!(NeedsYouSplit { waiting: 1, fyi: 0 }.fyi_label(), None);
}

#[test]
fn split_total_matches_needs_you_count() {
    let spaces = spaces(vec![
        card("c", API, 1, 0, None),
        request("ask", "s1", UI, CHAT_UI, "Ok?"),
    ]);
    assert_eq!(
        needs_you_split(&spaces, 2).total(),
        crate::work_outline::required_actions::needs_you_count(&spaces, 2)
    );
}

#[test]
fn notices_name_their_action() {
    assert_eq!(
        DirectiveNotice::of_key(Some("directive-autoconfirm:p")),
        Some(DirectiveNotice::AutoConfirmed)
    );
    assert_eq!(
        DirectiveNotice::of_key(Some("directive-lapsed:p")),
        Some(DirectiveNotice::Lapsed)
    );
    assert_eq!(DirectiveNotice::of_key(Some("directives:p")), None);
    assert_eq!(DirectiveNotice::of_key(None), None);
    assert_eq!(DirectiveNotice::AutoConfirmed.action_label(), "Undo");
    assert_eq!(DirectiveNotice::Lapsed.action_label(), "Accept anyway");
}

#[test]
fn short_countdown_rounds_down_to_one_unit() {
    assert_eq!(short_countdown(30_000), "<1m");
    assert_eq!(short_countdown(12 * 60_000), "12m");
    assert_eq!(short_countdown(5 * HOUR + 59 * 60_000), "5h");
    assert_eq!(short_countdown(50 * HOUR), "2d");
}

#[test]
fn a_card_on_an_archived_item_is_left_out() {
    let mut snapshot = crate::work_outline::store::fixture_snapshot("s1");
    snapshot.user_action_requests =
        vec![card("c-api", API, 1, 0, None), card("c-ui", UI, 2, 0, None)];
    for item in &mut snapshot.items {
        if item.id == API {
            item.archived_at = Some(NOW - HOUR);
        }
    }
    let cards: Vec<ProjectCard> = project_cards("s1", &snapshot).collect();
    assert_eq!(
        cards
            .iter()
            .map(|card| card.project_id.as_str())
            .collect::<Vec<_>>(),
        [UI]
    );
}
