//! The card reconciler (acceptance rows A1 to A13). Most cases run the pure
//! [`plan`] against a small in-memory stand-in for the registry's request
//! rules (a create with a used operation id and other content is
//! `OperationConflict`, an update replaces the content, a resolve is
//! monotone); the rest run [`reconcile_card_space`] against a real host.

use std::sync::Arc;

use mast_proto::directives::{
    DIRECTIVE_AUTOCONFIRM_NOTICE_PREFIX, DIRECTIVE_CARD_KEY_PREFIX, DIRECTIVE_LAPSED_NOTICE_PREFIX, DirectiveApproval,
    DirectiveDecision, DirectiveDecisionAction, DirectiveKind, DirectiveMark, DirectiveScope, DirectiveSource,
    DirectiveStatus, DirectiveView, ProposeDirectiveParams, ReviewDirectivesParams, UNREVIEWED_REASON, limits, text_hash,
};
use mast_proto::work_outline::{SetDirectiveAutoAcceptParams, WorkOutlineActor, WorkOutlineActorKind};
use mast_proto::work_outline_user_actions::{
    UserActionKind, UserActionOriginKind, UserActionPriority, UserActionRequestState, UserActionRequestView,
    UserActionResolution,
};
use mast_proto::{
    CreateWorkItemParams, UpdateWorkItemParams, WorkItemChanges, WorkOutlineMutation, WorkOutlinePlacement,
};

use super::*;

const SPACE: &str = "sp-1";
const PROJECT: &str = "p-1";
const MINUTE: i64 = 60 * 1000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
const T0: i64 = 1_700_000_000_000;

// ── fixtures ────────────────────────────────────────────────────────────────

fn row(
    id: &str,
    label: &str,
    source: DirectiveSource,
    status: DirectiveStatus,
    provisional: bool,
    created_at: i64,
) -> DirectiveView {
    let approved = status == DirectiveStatus::Active && !provisional;
    DirectiveView {
        id: id.into(),
        label: label.into(),
        space_id: SPACE.into(),
        project_item_id: None,
        scope: DirectiveScope::space_root(),
        kind: DirectiveKind::Rule,
        topic: String::new(),
        text: format!("Text of {label}"),
        proposed_text: None,
        source,
        status,
        provisional,
        approved,
        weight: Default::default(),
        undoable: false,
        migration_choice: false,
        overrides: None,
        offered_supersedes: Vec::new(),
        ledger_version: 0,
        supersedes: Vec::new(),
        expires_when: None,
        copies: Vec::new(),
        review: None,
        auto_confirmed_at: None,
        expiry: None,
        rejection: None,
        rationale: None,
        created_by: None,
        created_at,
        updated_at: created_at,
    }
}

fn cited() -> DirectiveSource {
    DirectiveSource::UserMessage {
        chat_id: "c1".into(),
        message_id: "m1".into(),
        excerpt: "instead".into(),
        content_hash: text_hash("instead"),
    }
}

fn agent_source() -> DirectiveSource {
    DirectiveSource::Agent { chat_id: "c1".into() }
}

fn import_source() -> DirectiveSource {
    DirectiveSource::Import { locator: "CLAUDE.md".into() }
}

/// An agent proposal, not in force.
fn proposed(id: &str, label: &str, created_at: i64) -> DirectiveView {
    row(id, label, agent_source(), DirectiveStatus::Proposed, false, created_at)
}

/// A row citing the user, in force until it confirms itself.
fn provisional(id: &str, label: &str, created_at: i64) -> DirectiveView {
    row(id, label, cited(), DirectiveStatus::Active, true, created_at)
}

/// A row citing the user that confirmed itself after 24 hours.
fn confirmed(id: &str, label: &str, created_at: i64) -> DirectiveView {
    let mut view = row(id, label, cited(), DirectiveStatus::Active, false, created_at);
    view.auto_confirmed_at = Some(created_at + limits::AUTO_CONFIRM_MS);
    view
}

/// An agent proposal nobody reviewed for 7 days.
fn lapsed(id: &str, label: &str, created_at: i64) -> DirectiveView {
    let status = DirectiveStatus::Rejected { reason: Some(UNREVIEWED_REASON.to_owned()) };
    row(id, label, agent_source(), status, false, created_at)
}

fn approved(id: &str, label: &str, created_at: i64) -> DirectiveView {
    let mut view = row(id, label, agent_source(), DirectiveStatus::Active, false, created_at);
    view.review = Some(DirectiveApproval { by: WorkOutlineActor::default(), at: created_at, text: None, supersedes: None, lapse_set: false });
    view
}

fn project(auto_accept: bool) -> ProjectInfo {
    ProjectInfo { id: PROJECT.into(), title: "Alpha".into(), auto_accept }
}

fn card_key() -> String {
    format!("{DIRECTIVE_CARD_KEY_PREFIX}{PROJECT}")
}

fn autoconfirm_key() -> String {
    format!("{DIRECTIVE_AUTOCONFIRM_NOTICE_PREFIX}{PROJECT}")
}

fn lapsed_key() -> String {
    format!("{DIRECTIVE_LAPSED_NOTICE_PREFIX}{PROJECT}")
}

fn request(id: &str, key: &str, created_at: i64) -> UserActionRequestView {
    UserActionRequestView {
        options: Vec::new(),
        links: Vec::new(),
        facts: Vec::new(),
        kind: Some(UserActionKind::Review),
        priority: Some(UserActionPriority::Fyi),
        id: id.into(),
        space_id: SPACE.into(),
        work_item_id: PROJECT.into(),
        chat_id: String::new(),
        origin_kind: UserActionOriginKind::System,
        message_id: None,
        tool_call_id: None,
        text: String::new(),
        info: None,
        dedupe_key: Some(key.into()),
        created_by: None,
        created_at,
        state: UserActionRequestState::Open,
        resolution: None,
        deduped: false,
        origin_chat_available: false,
    }
}

fn resolved_by(mut request: UserActionRequestView, kind: WorkOutlineActorKind, at: i64) -> UserActionRequestView {
    request.state = UserActionRequestState::Resolved;
    request.resolution = Some(UserActionResolution {
        outcome: Some("done".into()),
        values: None,
        via: None,
        by: WorkOutlineActor { kind, device_id: "dev-a".into(), chat_id: None, message_id: None },
        at,
        note: None,
        answer: None,
    });
    request
}

/// The registry's request rules, as far as the reconciler depends on them.
#[derive(Default)]
struct Sim {
    requests: Vec<UserActionRequestView>,
    /// Requests the registry still holds but the reconciler no longer reads
    /// (older than the most recently resolved ones).
    aged_out: Vec<UserActionRequestView>,
    conflicts: usize,
}

impl Sim {
    fn plan(&self, views: &[DirectiveView], projects: &[ProjectInfo], now_ms: i64) -> Vec<Step> {
        plan(&Inputs { space_id: SPACE, views, projects, requests: &self.requests, now_ms })
    }

