//! Copy retirement registry tests (IS-T4): the state-based
//! `retireDirectiveCopy`, the user-only `dismissDirectiveCopy`, the explicit
//! actor checks, and a late replay after a reversal.

use mast_proto::directives::{
    CopyStateKind, DirectiveDecision, DirectiveDecisionAction, DirectiveExpiry, DirectiveStatus,
    DismissDirectiveCopyParams, RetireDirectiveCopyParams, RetirementOutcome, TerminalState,
    text_hash,
};

use super::*;
use crate::registry::tests::{chat, space};

const SPACE: &str = "sp-1";
const NOW: i64 = 1_700_000_000_000;

fn actor(kind: WorkOutlineActorKind, device: &str, chat_id: Option<&str>) -> WorkOutlineActor {
    WorkOutlineActor { kind, device_id: device.into(), chat_id: chat_id.map(str::to_owned), message_id: None }
}

fn user() -> WorkOutlineActor {
    actor(WorkOutlineActorKind::User, "dev-a", None)
}

fn system(device: &str) -> WorkOutlineActor {
    actor(WorkOutlineActorKind::System, device, None)
}

fn agent() -> WorkOutlineActor {
    actor(WorkOutlineActorKind::Agent, "dev-a", Some("c1"))
}

fn doc() -> RegistryDoc {
    let mut doc = RegistryDoc::new("dev-a");
    doc.upsert_space(&space(SPACE, "dev-a", "/tmp/one")).unwrap();
    let mut c = chat("c1", "dev-a");
    c.space_id = Some(SPACE.into());
    c.parent_chat_id = None;
    doc.upsert_chat(&c).unwrap();
    doc
}

fn apply(doc: &mut RegistryDoc, who: &WorkOutlineActor, mutation: WorkOutlineMutation) -> Outcome<WorkOutlineMutateReply> {
    doc.apply_work_outline_mutation(&mutation, who, NOW)
}

fn propose(op: &str, text: &str, supersedes: &[&str], source: Option<DirectiveSource>, expires: Option<DirectiveExpiry>) -> WorkOutlineMutation {
    WorkOutlineMutation::ProposeDirective(Box::new(ProposeDirectiveParams {
        space_id: Some(SPACE.into()),
        scope: mast_proto::directives::DirectiveScope::space_root(),
        kind: DirectiveKind::Decision,
        topic: String::new(),
        text: text.into(),
        source,
        supersedes: supersedes.iter().map(|s| (*s).to_owned()).collect(),
        expires_when: expires,
        rationale: None,
        overrides: None,
        routing_reason: None,
        operation_id: op.into(),
    }))
}

fn cited() -> DirectiveSource {
    DirectiveSource::UserMessage {
        chat_id: "c1".into(),
        message_id: "m1".into(),
        excerpt: "instead".into(),
        content_hash: text_hash("instead"),
    }
}

/// An approved directive and a user-cited one replacing it (in force at
/// `NOW`), with a memory copy of the old one recorded on `dev-a`.
struct Fixture {
    doc: RegistryDoc,
    old: String,
    new: String,
    copy: String,
}

fn fixture() -> Fixture {
    let mut doc = doc();
    // A user's directive is approved at creation.
    let old = apply(&mut doc, &user(), propose("op-old", "One job per slot a/b/c", &[], None, None)).unwrap().directive_id.unwrap();
    let new = apply(&mut doc, &agent(), propose("op-new", "Slots a-f", &[&old], Some(cited()), None)).unwrap().directive_id.unwrap();
    let copy = apply(
        &mut doc,
        &agent(),
        WorkOutlineMutation::RecordDirectiveCopy(Box::new(RecordDirectiveCopyParams {
            directive_id: old.clone(),
            kind: DirectiveCopyKind::ClaudeMemory,
            locator: "/m/desktop-build-capacity.md".into(),
            device_id: None,
            hash: None,
            operation_id: "copy-1".into(),
        })),
    )
    .unwrap()
    .directive_copy_id
    .unwrap();
    Fixture { doc, old, new, copy }
}

fn retire(copy: &str, op: &str, terminal: &str, clear: bool) -> WorkOutlineMutation {
    WorkOutlineMutation::RetireDirectiveCopy(Box::new(RetireDirectiveCopyParams {
        copy_id: copy.into(),
        outcome: RetirementOutcome::Retired,
        reason: None,
        terminal_id: (!clear).then(|| terminal.to_owned()),
        terminal_state: (!clear).then_some(TerminalState::InForce),
        clear,
        operation_id: op.into(),
    }))
}