    fn apply(&mut self, steps: &[Step], now: i64) {
        for step in steps {
            match step {
                Step::Create(draft) => {
                    let id = mast_proto::derive_id(&draft.operation_id, "request");
                    let stored = self
                        .requests
                        .iter()
                        .chain(&self.aged_out)
                        .find(|request| request.id == id)
                        .map(|request| content_hash(&request.text, &request.facts, request.priority));
                    match stored {
                        Some(hash) => {
                            if hash != draft.hash() {
                                self.conflicts += 1;
                            }
                        }
                        None => {
                            let mut created = request(&id, &draft.key, now);
                            created.kind = Some(draft.kind);
                            created.text = draft.text.clone();
                            created.facts = draft.facts.clone();
                            created.work_item_id = draft.project.clone();
                            self.requests.push(created);
                        }
                    }
                }
                Step::Update { request_id, draft } => {
                    let stored = self.requests.iter_mut().find(|request| request.id == *request_id).unwrap();
                    stored.text = draft.text.clone();
                    stored.facts = draft.facts.clone();
                }
                Step::Resolve { request_id, .. } => {
                    let index = self.requests.iter().position(|request| request.id == *request_id).unwrap();
                    let stored = self.requests[index].clone();
                    if stored.is_open() {
                        self.requests[index] = resolved_by(stored, WorkOutlineActorKind::System, now);
                    }
                }
            }
        }
    }

    /// The request leaves the window the reconciler reads; the registry keeps it.
    fn age_out(&mut self, request_id: &str) {
        let index = self.requests.iter().position(|request| request.id == request_id).unwrap();
        self.aged_out.push(self.requests.remove(index));
    }

    /// More resolved requests than the reconciler reads for the Space.
    fn add_resolved_fillers(&mut self, count: i64, first_at: i64) {
        for i in 0..count {
            let filler = request(&format!("filler-{i}"), "other-key", first_at + i);
            self.requests.push(resolved_by(filler, WorkOutlineActorKind::System, first_at + i));
        }
    }

    fn open(&self, key: &str) -> Vec<&UserActionRequestView> {
        self.requests.iter().filter(|request| request.is_open() && request.dedupe_key.as_deref() == Some(key)).collect()
    }

    /// The open card of the project.
    fn card(&self) -> UserActionRequestView {
        self.open(&card_key())[0].clone()
    }
}

fn creates(steps: &[Step]) -> Vec<&Draft> {
    steps.iter().filter_map(|step| if let Step::Create(draft) = step { Some(draft) } else { None }).collect()
}

fn fact_value<'a>(facts: &'a [RequestFact], label: &str) -> Option<&'a str> {
    facts.iter().find(|fact| fact.label == label).map(|fact| fact.value.as_str())
}

// ── A1, A2, A3: replay, restart and two devices ─────────────────────────────

#[test]
fn restart_after_create_reuses_the_card() {
    let projects = [project(false)];
    let mut views = vec![proposed("d1", "D-1", T0)];
    let mut sim = Sim::default();
    let steps = sim.plan(&views, &projects, T0 + 1);
    let Step::Create(first) = steps[0].clone() else { panic!("expected a create") };
    assert_eq!(steps.len(), 1);
    sim.apply(&steps, T0 + 1);
    // A restart reads the card and writes nothing.
    assert!(sim.plan(&views, &projects, T0 + 2).is_empty());
    // A row that arrived since updates the same card.
    views.push(proposed("d2", "D-2", T0 + 3));
    let steps = sim.plan(&views, &projects, T0 + 4);
    let card_id = mast_proto::derive_id(&first.operation_id, "request");
    assert!(matches!(&steps[..], [Step::Update { request_id, .. }] if *request_id == card_id));
    sim.apply(&steps, T0 + 4);
    // The first create replayed after that is a conflict, never a second card.
    sim.apply(&[Step::Create(first)], T0 + 5);
    assert_eq!(sim.conflicts, 1);
    assert_eq!(sim.requests.len(), 1);
    assert!(sim.plan(&views, &projects, T0 + 6).is_empty());
}

#[test]
fn lost_reply_replays_create_and_update() {
    let projects = [project(false)];
    let mut views = vec![proposed("d1", "D-1", T0)];
    let mut sim = Sim::default();
    let steps = sim.plan(&views, &projects, T0 + 1);
    // The reply was lost, so the same step runs again: one card, no conflict.
    sim.apply(&steps, T0 + 1);
    sim.apply(&steps, T0 + 2);
    assert_eq!((sim.requests.len(), sim.conflicts), (1, 0));
    assert!(sim.plan(&views, &projects, T0 + 3).is_empty());
    // An update that already landed writes nothing on the next read.
    views.push(proposed("d2", "D-2", T0 + 4));
    let steps = sim.plan(&views, &projects, T0 + 5);
    assert_eq!(steps.len(), 1);
    sim.apply(&steps, T0 + 5);
    sim.apply(&steps, T0 + 6);
    assert_eq!(sim.requests.len(), 1);
    assert!(sim.plan(&views, &projects, T0 + 7).is_empty());
}

#[test]
fn create_conflict_means_already_created() {
    let projects = [project(false)];
    let mut views = vec![proposed("d1", "D-1", T0)];
    let mut sim = Sim::default();
    let steps = sim.plan(&views, &projects, T0 + 1);
    let Step::Create(mut stale) = steps[0].clone() else { panic!("expected a create") };
    sim.apply(&steps, T0 + 1);
    // Another row arrived, and the lost create is replayed with other facts.
    views.push(proposed("d2", "D-2", T0 + 2));
    stale.facts.push(fact(CARD_FACT_NEW, 2));
    sim.apply(&[Step::Create(stale)], T0 + 3);
    assert_eq!(sim.conflicts, 1);
    // The next read finds the card by its key and updates it.
    let steps = sim.plan(&views, &projects, T0 + 4);
    assert!(creates(&steps).is_empty());
    assert!(matches!(&steps[..], [Step::Update { .. }]));
}

#[test]
fn two_devices_converge_on_one_card() {
    let projects = [project(false)];
    let views = vec![proposed("d1", "D-1", T0), provisional("d2", "D-2", T0 + 1)];
    let mut sim = Sim::default();
    let device_a = sim.plan(&views, &projects, T0 + 10);
    let device_b = sim.plan(&views, &projects, T0 + 5 * MINUTE);
    assert_eq!(device_a, device_b);
    sim.apply(&device_a, T0 + 10);
    sim.apply(&device_b, T0 + 11);
    assert_eq!((sim.requests.len(), sim.conflicts), (1, 0));
    assert!(sim.plan(&views, &projects, T0 + 20).is_empty());
}

// ── A4, A12: a person's resolve suppresses, the reconciler's never does ─────

#[test]
fn user_resolved_card_returns_only_for_a_newer_row() {
    let projects = [project(false)];
    let mut views = vec![proposed("d1", "D-1", T0)];
    let mut sim = Sim::default();
    sim.requests.push(resolved_by(request("old", &card_key(), T0 + 5), WorkOutlineActorKind::User, T0 + 20));
    assert!(sim.plan(&views, &projects, T0 + 30).is_empty());
    views.push(proposed("d2", "D-2", T0 + 40));
    let steps = sim.plan(&views, &projects, T0 + 50);
    let drafts = creates(&steps);
    assert_eq!(drafts.len(), 1);
    let pending: Vec<&DirectiveView> = views.iter().collect();
    assert_eq!(drafts[0].operation_id, card_operation_id(SPACE, PROJECT, &pending, Some("old")));
    sim.apply(&steps, T0 + 50);
    assert_eq!(sim.open(&card_key()).len(), 1);
}

#[test]
fn late_synced_row_older_than_a_system_resolve_raises_a_card() {
    let projects = [project(false)];
    let views = vec![proposed("d1", "D-1", T0 + 50)];
    let mut sim = Sim::default();
    sim.requests.push(resolved_by(request("old", &card_key(), T0), WorkOutlineActorKind::System, T0 + 100));
    let steps = sim.plan(&views, &projects, T0 + 200);
    assert_eq!(creates(&steps).len(), 1);
}

#[test]
fn a_card_returns_after_the_previous_one_aged_out_of_the_window() {
    let projects = [project(false)];
    let mut views = vec![proposed("d1", "D-1", T0)];
    let mut sim = Sim::default();
    let steps = sim.plan(&views, &projects, T0 + 1);
    let Step::Create(first) = steps[0].clone() else { panic!("expected a create") };
    sim.apply(&steps, T0 + 1);
    let first_id = sim.card().id;
    // The user closes it, then more requests resolve than the window holds.
    sim.requests[0] = resolved_by(sim.requests[0].clone(), WorkOutlineActorKind::User, T0 + 10);
    sim.add_resolved_fillers(51, T0 + 11);
    sim.age_out(&first_id);
    views.push(proposed("d2", "D-2", T0 + 100));
    let steps = sim.plan(&views, &projects, T0 + 101);
    let drafts = creates(&steps);
    assert_eq!(drafts.len(), 1);
    assert_ne!(drafts[0].operation_id, first.operation_id);
    sim.apply(&steps, T0 + 101);
    assert_eq!(sim.conflicts, 0);
    assert_eq!(sim.open(&card_key()).len(), 1);
    assert!(sim.plan(&views, &projects, T0 + 102).is_empty());
}

#[test]
fn the_card_operation_id_ignores_the_order_of_the_rows() {
    let (a, b) = (proposed("d1", "D-1", T0), provisional("d2", "D-2", T0 + 5));
    let forward = card_operation_id(SPACE, PROJECT, &[&a, &b], None);
    assert_eq!(forward, card_operation_id(SPACE, PROJECT, &[&b, &a], None));
    assert_ne!(forward, card_operation_id(SPACE, PROJECT, &[&a], None));
    assert_ne!(forward, card_operation_id(SPACE, PROJECT, &[&a, &b], Some("old")));
    assert!(forward.chars().count() <= 64);
}

// ── A5: the engine is the only closer ───────────────────────────────────────

#[test]
fn empty_pending_set_resolves_once() {
    let projects = [project(false)];
    let mut views = vec![proposed("d1", "D-1", T0)];
    let mut sim = Sim::default();
    let steps = sim.plan(&views, &projects, T0 + 1);
    sim.apply(&steps, T0 + 1);
    // The row is approved on some device: the reconciler closes the card.
    views = vec![approved("d1", "D-1", T0)];
    let steps = sim.plan(&views, &projects, T0 + 2);
    assert!(matches!(&steps[..], [Step::Resolve { note, .. }] if *note == NO_PENDING_NOTE));
    sim.apply(&steps, T0 + 2);
    assert!(sim.open(&card_key()).is_empty());
    // A second device finds nothing open and writes nothing.
    assert!(sim.plan(&views, &projects, T0 + 3).is_empty());
}

// ── A6, A7: notices ─────────────────────────────────────────────────────────

#[test]
fn auto_confirm_notice_is_keyed_and_idempotent() {
    let projects = [project(false)];
    let now = T0 + 5 * DAY;
    let mut views = vec![confirmed("d21", "D-21", T0), confirmed("d22", "D-22", T0 + HOUR)];
    let mut sim = Sim::default();
    let steps = sim.plan(&views, &projects, now);
    let drafts = creates(&steps);
    assert_eq!(steps.len(), 1, "no card: nothing is pending");
    assert_eq!(drafts[0].key, autoconfirm_key());
    assert_eq!(drafts[0].kind, UserActionKind::Notice);
    assert_eq!(drafts[0].text, "D-21, D-22 confirmed themselves after 24 hours");
    sim.apply(&steps, now);
    sim.apply(&steps, now);
    assert_eq!((sim.requests.len(), sim.conflicts), (1, 0));
    assert!(sim.plan(&views, &projects, now + 1).is_empty());
    // A third row confirms: the same notice is updated in place.
    views.push(confirmed("d23", "D-23", T0 + 2 * HOUR));
    let steps = sim.plan(&views, &projects, now + 2);
    assert!(matches!(&steps[..], [Step::Update { draft, .. }] if draft.text == "D-21, D-22, D-23 confirmed themselves after 24 hours"));
    sim.apply(&steps, now + 2);
    assert_eq!(sim.requests.len(), 1);
    // A person closes it: only a newer event raises another.
    let id = sim.requests[0].id.clone();
    sim.requests[0] = resolved_by(sim.requests[0].clone(), WorkOutlineActorKind::User, T0 + 3 * DAY);
    assert!(sim.plan(&views, &projects, now + 3).is_empty());
    views.push(confirmed("d24", "D-24", T0 + 3 * DAY));
    let steps = sim.plan(&views, &projects, now + 4);
    let drafts = creates(&steps);
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].text, "D-24 confirmed itself after 24 hours");
    let events = [(T0 + 3 * DAY + DAY, "D-24")];
    assert_eq!(drafts[0].operation_id, notice_operation_id(NoticeKind::AutoConfirm, SPACE, PROJECT, &events, Some(id.as_str())));
}

#[test]
fn unreviewed_lapse_notice() {
    let projects = [project(false)];
    let now = T0 + 8 * DAY;
    let views = vec![lapsed("d12", "D-12", T0), lapsed("d13", "D-13", T0 + HOUR)];
    let mut sim = Sim::default();
    let steps = sim.plan(&views, &projects, now);
    let drafts = creates(&steps);
    assert_eq!(steps.len(), 1, "a lapsed row is never pending, so there is no card");
    assert_eq!(drafts[0].key, lapsed_key());
    assert_eq!(drafts[0].text, "2 proposed directives lapsed unreviewed: D-12, D-13");
    sim.apply(&steps, now);
    assert!(sim.plan(&views, &projects, now + 1).is_empty());
}