fn copy_of(f: &Fixture) -> DirectiveCopy {
    f.doc.directive_views(SPACE, NOW).into_iter().find(|v| v.id == f.old).unwrap().copies.remove(0)
}

fn reject_new(f: &mut Fixture) {
    let reject = WorkOutlineMutation::ReviewDirectives(Box::new(ReviewDirectivesParams {
        space_id: SPACE.into(),
        project_item_id: None,
        review_id: None,
        decisions: vec![DirectiveDecision {
            directive_id: f.new.clone(),
            action: DirectiveDecisionAction::Reject,
            text: None,
            supersedes: None,
            reason: Some("wrong".into()),
            expires_at: None,
        }],
        accept_all: None,
        operation_id: "reject-new".into(),
    }));
    apply(&mut f.doc, &user(), reject).unwrap();
}

#[test]
fn the_owning_devices_system_actor_retires_and_a_reversal_restores() {
    let mut f = fixture();
    let (copy, new) = (f.copy.clone(), f.new.clone());
    apply(&mut f.doc, &system("dev-a"), retire(&copy, "r1", &new, false)).unwrap();
    let stored = copy_of(&f);
    let retirement = stored.retirement.clone().expect("retirement");
    assert_eq!(retirement.outcome, RetirementOutcome::Retired);
    assert_eq!(retirement.terminal_id.as_deref(), Some(new.as_str()));
    assert_eq!(retirement.by_device_id, "dev-a");
    assert_eq!(stored.retired_at, Some(NOW), "retiredAt is written with it");
    assert_eq!(stored.state.kind, CopyStateKind::Retired);

    // Still retired: there is nothing to restore.
    assert!(apply(&mut f.doc, &system("dev-a"), retire(&copy, "c1", &new, true)).is_err());

    // The provisional replacement is rejected: the old rule applies again.
    reject_new(&mut f);
    assert_eq!(copy_of(&f).state.kind, CopyStateKind::Pending, "waiting to be restored");
    apply(&mut f.doc, &system("dev-a"), retire(&copy, "c2", &new, true)).unwrap();
    let restored = copy_of(&f);
    assert!(cleared(&restored));
    assert_eq!(restored.state.kind, CopyStateKind::Active);
    // The tombstone carries the clear's operation id, so the engine's next
    // operation id differs from the first retire's.
    assert_eq!(restored.retirement.as_ref().unwrap().op_id, "c2");
}

/// A restored copy: no `retiredAt`, and no value but the tombstone.
fn cleared(copy: &DirectiveCopy) -> bool {
    copy.retired_at.is_none() && copy.retirement.as_ref().is_none_or(|r| r.outcome == RetirementOutcome::Unknown)
}

#[test]
fn a_late_replay_after_a_reversal_does_not_retire_again() {
    let mut f = fixture();
    let (copy, new) = (f.copy.clone(), f.new.clone());
    apply(&mut f.doc, &system("dev-a"), retire(&copy, "r1", &new, false)).unwrap();
    reject_new(&mut f);
    apply(&mut f.doc, &system("dev-a"), retire(&copy, "c1", &new, true)).unwrap();
    // The first retire arrives again, late.
    let late = apply(&mut f.doc, &system("dev-a"), retire(&copy, "r1", &new, false));
    assert!(late.is_err(), "the directive is no longer retired");
    assert!(cleared(&copy_of(&f)));
}

#[test]
fn a_retire_naming_a_replaced_terminal_is_refused() {
    let mut f = fixture();
    let copy = f.copy.clone();
    let err = apply(&mut f.doc, &system("dev-a"), retire(&copy, "r1", "not-the-terminal", false)).unwrap_err();
    assert!(err.to_wire_message().contains("replacement changed"), "{err:?}");
}

#[test]
fn only_the_system_actor_of_the_owning_device_may_retire() {
    let mut f = fixture();
    let (copy, new) = (f.copy.clone(), f.new.clone());
    for who in [user(), agent(), system("dev-b")] {
        let err = apply(&mut f.doc, &who, retire(&copy, "r", &new, false)).unwrap_err();
        assert_eq!(err.code, WorkOutlineErrorCode::Unauthorized, "{who:?}");
    }
    assert!(copy_of(&f).retirement.is_none());
}