#[test]
fn a_notice_returns_after_the_previous_one_aged_out_of_the_window() {
    let projects = [project(false)];
    let now = T0 + 5 * DAY;
    let mut views = vec![confirmed("d21", "D-21", T0), confirmed("d22", "D-22", T0 + HOUR)];
    let mut sim = Sim::default();
    let steps = sim.plan(&views, &projects, now);
    let Step::Create(first) = steps[0].clone() else { panic!("expected a create") };
    sim.apply(&steps, now);
    let first_id = sim.requests[0].id.clone();
    sim.requests[0] = resolved_by(sim.requests[0].clone(), WorkOutlineActorKind::User, T0 + 2 * DAY);
    sim.add_resolved_fillers(51, T0 + 2 * DAY + 1);
    sim.age_out(&first_id);
    views.push(confirmed("d23", "D-23", T0 + 3 * DAY));
    let steps = sim.plan(&views, &projects, now + 1);
    let drafts = creates(&steps);
    assert_eq!(drafts.len(), 1);
    assert_ne!(drafts[0].operation_id, first.operation_id);
    sim.apply(&steps, now + 1);
    assert_eq!(sim.conflicts, 0);
    assert_eq!(sim.open(&autoconfirm_key()).len(), 1);
}

#[test]
fn a_row_a_person_reviewed_never_produces_a_notice() {
    let projects = [project(false)];
    let now = T0 + 9 * DAY;
    let mut approved_after = confirmed("d1", "D-1", T0);
    approved_after.auto_confirmed_at = None;
    approved_after.review = Some(DirectiveApproval { by: WorkOutlineActor::default(), at: T0 + HOUR, text: None, supersedes: None, lapse_set: false });
    let mut rejected = lapsed("d2", "D-2", T0);
    rejected.rejection = Some(DirectiveMark { by: WorkOutlineActor::default(), at: T0 + HOUR, reason: None });
    let sim = Sim::default();
    assert!(sim.plan(&[approved_after, rejected], &projects, now).is_empty());
}

// ── A8: archived or removed projects ────────────────────────────────────────

#[test]
fn archived_project_closes_its_card() {
    let views = vec![proposed("d1", "D-1", T0), confirmed("d2", "D-2", T0)];
    let mut sim = Sim::default();
    sim.requests.push(request("card", &card_key(), T0 + 1));
    sim.requests.push(request("notice", &autoconfirm_key(), T0 + 2));
    let steps = sim.plan(&views, &[], T0 + 2 * DAY);
    assert_eq!(steps.len(), 2);
    assert!(steps.iter().all(|step| matches!(step, Step::Resolve { .. })));
    sim.apply(&steps, T0 + 2 * DAY);
    assert!(sim.open(&card_key()).is_empty() && sim.open(&autoconfirm_key()).is_empty());
    // Nothing new is raised for it.
    assert!(sim.plan(&views, &[], T0 + 2 * DAY + 1).is_empty());
}

// ── A9, A9b: the skip-review rule ───────────────────────────────────────────

#[test]
fn auto_accept_suppresses_user_cited_only() {
    let both = vec![provisional("d1", "D-1", T0), proposed("d2", "D-2", T0 + 1)];
    let mut sim = Sim::default();
    let steps = sim.plan(&both, &[project(false)], T0 + 10);
    sim.apply(&steps, T0 + 10);
    let card = sim.card();
    assert_eq!(fact_value(&card.facts, CARD_FACT_AUTO_CONFIRMS_AT), Some((T0 + DAY).to_string().as_str()));
    // The rule turns on: the card lists only the agent row, and writes no approval.
    let steps = sim.plan(&both, &[project(true)], T0 + 20);
    assert!(matches!(&steps[..], [Step::Update { .. }]), "{steps:?}");
    sim.apply(&steps, T0 + 20);
    let card = sim.card();
    assert_eq!(fact_value(&card.facts, CARD_FACT_NEW), Some("1"));
    assert_eq!(fact_value(&card.facts, CARD_FACT_AGENT_PROPOSALS), Some("1"));
    assert_eq!(fact_value(&card.facts, CARD_FACT_AUTO_CONFIRMS_AT), None);
    // With only the user-cited row left, the card resolves.
    let only_cited = vec![provisional("d1", "D-1", T0)];
    let steps = sim.plan(&only_cited, &[project(true)], T0 + 30);
    assert!(matches!(&steps[..], [Step::Resolve { .. }]));
    // And a row that confirms itself raises no notice while the rule is on.
    let confirmed_only = vec![confirmed("d1", "D-1", T0)];
    let quiet = Sim::default();
    assert!(quiet.plan(&confirmed_only, &[project(true)], T0 + 2 * DAY).is_empty());
}

#[test]
fn rule_off_reraises_pending_user_cited_rows() {
    let views = vec![provisional("d1", "D-1", T0 + 10)];
    let mut sim = Sim::default();
    // The reconciler's own resolve, written after the row was created.
    sim.requests.push(resolved_by(request("old", &card_key(), T0), WorkOutlineActorKind::System, T0 + 100));
    let steps = sim.plan(&views, &[project(false)], T0 + 200);
    assert_eq!(creates(&steps).len(), 1);
    // With the rule still on, nothing is raised.
    assert!(sim.plan(&views, &[project(true)], T0 + 200).is_empty());
}

// ── A10: clock skew ─────────────────────────────────────────────────────────

#[test]
fn skew_does_not_flap() {
    let projects = [project(false)];
    let due = T0 + DAY;
    let slow = vec![provisional("d1", "D-1", T0)];
    let fast = vec![confirmed("d1", "D-1", T0)];
    let mut sim = Sim::default();
    // Each device's own second pass writes nothing.
    let steps = sim.plan(&slow, &projects, due - 5 * MINUTE);
    sim.apply(&steps, due - 5 * MINUTE);
    assert!(sim.plan(&slow, &projects, due - 4 * MINUTE).is_empty());
    let steps = sim.plan(&fast, &projects, due + 5 * MINUTE);
    sim.apply(&steps, due + 5 * MINUTE);
    assert!(sim.plan(&fast, &projects, due + 6 * MINUTE).is_empty());
    // Once the slow clock passes the instant too, everything is quiet.
    assert!(sim.plan(&fast, &projects, due + 11 * MINUTE).is_empty());
    // A card a person closed is never raised again by either clock.
    let mut closed = Sim::default();
    closed.requests.push(resolved_by(request("old", &card_key(), T0), WorkOutlineActorKind::User, T0 + HOUR));
    assert!(closed.plan(&slow, &projects, due - 5 * MINUTE).is_empty());
}

// ── A11: limits ─────────────────────────────────────────────────────────────

#[test]
fn respects_request_limits() {
    let mut views: Vec<DirectiveView> = (0..40)
        .map(|i| {
            let mut view = proposed(&format!("d{i}"), &format!("D-{}", i + 1), T0 + i);
            view.supersedes = vec![format!("old{i}")];
            view
        })
        .collect();
    views.push(provisional("p", "D-41", T0));
    views.push(row("i", "D-42", import_source(), DirectiveStatus::Proposed, false, T0));
    let long = ProjectInfo { id: PROJECT.into(), title: "x".repeat(3_000), auto_accept: false };
    let sim = Sim::default();
    let steps = plan(&Inputs { space_id: SPACE, views: &views, projects: &[long], requests: &sim.requests, now_ms: T0 + 1 });
    let drafts = creates(&steps);
    assert_eq!(drafts.len(), 1);
    assert!(drafts[0].text.chars().count() <= 1_000);
    assert!(drafts[0].facts.len() <= 8);
    assert!(drafts[0].facts.iter().all(|fact| fact.label.chars().count() <= 40 && fact.value.chars().count() <= 120));
    assert_eq!(fact_value(&drafts[0].facts, CARD_FACT_DROPPED), Some("40"));
    // A notice names five labels and counts the rest.
    let confirmed_rows: Vec<DirectiveView> =
        (0..40).map(|i| confirmed(&format!("c{i}"), &format!("D-{}", i + 1), T0 + i)).collect();
    let steps = sim.plan(&confirmed_rows, &[project(false)], T0 + 3 * DAY);
    assert_eq!(creates(&steps)[0].text, "D-1, D-2, D-3, D-4, D-5 and 35 more confirmed themselves after 24 hours");
}

// ── A13: nothing depends on the device ──────────────────────────────────────

#[test]
fn two_zones_converge_and_the_second_pass_writes_nothing() {
    let projects = [project(false)];
    let views = vec![
        provisional("d1", "D-1", T0),
        proposed("d2", "D-2", T0 + MINUTE),
        row("d3", "D-3", import_source(), DirectiveStatus::Proposed, false, T0 + 2 * MINUTE),
    ];
    let mut sim = Sim::default();
    let (clock_a, clock_b) = (T0 + HOUR, T0 + HOUR + 7 * MINUTE);
    let device_a = sim.plan(&views, &projects, clock_a);
    let device_b = sim.plan(&views, &projects, clock_b);
    assert_eq!(device_a, device_b);
    let drafts = creates(&device_a);
    assert_eq!(drafts[0].params().priority, Some(UserActionPriority::Fyi));
    // The only time in the content is a UTC epoch in milliseconds.
    assert_eq!(fact_value(&drafts[0].facts, CARD_FACT_AUTO_CONFIRMS_AT), Some((T0 + DAY).to_string().as_str()));
    assert_eq!(drafts[0].text, "Hand-off contents: Alpha");
    sim.apply(&device_a, clock_a);
    assert!(sim.plan(&views, &projects, clock_a + 1).is_empty());
    assert!(sim.plan(&views, &projects, clock_b + 1).is_empty());
}

#[test]
fn the_title_says_import_when_every_pending_row_is_an_import() {
    let projects = [project(false)];
    let imports = vec![
        row("i1", "D-1", import_source(), DirectiveStatus::Proposed, false, T0),
        row("i2", "D-2", import_source(), DirectiveStatus::Proposed, false, T0),
    ];
    let sim = Sim::default();
    let steps = sim.plan(&imports, &projects, T0 + 1);
    assert_eq!(creates(&steps)[0].text, "Import 2 directives: Alpha");
    let mixed = vec![imports[0].clone(), proposed("d3", "D-3", T0)];
    let steps = sim.plan(&mixed, &projects, T0 + 1);
    assert_eq!(creates(&steps)[0].text, "Hand-off contents: Alpha");
    let drafts = creates(&steps);
    assert_eq!(fact_value(&drafts[0].facts, CARD_FACT_AGENT_PROPOSALS), Some("1"));
}

#[test]
fn next_deadline_is_the_earliest_confirm_or_lapse() {
    let views = vec![
        provisional("a", "D-1", T0 + HOUR),
        proposed("b", "D-2", T0),
        approved("c", "D-3", T0),
        lapsed("d", "D-4", T0 - 30 * DAY),
    ];
    assert_eq!(next_deadline(&views), Some(T0 + HOUR + limits::AUTO_CONFIRM_MS));
    assert_eq!(next_deadline(&[approved("c", "D-3", T0)]), None);
}

#[test]
fn next_deadline_includes_the_expiry_instant_of_a_row_in_force() {
    let mut expiring = approved("e", "D-5", T0);
    expiring.expires_when = Some(DirectiveExpiry::At { at: T0 + 10 * MINUTE });
    assert_eq!(next_deadline(&[expiring.clone()]), Some(T0 + 10 * MINUTE));
    let views = vec![provisional("a", "D-1", T0), expiring.clone()];
    assert_eq!(next_deadline(&views), Some(T0 + 10 * MINUTE));
    // A row that is no longer in force has nothing to wait for.
    let mut retired = lapsed("g", "D-6", T0 - 30 * DAY);
    retired.expires_when = expiring.expires_when;
    assert_eq!(next_deadline(&[retired]), None);
}

#[test]
fn the_loop_sleeps_until_the_deadline_at_most_five_minutes() {
    assert_eq!(sleep_for(None, T0), Duration::from_secs(300));
    assert_eq!(sleep_for(Some(T0 + 10_000), T0), Duration::from_millis(11_000));
    assert_eq!(sleep_for(Some(T0 + DAY), T0), Duration::from_secs(300));
    assert_eq!(sleep_for(Some(T0 - HOUR), T0), Duration::from_secs(1));
}

// ── against a real host ─────────────────────────────────────────────────────

struct Rig {
    _dir: tempfile::TempDir,
    host: WorkspaceHost,
    project: String,
}

fn actor(kind: WorkOutlineActorKind, chat: Option<&str>) -> WorkOutlineActor {
    WorkOutlineActor { kind, device_id: "dev-a".into(), chat_id: chat.map(str::to_owned), message_id: None }
}

fn user() -> WorkOutlineActor {
    actor(WorkOutlineActorKind::User, None)
}