#[test]
fn a_retire_that_changes_nothing_writes_nothing() {
    let mut f = fixture();
    let (copy, new) = (f.copy.clone(), f.new.clone());
    apply(&mut f.doc, &system("dev-a"), retire(&copy, "r1", &new, false)).unwrap();
    let before = copy_of(&f).retirement.unwrap();
    // A distinct operation id with the same state: the existing value stays.
    apply(&mut f.doc, &system("dev-a"), retire(&copy, "r2", &new, false)).unwrap();
    assert_eq!(copy_of(&f).retirement.unwrap(), before);
}

fn dismiss(copy: &str, op: &str) -> WorkOutlineMutation {
    WorkOutlineMutation::DismissDirectiveCopy(Box::new(DismissDirectiveCopyParams {
        copy_id: copy.into(),
        reason: Some("leave it".into()),
        operation_id: op.into(),
    }))
}

#[test]
fn only_the_user_dismisses_a_copy_and_a_dismissal_stays() {
    let mut f = fixture();
    let (copy, new) = (f.copy.clone(), f.new.clone());
    for who in [agent(), system("dev-a")] {
        let err = apply(&mut f.doc, &who, dismiss(&copy, "d")).unwrap_err();
        assert_eq!(err.code, WorkOutlineErrorCode::Unauthorized, "{who:?}");
    }
    apply(&mut f.doc, &user(), dismiss(&copy, "d1")).unwrap();
    let dismissed = copy_of(&f);
    assert_eq!(dismissed.retirement.as_ref().unwrap().outcome, RetirementOutcome::Dismissed);
    assert_eq!(dismissed.retired_at, None);
    assert_eq!(dismissed.state.kind, CopyStateKind::Dismissed);
    // A second dismissal is a no-op.
    apply(&mut f.doc, &user(), dismiss(&copy, "d2")).unwrap();
    assert_eq!(copy_of(&f).retirement.unwrap().op_id, "d1");
    // The directive applying again lets the owner clear it.
    reject_new(&mut f);
    apply(&mut f.doc, &system("dev-a"), retire(&copy, "c1", &new, true)).unwrap();
    assert!(cleared(&copy_of(&f)));
}

#[test]
fn a_never_in_force_directive_cannot_be_retired_only_diagnosed() {
    let mut doc = doc();
    let agent_only = apply(
        &mut doc,
        &agent(),
        propose("op-a", "Agent text", &[], None, Some(DirectiveExpiry::At { at: 1 })),
    )
    .unwrap()
    .directive_id
    .unwrap();
    let copy = apply(
        &mut doc,
        &agent(),
        WorkOutlineMutation::RecordDirectiveCopy(Box::new(RecordDirectiveCopyParams {
            directive_id: agent_only.clone(),
            kind: DirectiveCopyKind::ClaudeMemory,
            locator: "/m/x.md".into(),
            device_id: None,
            hash: None,
            operation_id: "copy-a".into(),
        })),
    )
    .unwrap()
    .directive_copy_id
    .unwrap();
    // It reads expired, but was never in force.
    let views = doc.directive_views(SPACE, NOW);
    assert!(matches!(views[0].status, DirectiveStatus::Expired { .. }));
    let err = apply(&mut doc, &system("dev-a"), retire(&copy, "r1", &agent_only, false)).unwrap_err();
    assert!(err.to_wire_message().contains("never in force"), "{err:?}");

    let diagnostic = WorkOutlineMutation::RetireDirectiveCopy(Box::new(RetireDirectiveCopyParams {
        copy_id: copy.clone(),
        outcome: RetirementOutcome::Refused,
        reason: Some("not ever in force".into()),
        terminal_id: None,
        terminal_state: None,
        clear: false,
        operation_id: "r2".into(),
    }));
    apply(&mut doc, &system("dev-a"), diagnostic).unwrap();
    let stored = doc.directive_views(SPACE, NOW).remove(0).copies.remove(0);
    assert_eq!(stored.retirement.as_ref().map(|r| r.outcome), Some(RetirementOutcome::Refused));
    // Only a retired directive shows a copy's recorded state; this one reads as if nothing applied.
    assert_eq!(stored.state.kind, CopyStateKind::Active);
    assert_eq!(stored.retired_at, None);
}

#[test]
fn the_new_ops_are_directive_ops_for_the_assistant_bridge_and_the_catalog_of_checks() {
    assert!(is_directive_op("retireDirectiveCopy"));
    assert!(is_directive_op("dismissDirectiveCopy"));
    let m = retire("c", "o", "t", false);
    assert!(is_directive_mutation(&m));
    assert!(is_directive_mutation(&dismiss("c", "o")));
    assert_eq!(m.op_name(), "retireDirectiveCopy");
}