fn agent() -> WorkOutlineActor {
    actor(WorkOutlineActorKind::Agent, Some("c1"))
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl Rig {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let host = WorkspaceHost::open(
            Arc::new(mast_sync::DocsStore::open(dir.path().join("store")).unwrap()),
            crate::workspace_host::WorkspaceHostConfig {
                device_id: "dev-a".into(),
                device_name: "Desktop".into(),
                platform: "linux".into(),
                org_id: "org".into(),
                user_id: "user".into(),
                edge: None,
            },
        )
        .unwrap();
        let path = dir.path().join("proj");
        std::fs::create_dir_all(&path).unwrap();
        host.create_space(SPACE, "dev-a", &path.to_string_lossy(), None, false).unwrap();
        host.create_chat("c1", Some(SPACE), Some("dev-a"), None, None).unwrap();
        let created = host
            .work_outline_mutate(
                &WorkOutlineMutation::CreateWorkItem(CreateWorkItemParams {
                    space_id: SPACE.into(),
                    parent_work_item_id: None,
                    placement: WorkOutlinePlacement::Last,
                    title: "Alpha".into(),
                    description: None,
                    status: None,
                    operation_id: "op-project".into(),
                }),
                &user(),
                &[],
            )
            .unwrap();
        let project = created.work_item_id.unwrap();
        host.work_outline_mutate(
            &WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
                work_item_id: project.clone(),
                changes: WorkItemChanges { is_project: Some(true), ..Default::default() },
                operation_id: "op-mark".into(),
            }),
            &user(),
            &[],
        )
        .unwrap();
        Rig { _dir: dir, host, project }
    }

    fn mutate(&self, who: &WorkOutlineActor, mutation: WorkOutlineMutation) -> mast_proto::WorkOutlineMutateReply {
        self.host.work_outline_mutate(&mutation, who, &[]).unwrap()
    }

    /// A Space-root proposal by the agent, `source` as given.
    fn propose(&self, op: &str, text: &str, source: Option<DirectiveSource>) -> String {
        let reply = self.mutate(
            &agent(),
            WorkOutlineMutation::ProposeDirective(Box::new(ProposeDirectiveParams {
                space_id: Some(SPACE.into()),
                scope: DirectiveScope::space_root(),
                kind: DirectiveKind::Decision,
                topic: String::new(),
                text: text.into(),
                source,
                supersedes: Vec::new(),
                expires_when: None,
                rationale: None,
                overrides: None,
                operation_id: op.into(),
            })),
        );
        reply.directive_id.unwrap()
    }

    fn approve(&self, op: &str, ids: &[&str]) {
        let decisions = ids
            .iter()
            .map(|id| DirectiveDecision {
                directive_id: (*id).to_owned(),
                action: DirectiveDecisionAction::Approve,
                text: None,
                supersedes: None,
                reason: None,
                expires_at: None,
            })
            .collect();
        self.mutate(
            &user(),
            WorkOutlineMutation::ReviewDirectives(Box::new(ReviewDirectivesParams {
                space_id: SPACE.into(),
                project_item_id: None,
                review_id: None,
                decisions,
                accept_all: None,
                operation_id: op.into(),
            })),
        );
    }

    fn set_skip_review(&self, op: &str, enabled: bool) {
        self.mutate(
            &user(),
            WorkOutlineMutation::SetDirectiveAutoAccept(Box::new(SetDirectiveAutoAcceptParams {
                work_item_id: self.project.clone(),
                enabled,
                operation_id: op.into(),
            })),
        );
    }

    fn pass(&self) -> Report {
        reconcile_card_space(&self.host, SPACE, now())
    }

    fn resolve(&self, who: &WorkOutlineActor, request_id: &str) {
        self.mutate(
            who,
            WorkOutlineMutation::ResolveUserActionRequest(ResolveUserActionRequestParams {
                outcome: Some("done".to_owned()),
                values: None,
                via: None,
                user_action_request_id: request_id.to_owned(),
                note: None,
                answer: None,
                operation_id: derived_id("test-resolve", &[request_id]),
            }),
        );
    }

    /// `count` system requests on the project, each resolved at once: enough
    /// of them push every older request out of the window the reconciler reads.
    fn resolve_fillers(&self, count: usize) {
        let system = actor(WorkOutlineActorKind::System, None);
        for i in 0..count {
            let operation_id = format!("filler-{i}");
            self.mutate(
                &system,
                WorkOutlineMutation::CreateUserActionRequest(CreateUserActionRequestParams {
                    options: Vec::new(),
                    links: Vec::new(),
                    facts: Vec::new(),
                    kind: Some(UserActionKind::Notice),
                    priority: Some(UserActionPriority::Fyi),
                    work_item_id: self.project.clone(),
                    origin: UserActionRequestOrigin {
                        kind: UserActionOriginKind::System,
                        chat_id: String::new(),
                        message_id: None,
                        tool_call_id: None,
                    },
                    text: "Filler".into(),
                    info: None,
                    dedupe_key: Some(format!("filler-{i}")),
                    operation_id: operation_id.clone(),
                }),
            );
            self.resolve(&system, &mast_proto::derive_id(&operation_id, "request"));
        }
    }

    fn open_cards(&self) -> Vec<UserActionRequestView> {
        let inputs = self.host.work_outline_inputs(SPACE);
        let key = format!("{DIRECTIVE_CARD_KEY_PREFIX}{}", self.project);
        mast_doc::materialize_work_outline(SPACE, &inputs)
            .user_action_requests
            .into_iter()
            .filter(|request| request.is_open() && request.dedupe_key.as_deref() == Some(key.as_str()))
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pending_row_raises_one_card_that_the_review_closes() {
    let rig = Rig::new();
    let first_row = rig.propose("op-1", "Use option A", None);
    let first = rig.pass();
    assert_eq!((first.created, first.updated, first.resolved, first.failed), (1, 0, 0, 0));
    let cards = rig.open_cards();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].priority, Some(UserActionPriority::Fyi));
    assert_eq!(cards[0].kind, Some(UserActionKind::Review));
    assert_eq!(cards[0].text, "Hand-off contents: Alpha");
    assert_eq!(cards[0].origin_kind, UserActionOriginKind::System);
    // The pass that follows the card's own write writes nothing.
    assert_eq!(rig.pass().writes(), 0);
    // A second proposal updates the same card in place.
    let second_row = rig.propose("op-2", "Use option B", None);
    let second = rig.pass();
    assert_eq!((second.created, second.updated), (0, 1));
    assert_eq!(rig.open_cards().len(), 1);
    assert_eq!(rig.open_cards()[0].id, cards[0].id);
    // The user reviews every row: the engine closes the card, once.
    rig.approve("rv-1", &[first_row.as_str(), second_row.as_str()]);
    let third = rig.pass();
    assert_eq!(third.resolved, 1);
    assert!(rig.open_cards().is_empty());
    assert_eq!(rig.pass().writes(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn create_conflict_against_the_registry_means_already_created() {
    let rig = Rig::new();
    rig.propose("op-1", "Use option A", None);
    let at = now();
    let views = rig.host.directive_views(SPACE, at);
    let (projects, requests) = read_outline(&rig.host, SPACE).unwrap();
    let steps = plan(&Inputs { space_id: SPACE, views: &views, projects: &projects, requests: &requests, now_ms: at });
    let Step::Create(mut draft) = steps[0].clone() else { panic!("expected a create") };
    assert_eq!(apply(&rig.host, &steps, true).report.created, 1);
    // The same operation id with other content is the registry's conflict.
    draft.facts.push(fact(CARD_FACT_NEW, 2));
    let replay = apply(&rig.host, &[Step::Create(draft)], true);
    assert_eq!((replay.report.created, replay.report.failed, replay.conflicts), (0, 0, 1));
    // The pass reads the card by its key and updates it.
    rig.propose("op-2", "Use option B", None);
    let report = rig.pass();
    assert_eq!((report.created, report.updated), (0, 1));
    assert_eq!(rig.open_cards().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn skip_review_rule_writes_no_approval() {
    let rig = Rig::new();
    rig.set_skip_review("op-skip-1", true);
    let id = rig.propose("op-1", "Desktop slots a to f", Some(cited()));
    let report = rig.pass();
    assert_eq!((report.created, report.updated, report.resolved), (0, 0, 0));
    assert!(rig.open_cards().is_empty());
    let view = rig.host.directive_views(SPACE, now()).into_iter().find(|view| view.id == id).unwrap();
    assert!(view.approved && view.undoable && view.review.is_none(), "the row stays undoable and in force");
    // Turning the rule off raises the card for the same rows.
    rig.set_skip_review("op-skip-2", false);
    assert_eq!(rig.pass().created, 1);
    assert_eq!(rig.open_cards().len(), 1);
    // A retry of the first toggle changes nothing.
    rig.set_skip_review("op-skip-1", true);
    assert_eq!(rig.pass().writes(), 0);
    assert_eq!(rig.open_cards().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_card_is_raised_after_more_than_fifty_requests_resolved_since_the_last_one() {
    let rig = Rig::new();
    rig.propose("op-1", "Use option A", None);
    assert_eq!(rig.pass().created, 1);
    let first = rig.open_cards().remove(0);
    rig.resolve(&user(), &first.id);
    rig.resolve_fillers(60);
    let (_, visible) = read_outline(&rig.host, SPACE).unwrap();
    assert!(visible.iter().all(|request| request.id != first.id), "the first card left the window");
    rig.propose("op-2", "Use option B", None);
    let report = rig.pass();
    assert_eq!((report.created, report.failed), (1, 0));
    let cards = rig.open_cards();
    assert_eq!(cards.len(), 1);
    assert_ne!(cards[0].id, first.id);
    assert_eq!(rig.pass().writes(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_skipped_create_does_not_mark_the_space_clean() {
    let rig = Rig::new();
    rig.propose("op-1", "Use option A", None);
    // Another request already holds the operation id the card will use.
    let at = now();
    let views = rig.host.directive_views(SPACE, at);
    let (projects, requests) = read_outline(&rig.host, SPACE).unwrap();
    let steps = plan(&Inputs { space_id: SPACE, views: &views, projects: &projects, requests: &requests, now_ms: at });
    let Step::Create(draft) = steps[0].clone() else { panic!("expected a create") };
    let mut squatter = draft.params();
    squatter.text = "Not the card".into();
    squatter.dedupe_key = Some("squatter".into());
    rig.mutate(&system_actor(&rig.host), WorkOutlineMutation::CreateUserActionRequest(squatter));

    let mut seen = Seen::default();
    let report = reconcile_with(&rig.host, SPACE, now(), &mut seen);
    assert_eq!((report.created, report.updated, report.failed), (0, 0, 0));
    assert!(seen.0.is_empty(), "the Space is not clean while its card is missing");
    assert!(rig.open_cards().is_empty());
    // The same inputs are read again, not skipped.
    reconcile_with(&rig.host, SPACE, now(), &mut seen);
    assert!(seen.0.is_empty());
    // A new row changes the operation id, and the card gets through.
    rig.propose("op-2", "Use option B", None);
    assert_eq!(reconcile_with(&rig.host, SPACE, now(), &mut seen).created, 1);
    assert_eq!(rig.open_cards().len(), 1);
}

// ── D-118 F6: a user review updates the card in the same call ───────────────

#[tokio::test(start_paused = true)]
async fn a_review_closes_the_card_in_the_same_call_with_one_commit_and_one_resolve() {
    let rig = Rig::new();
    for i in 0..240 {
        rig.propose(&format!("op-{i}"), &format!("Proposal number {i}"), None);
    }
    assert_eq!(rig.pass().created, 1);
    assert_eq!(rig.open_cards().len(), 1);
    let service = crate::work_outline::WorkOutlineService::new(rig.host.clone());
    let params = ReviewDirectivesParams {
        space_id: SPACE.into(),
        project_item_id: Some(rig.project.clone()),
        review_id: None,
        decisions: Vec::new(),
        accept_all: Some(mast_proto::directives::DirectiveAcceptScope::All),
        operation_id: "rv-all".into(),
    };
    let generation = rig.host.registry_generation();
    let resolves = rig.host.directive_resolve_count();
    let clock = tokio::time::Instant::now();

    let (_, report) = review_and_reconcile(&service, &rig.host, &params, now()).unwrap();

    // The card is closed by the same call: no debounce, no sleep.
    assert_eq!(report.resolved, 1);
    assert!(rig.open_cards().is_empty());
    assert_eq!(tokio::time::Instant::now(), clock, "the paused clock never advanced");
    // One commit for the review, one for the card's resolve.
    let commits = rig.host.registry_generation() - generation;
    assert_eq!(commits, 2);
    let resolved = rig.host.directive_resolve_count() - resolves;
    assert!(resolved <= commits, "{resolved} resolves for {commits} commits");
    let views = rig.host.directive_views(SPACE, now());
    assert!(views.iter().all(|view| view.approved), "every pending row was accepted");
}

#[tokio::test(start_paused = true)]
async fn a_review_that_leaves_nothing_pending_records_the_approved_base_in_its_commit() {
    let rig = Rig::new();
    for i in 0..3 {
        rig.propose(&format!("op-{i}"), &format!("Proposal number {i}"), None);
    }
    assert_eq!(rig.pass().created, 1);
    let service = crate::work_outline::WorkOutlineService::new(rig.host.clone());
    let project = Some(rig.project.as_str());
    assert!(super::super::ledger::approved_base(&rig.host, SPACE, project).is_none());
    let params = ReviewDirectivesParams {
        space_id: SPACE.into(),
        project_item_id: Some(rig.project.clone()),
        review_id: None,
        decisions: Vec::new(),
        accept_all: Some(mast_proto::directives::DirectiveAcceptScope::All),
        operation_id: "rv-all".into(),
    };
    let generation = rig.host.registry_generation();

    let (reply, report) = review_and_reconcile(&service, &rig.host, &params, now()).unwrap();

    assert_eq!(report.resolved, 1);
    // The base rides the review's commit (F4): still one commit for the
    // review and one for the card.
    assert_eq!(rig.host.registry_generation() - generation, 2);
    let base = super::super::ledger::approved_base(&rig.host, SPACE, project).expect("the approved base");
    assert_eq!(reply.directive_set_revision_id.as_deref(), Some(base.revision_id.as_str()));
    let revisions = rig.host.directive_set_revisions(SPACE);
    let recorded = revisions.iter().find(|r| r.id == base.revision_id).unwrap();
    let current = mast_proto::directives::current_entries(&rig.host.directive_views(SPACE, now()), project);
    assert_eq!(recorded.hash, mast_proto::directives::set_hash(&current), "the base is the set after the review");
    assert_eq!(recorded.entries.len(), 3);

    // A replay returns the same reply and records no second base.
    let (again, _) = review_and_reconcile(&service, &rig.host, &params, now()).unwrap();
    assert_eq!(again.directive_set_revision_id, reply.directive_set_revision_id);
    assert_eq!(rig.host.directive_set_revisions(SPACE).len(), revisions.len());
}

#[tokio::test(start_paused = true)]
async fn a_review_that_leaves_a_row_pending_records_no_base() {
    let rig = Rig::new();
    let first = rig.propose("op-1", "Use option A", None);
    rig.propose("op-2", "Use option B", None);
    let service = crate::work_outline::WorkOutlineService::new(rig.host.clone());
    let params = ReviewDirectivesParams {
        space_id: SPACE.into(),
        project_item_id: Some(rig.project.clone()),
        review_id: None,
        decisions: vec![mast_proto::directives::DirectiveDecision {
            directive_id: first,
            action: mast_proto::directives::DirectiveDecisionAction::Approve,
            text: None,
            supersedes: None,
            reason: None,
            expires_at: None,
        }],
        accept_all: None,
        operation_id: "rv-one".into(),
    };
    let (reply, _) = review_and_reconcile(&service, &rig.host, &params, now()).unwrap();
    assert_eq!(reply.directive_set_revision_id, None);
    assert!(super::super::ledger::approved_base(&rig.host, SPACE, Some(rig.project.as_str())).is_none());
}

#[test]
fn a_legacy_rule_waiting_for_its_choice_counts_on_the_card() {
    let mut legacy = row("d1", "D-1", cited(), DirectiveStatus::Active, false, T0);
    legacy.migration_choice = true;
    legacy.ledger_version = mast_proto::directives::LEDGER_VERSION_2;
    let fresh = row("d2", "D-2", DirectiveSource::Agent { chat_id: "c1".into() }, DirectiveStatus::Proposed, false, T0);
    assert!(is_pending(&legacy, true), "a waiting legacy rule is pending even with skip review on");
    let project = ProjectInfo { id: PROJECT.into(), title: "Alpha".into(), auto_accept: false };
    let (_, facts) = card_content(&project, &[&legacy, &fresh]);
    let value = |label: &str| facts.iter().find(|f| f.label == label).map(|f| f.value.clone());
    assert_eq!(value(CARD_FACT_MOVING_TO_NEW_KINDS).as_deref(), Some("1"));
    assert_eq!(value(CARD_FACT_NEW).as_deref(), Some("1"), "the legacy rule is not New");
    assert_eq!(value(CARD_FACT_CHANGED), None);
}

// ── T5: the migration pass is quiet when it has nothing to write ────────────

fn device_row(id: &str, v2: bool) -> mast_proto::entities::Device {
    mast_proto::entities::Device {
        id: id.into(),
        name: id.into(),
        platform: "linux".into(),
        last_seen_at: Some(chrono::Utc::now()),
        created_at: Some(chrono::Utc::now()),
        version: Some("0.3.0".into()),
        cursor_sdk_version: None,
        capabilities: if v2 { vec![mast_proto::capabilities::DIRECTIVE_LEDGER_V2.into()] } else { Vec::new() },
    }
}

/// The migration's change notification would wake the card loop again, so
/// a pass that writes nothing must not take the write path: neither while
/// the gate is closed nor once the one write (the done item's row lapsing,
/// D-99) has landed.
#[tokio::test(flavor = "multi_thread")]
async fn the_migration_pass_stays_quiet_when_it_has_nothing_to_write() {
    let rig = Rig::new();
    rig.host.upsert_device_row(&device_row("dev-a", true));
    rig.host.upsert_device_row(&device_row("dev-b", false));
    let finished = rig
        .mutate(
            &user(),
            WorkOutlineMutation::CreateWorkItem(CreateWorkItemParams {
                space_id: SPACE.into(),
                parent_work_item_id: None,
                placement: WorkOutlinePlacement::Last,
                title: "Done".into(),
                description: None,
                status: None,
                operation_id: "op-done".into(),
            }),
        )
        .work_item_id
        .unwrap();
    let done_item = rig
        .mutate(
            &user(),
            WorkOutlineMutation::ProposeDirective(Box::new(ProposeDirectiveParams {
                space_id: Some(SPACE.into()),
                scope: DirectiveScope::work_item(finished.clone()),
                kind: DirectiveKind::Decision,
                topic: String::new(),
                text: "Ship it on Friday".into(),
                source: None,
                supersedes: Vec::new(),
                expires_when: None,
                rationale: None,
                overrides: None,
                operation_id: "op-row".into(),
            })),
        )
        .directive_id
        .unwrap();
    rig.mutate(
        &user(),
        WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
            work_item_id: finished,
            changes: WorkItemChanges {
                status: Some(mast_proto::work_outline::WorkItemStatus::Completed),
                ..Default::default()
            },
            operation_id: "op-complete".into(),
        }),
    );
    let view = rig.host.directive_views(SPACE, now()).into_iter().find(|v| v.id == done_item).unwrap();
    assert!(view.ledger_version < mast_proto::directives::LEDGER_VERSION_2 && view.in_force(), "{view:?}");
    rig.pass();

    let mut changes = rig.host.watch_changes();
    // The host's publish task wakes on every write (multi-thread runtime):
    // let the last write's wake land before watching for the pass's own.
    let drain = || std::thread::sleep(std::time::Duration::from_millis(200));
    let quiet = |changes: &mut tokio::sync::watch::Receiver<u64>| {
        drain();
        changes.borrow_and_update();
        let generation = rig.host.registry_generation();
        let report = crate::directives::migrate::run_space(&rig.host, SPACE, "dev-a", now());
        assert_eq!(rig.host.registry_generation(), generation, "no commit");
        assert!(!changes.has_changed().unwrap(), "no change notification");
        report
    };

    // The gate is closed: nothing is written, nobody is woken.
    let report = quiet(&mut changes).expect("the pass ran");
    assert_eq!(report.blocked_by, vec!["dev-b".to_owned()]);
    // The gate opens: one pass migrates the row, which lapses with its
    // item (D-99); every pass after it stays quiet.
    rig.host.upsert_device_row(&device_row("dev-b", true));
    let report = crate::directives::migrate::run_space(&rig.host, SPACE, "dev-a", now()).expect("the pass ran");
    assert_eq!(report.migrated, vec![done_item.clone()]);
    assert!(report.kept_v1.is_empty());
    let view = rig.host.directive_views(SPACE, now()).into_iter().find(|v| v.id == done_item).unwrap();
    assert!(!view.in_force(), "{view:?}");
    // Nothing is left on the first model, so the passes after it stop at the
    // read (no pass) and write nothing.
    for _ in 0..2 {
        assert!(quiet(&mut changes).is_none_or(|report| !report.wrote() && report.kept_v1.is_empty()));
    }
    // A full card pass on top writes nothing either.
    drain();
    changes.borrow_and_update();
    rig.pass();
    assert!(!changes.has_changed().unwrap(), "the card loop goes quiet");
}
