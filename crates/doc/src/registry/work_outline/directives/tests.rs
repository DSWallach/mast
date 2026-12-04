//! Directive ledger registry tests: creation, numbering and replay; the
//! user-only review rule (agents, admin agents and the system are refused);
//! source claims; provisional supersession; concurrent approve and reject
//! across two replicas; cycle refusal; accept-all scopes; expiry; copies;
//! set revisions; the agent scope rule; superseding instruction proposals.

use std::collections::HashMap;

use mast_proto::directives::{
    DirectiveAcceptScope, DirectiveDecision, DirectiveDecisionAction, DirectiveScope,
    DirectiveStatus, DirectiveWeight, KEPT_AS_OVERRIDE_REASON, MADE_INSTRUCTION_REASON, MIGRATION_REVISION_REASON,
    effective_overrides, text_hash,
};
use mast_proto::work_outline::{
    AssignChatToWorkItemParams, CreateWorkItemParams, SetDirectiveAutoAcceptParams, UpdateWorkItemParams,
    WorkItemChanges,
};
use mast_proto::work_outline_user_actions::{
    ApproveWorkItemInstructionProposalParams, InstructionProposalOrigin,
    InstructionProposalStatus, InstructionProposalTarget, ProposalAction,
    ProposeWorkItemInstructionParams,
};

use super::*;
use crate::registry::tests::{chat, device, server_round, space};

const SPACE: &str = "sp-1";
const OTHER_SPACE: &str = "sp-2";
const NOW: i64 = 1_700_000_000_000;

fn user(device: &str) -> WorkOutlineActor {
    WorkOutlineActor {
        kind: WorkOutlineActorKind::User,
        device_id: device.into(),
        chat_id: None,
        message_id: None,
    }
}

fn agent(chat_id: &str) -> WorkOutlineActor {
    WorkOutlineActor {
        kind: WorkOutlineActorKind::Agent,
        device_id: "dev-a".into(),
        chat_id: Some(chat_id.into()),
        message_id: None,
    }
}

fn system() -> WorkOutlineActor {
    WorkOutlineActor { kind: WorkOutlineActorKind::System, device_id: "dev-a".into(), chat_id: None, message_id: None }
}

fn doc_with_spaces(device: &str) -> RegistryDoc {
    let mut doc = RegistryDoc::new(device);
    doc.upsert_space(&space(SPACE, device, "/tmp/one")).unwrap();
    doc.upsert_space(&space(OTHER_SPACE, device, "/tmp/two")).unwrap();
    for (id, space_id) in [("c1", SPACE), ("c2", SPACE), ("other", OTHER_SPACE)] {
        let mut c = chat(id, device);
        c.space_id = Some(space_id.into());
        c.parent_chat_id = None;
        doc.upsert_chat(&c).unwrap();
    }
    doc
}

fn apply_as(doc: &mut RegistryDoc, actor: &WorkOutlineActor, mutation: WorkOutlineMutation) -> Outcome<WorkOutlineMutateReply> {
    doc.apply_work_outline_mutation(&mutation, actor, NOW)
}

fn apply(doc: &mut RegistryDoc, mutation: WorkOutlineMutation) -> Outcome<WorkOutlineMutateReply> {
    let device = doc.device_id().to_owned();
    apply_as(doc, &user(&device), mutation)
}

fn item(doc: &mut RegistryDoc, op: &str, parent: Option<&str>) -> String {
    apply(
        doc,
        WorkOutlineMutation::CreateWorkItem(CreateWorkItemParams {
            space_id: SPACE.into(),
            parent_work_item_id: parent.map(str::to_owned),
            placement: WorkOutlinePlacement::Last,
            title: format!("Item {op}"),
            description: None,
            status: None,
            operation_id: op.into(),
        }),
    )
    .unwrap()
    .work_item_id
    .unwrap()
}

fn assign(doc: &mut RegistryDoc, op: &str, chat_id: &str, work_item: &str) {
    apply(
        doc,
        WorkOutlineMutation::AssignChatToWorkItem(AssignChatToWorkItemParams {
            chat_id: chat_id.into(),
            work_item_id: work_item.into(),
            operation_id: op.into(),
        }),
    )
    .unwrap();
}

fn propose(op: &str, text: &str, supersedes: &[&str], source: Option<DirectiveSource>) -> WorkOutlineMutation {
    WorkOutlineMutation::ProposeDirective(Box::new(ProposeDirectiveParams {
        space_id: Some(SPACE.into()),
        scope: DirectiveScope::space_root(),
        kind: DirectiveKind::Decision,
        topic: "cargo.slots".into(),
        text: text.into(),
        source,
        supersedes: supersedes.iter().map(|s| (*s).to_owned()).collect(),
        expires_when: None,
        rationale: None,
        overrides: None,
        routing_reason: None,
        operation_id: op.into(),
    }))
}

fn cited(chat_id: &str) -> DirectiveSource {
    DirectiveSource::UserMessage {
        chat_id: chat_id.into(),
        message_id: "m-1".into(),
        excerpt: "slots a–f".into(),
        content_hash: text_hash("Instead of a/b/c use slots a–f"),
    }
}

fn directive_id(reply: Outcome<WorkOutlineMutateReply>) -> String {
    reply.unwrap().directive_id.unwrap()
}

fn review(op: &str, decisions: Vec<DirectiveDecision>, accept_all: Option<DirectiveAcceptScope>) -> WorkOutlineMutation {
    WorkOutlineMutation::ReviewDirectives(Box::new(ReviewDirectivesParams {
        space_id: SPACE.into(),
        project_item_id: None,
        review_id: None,
        decisions,
        accept_all,
        operation_id: op.into(),
    }))
}

fn decide(id: &str, action: DirectiveDecisionAction) -> DirectiveDecision {
    DirectiveDecision { directive_id: id.into(), action, text: None, supersedes: None, reason: None, expires_at: None }
}

fn status(doc: &RegistryDoc, id: &str) -> DirectiveStatus {
    doc.directive_views(SPACE, NOW).into_iter().find(|v| v.id == id).unwrap().status
}

fn view(doc: &RegistryDoc, id: &str) -> DirectiveView {
    doc.directive_views(SPACE, NOW).into_iter().find(|v| v.id == id).unwrap()
}

#[test]
fn a_user_directive_is_approved_numbered_and_replay_safe() {
    let mut doc = doc_with_spaces("dev-a");
    let first = directive_id(apply(&mut doc, propose("op-1", "One job per slot a/b/c, cap 3 total", &[], None)));
    assert_eq!(first, derive_id("op-1", droles::DIRECTIVE));
    let second = directive_id(apply(&mut doc, propose("op-2", "Item page uses option A", &[], None)));
    let (a, b) = (view(&doc, &first), view(&doc, &second));
    assert_eq!((a.label.as_str(), b.label.as_str()), ("D-1", "D-2"));
    assert_eq!(a.status, DirectiveStatus::Active);
    assert!(!a.provisional);
    assert_eq!(a.source, DirectiveSource::User {});
    assert!(a.review.is_some());
    // A retry returns the same id; the same key for other inputs conflicts.
    assert_eq!(directive_id(apply(&mut doc, propose("op-1", "One job per slot a/b/c, cap 3 total", &[], None))), first);
    let conflict = apply(&mut doc, propose("op-1", "different", &[], None)).unwrap_err();
    assert_eq!(conflict.code, WorkOutlineErrorCode::OperationConflict);
    assert_eq!(doc.directive_records(SPACE).len(), 2);
}

#[test]
fn only_a_user_reviews_directives() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    assign(&mut doc, "as-1", "c1", &w);
    let id = directive_id(apply_as(&mut doc, &agent("c1"), propose("op-1", "Use option A", &[], None)));
    assert!(view(&doc, &id).unapproved(), "in force unapproved");
    for action in [DirectiveDecisionAction::Approve, DirectiveDecisionAction::Reject, DirectiveDecisionAction::Edit] {
        let mutation = review("rv", vec![decide(&id, action)], None);
        let error = apply_as(&mut doc, &agent("c1"), mutation.clone()).unwrap_err();
        assert_eq!(error.code, WorkOutlineErrorCode::Unauthorized);
        // An admin grant does not widen it.
        let error = doc
            .with_admin_scope(Some(SPACE), |d| d.apply_work_outline_mutation(&mutation, &agent("c1"), NOW))
            .unwrap_err();
        assert_eq!(error.code, WorkOutlineErrorCode::Unauthorized);
        let error = apply_as(&mut doc, &system(), mutation).unwrap_err();
        assert_eq!(error.code, WorkOutlineErrorCode::Unauthorized);
    }
    let accept = review("rv-all", vec![], Some(DirectiveAcceptScope::All));
    assert_eq!(apply_as(&mut doc, &agent("c1"), accept).unwrap_err().code, WorkOutlineErrorCode::Unauthorized);
    let expire = WorkOutlineMutation::ExpireDirective(Box::new(ExpireDirectiveParams {
        directive_id: id.clone(),
        reason: "done".into(),
        operation_id: "ex".into(),
    }));
    assert_eq!(apply_as(&mut doc, &agent("c1"), expire).unwrap_err().code, WorkOutlineErrorCode::Unauthorized);
    let set = WorkOutlineMutation::RecordDirectiveSetRevision(Box::new(RecordDirectiveSetRevisionParams {
        space_id: SPACE.into(),
        project_item_id: None,
        holder_chat_id: None,
        approved: false,
        operation_id: "set".into(),
    }));
    assert_eq!(apply_as(&mut doc, &agent("c1"), set).unwrap_err().code, WorkOutlineErrorCode::Unauthorized);
    assert!(view(&doc, &id).unapproved(), "nothing changed");
    apply(&mut doc, review("rv-user", vec![decide(&id, DirectiveDecisionAction::Approve)], None)).unwrap();
    assert_eq!(status(&doc, &id), DirectiveStatus::Active);
    assert!(view(&doc, &id).approved);
}

#[test]
fn agents_cannot_claim_another_chats_message_or_the_users_voice() {
    let mut doc = doc_with_spaces("dev-a");
    let error = apply_as(&mut doc, &agent("c1"), propose("op-1", "x", &[], Some(cited("c2")))).unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Unauthorized);
    let error = apply_as(&mut doc, &agent("c1"), propose("op-2", "x", &[], Some(DirectiveSource::User {}))).unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Unauthorized);
    let error = apply_as(&mut doc, &agent("c1"), propose("op-3", "x", &[], Some(DirectiveSource::Agent { chat_id: "c2".into() }))).unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Unauthorized);
    let error = apply_as(&mut doc, &agent("c1"), propose("op-4", "x", &[], Some(DirectiveSource::Import { locator: "PM-007".into() }))).unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Unauthorized);
    let error = apply_as(&mut doc, &agent("other"), propose("op-5", "x", &[], None)).unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Unauthorized, "another Space");
    // The agent's own default source is fine.
    let id = directive_id(apply_as(&mut doc, &agent("c1"), propose("op-6", "x", &[], None)));
    assert_eq!(view(&doc, &id).source, DirectiveSource::Agent { chat_id: "c1".into() });
}

#[test]
fn a_cited_supersession_applies_at_once_and_a_rejection_reverts_it() {
    let mut doc = doc_with_spaces("dev-a");
    let d7 = directive_id(apply(&mut doc, propose("op-7", "One job per slot a/b/c, cap 3 total", &[], None)));
    let d3 = directive_id(apply_as(
        &mut doc,
        &agent("c1"),
        propose("op-3", "Desktop slots a–f; heavy cap 2 in a–d, 1 in e/f", &[&d7], Some(cited("c1"))),
    ));
    let new = view(&doc, &d3);
    assert_eq!(new.status, DirectiveStatus::Active);
    assert!(new.approved && new.undoable && !new.provisional);
    assert_eq!(status(&doc, &d7), DirectiveStatus::Superseded { by: vec![d3.clone()], at: NOW });
    apply(&mut doc, review("rj", vec![decide(&d3, DirectiveDecisionAction::Reject)], None)).unwrap();
    assert!(matches!(status(&doc, &d3), DirectiveStatus::Rejected { .. }));
    assert_eq!(status(&doc, &d7), DirectiveStatus::Active);
}

#[test]
fn an_agent_only_supersession_is_not_in_force_until_approved() {
    let mut doc = doc_with_spaces("dev-a");
    let d7 = directive_id(apply(&mut doc, propose("op-7", "cap 3", &[], None)));
    let d3 = directive_id(apply_as(&mut doc, &agent("c1"), propose("op-3", "cap 2", &[&d7], None)));
    assert!(view(&doc, &d3).unapproved());
    assert_eq!(status(&doc, &d7), DirectiveStatus::Active);
    apply(&mut doc, review("ap", vec![decide(&d3, DirectiveDecisionAction::Approve)], None)).unwrap();
    assert!(matches!(status(&doc, &d7), DirectiveStatus::Superseded { .. }));
}

fn synced_pair() -> (RegistryDoc, RegistryDoc, HashMap<(String, String), RegistryRow>, u64) {
    let mut a = doc_with_spaces("dev-a");
    let mut b = RegistryDoc::new("dev-b");
    let mut server = HashMap::new();
    let mut seq = 0;
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    (a, b, server, seq)
}

#[test]
fn concurrent_approve_and_reject_converge_to_approved_on_both_replicas() {
    let (mut a, mut b, mut server, mut seq) = synced_pair();
    let d7 = directive_id(apply(&mut a, propose("op-7", "cap 3", &[], None)));
    let pending = directive_id(apply_as(&mut a, &agent("c1"), propose("op-p", "option A", &[], None)));
    let provisional = directive_id(apply_as(&mut a, &agent("c1"), propose("op-3", "cap 2", &[&d7], Some(cited("c1")))));
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    let approve = review(
        "ap",
        vec![decide(&pending, DirectiveDecisionAction::Approve), decide(&provisional, DirectiveDecisionAction::Approve)],
        None,
    );
    apply(&mut a, approve).unwrap();
    // B rejects later in HLC order, so its rejection wins its register.
    b.clock.last_ms = chrono::Utc::now().timestamp_millis() + 60_000;
    let reject = review(
        "rj",
        vec![decide(&pending, DirectiveDecisionAction::Reject), decide(&provisional, DirectiveDecisionAction::Reject)],
        None,
    );
    apply(&mut b, reject).unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    for doc in [&a, &b] {
        assert_eq!(status(doc, &pending), DirectiveStatus::Active);
        let confirmed = view(doc, &provisional);
        assert_eq!(confirmed.status, DirectiveStatus::Active);
        assert!(!confirmed.provisional);
        assert!(confirmed.rejection.is_some(), "the rejection stays as history");
        assert!(matches!(status(doc, &d7), DirectiveStatus::Superseded { .. }));
    }
    assert_eq!(a.directive_views(SPACE, NOW), b.directive_views(SPACE, NOW));
}

#[test]
fn reject_after_approve_is_refused_and_approve_after_reject_wins() {
    let mut doc = doc_with_spaces("dev-a");
    let one = directive_id(apply_as(&mut doc, &agent("c1"), propose("op-1", "a", &[], None)));
    apply(&mut doc, review("ap-1", vec![decide(&one, DirectiveDecisionAction::Approve)], None)).unwrap();
    let error = apply(&mut doc, review("rj-1", vec![decide(&one, DirectiveDecisionAction::Reject)], None)).unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Invalid);
    let two = directive_id(apply_as(&mut doc, &agent("c1"), propose("op-2", "b", &[], None)));
    apply(&mut doc, review("rj-2", vec![decide(&two, DirectiveDecisionAction::Reject)], None)).unwrap();
    assert!(matches!(status(&doc, &two), DirectiveStatus::Rejected { .. }));
    apply(&mut doc, review("ap-2", vec![decide(&two, DirectiveDecisionAction::Approve)], None)).unwrap();
    assert_eq!(status(&doc, &two), DirectiveStatus::Active);
}

#[test]
fn a_supersedes_cycle_or_unknown_target_is_refused() {
    let mut doc = doc_with_spaces("dev-a");
    let a = directive_id(apply(&mut doc, propose("op-a", "a", &[], None)));
    // A pending proposal's links count toward cycles.
    let b = directive_id(apply_as(&mut doc, &agent("c1"), propose("op-b", "b", &[&a], None)));
    let mut back = decide(&a, DirectiveDecisionAction::Approve);
    back.supersedes = Some(vec![b.clone()]);
    let error = apply(&mut doc, review("cyc", vec![back], None)).unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Invalid);
    assert!(error.message.contains("cycle"), "{}", error.message);
    let mut own = decide(&a, DirectiveDecisionAction::Approve);
    own.supersedes = Some(vec![a.clone()]);
    assert_eq!(apply(&mut doc, review("self", vec![own], None)).unwrap_err().code, WorkOutlineErrorCode::Invalid);
    let missing = apply(&mut doc, propose("op-c", "c", &["nope"], None)).unwrap_err();
    assert_eq!(missing.code, WorkOutlineErrorCode::NotFound);
    assert_eq!(status(&doc, &a), DirectiveStatus::Active, "unchanged");
    assert!(view(&doc, &a).supersedes.is_empty());
}

#[test]
fn accept_users_only_leaves_agent_proposals_pending() {
    let mut doc = doc_with_spaces("dev-a");
    let agent_only = directive_id(apply_as(&mut doc, &agent("c1"), propose("op-1", "a", &[], None)));
    let cited_one = directive_id(apply_as(&mut doc, &agent("c1"), propose("op-2", "b", &[], Some(cited("c1")))));
    apply(&mut doc, review("acc-u", vec![], Some(DirectiveAcceptScope::UserCited))).unwrap();
    assert!(view(&doc, &agent_only).unapproved());
    assert!(view(&doc, &cited_one).approved);
    apply(&mut doc, review("acc-a", vec![], Some(DirectiveAcceptScope::All))).unwrap();
    assert_eq!(status(&doc, &agent_only), DirectiveStatus::Active);
    assert!(view(&doc, &agent_only).approved);
}

#[test]
fn completing_the_expiry_item_expires_the_directive() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    let mut params = match propose("op-1", "Until W lands, run tests serially", &[], None) {
        WorkOutlineMutation::ProposeDirective(p) => p,
        _ => unreachable!(),
    };
    params.expires_when = Some(DirectiveExpiry::ItemCompleted { work_item_id: w.clone() });
    let id = directive_id(apply(&mut doc, WorkOutlineMutation::ProposeDirective(params)));
    assert_eq!(status(&doc, &id), DirectiveStatus::Active);
    apply(
        &mut doc,
        WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
            work_item_id: w,
            changes: WorkItemChanges { status: Some(WorkItemStatus::Completed), ..Default::default() },
            operation_id: "done".into(),
        }),
    )
    .unwrap();
    assert!(matches!(status(&doc, &id), DirectiveStatus::Expired { .. }));
}

#[test]
fn copies_and_set_revisions_are_recorded() {
    let mut doc = doc_with_spaces("dev-a");
    let id = directive_id(apply(&mut doc, propose("op-1", "a", &[], None)));
    let copy = WorkOutlineMutation::RecordDirectiveCopy(Box::new(RecordDirectiveCopyParams {
        directive_id: id.clone(),
        kind: DirectiveCopyKind::ClaudeMemory,
        locator: "memory/desktop-build-capacity.md".into(),
        device_id: None,
        hash: None,
        operation_id: "copy-1".into(),
    }));
    let copy_id = apply_as(&mut doc, &agent("c1"), copy.clone()).unwrap().directive_copy_id.unwrap();
    assert_eq!(apply_as(&mut doc, &agent("c1"), copy).unwrap().directive_copy_id.unwrap(), copy_id);
    let copies = view(&doc, &id).copies;
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0].kind, DirectiveCopyKind::ClaudeMemory);
    assert_eq!(copies[0].device_id.as_deref(), Some("dev-a"));

    let set = |op: &str| {
        WorkOutlineMutation::RecordDirectiveSetRevision(Box::new(RecordDirectiveSetRevisionParams {
            space_id: SPACE.into(),
            project_item_id: None,
            holder_chat_id: Some("c1".into()),
            approved: false,
            operation_id: op.into(),
        }))
    };
    let first = apply_as(&mut doc, &system(), set("set-1")).unwrap().directive_set_revision_id.unwrap();
    assert_eq!(apply_as(&mut doc, &system(), set("set-1")).unwrap().directive_set_revision_id.unwrap(), first);
    apply_as(&mut doc, &system(), set("set-2")).unwrap();
    let revisions = doc.directive_set_revisions(SPACE);
    assert_eq!(revisions.iter().map(|r| r.generation).collect::<Vec<_>>(), vec![1, 2]);
    assert_eq!(revisions[0].entries.len(), 1);
    assert_eq!(revisions[0].hash, revisions[1].hash);
    assert_eq!(revisions[0].holder_chat_id.as_deref(), Some("c1"));
    let mut approved = set("set-3");
    if let WorkOutlineMutation::RecordDirectiveSetRevision(p) = &mut approved {
        p.approved = true;
    }
    assert_eq!(apply_as(&mut doc, &system(), approved).unwrap_err().code, WorkOutlineErrorCode::Unauthorized);
}

#[test]
fn agents_propose_for_their_item_or_an_item_above_it_only() {
    let mut doc = doc_with_spaces("dev-a");
    let project = item(&mut doc, "op-p", None);
    let mine = item(&mut doc, "op-m", Some(&project));
    let sibling = item(&mut doc, "op-s", Some(&project));
    assign(&mut doc, "as-1", "c1", &mine);
    let scoped = |op: &str, target: &str| {
        let mut p = match propose(op, "x", &[], None) {
            WorkOutlineMutation::ProposeDirective(p) => p,
            _ => unreachable!(),
        };
        p.scope = DirectiveScope::work_item(target);
        WorkOutlineMutation::ProposeDirective(p)
    };
    assert!(apply_as(&mut doc, &agent("c1"), scoped("s-1", &mine)).is_ok());
    assert!(apply_as(&mut doc, &agent("c1"), scoped("s-2", &project)).is_ok());
    let error = apply_as(&mut doc, &agent("c1"), scoped("s-3", &sibling)).unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Unauthorized);
}

fn propose_instruction(op: &str, text: &str, supersedes: Option<&str>) -> WorkOutlineMutation {
    WorkOutlineMutation::ProposeWorkItemInstruction(ProposeWorkItemInstructionParams {
        space_id: Some(SPACE.into()),
        target: InstructionProposalTarget::space_root(),
        origin: InstructionProposalOrigin::default(),
        text: text.into(),
        action: ProposalAction::Add,
        instruction_id: None,
        rationale: None,
        supersedes_proposal_id: supersedes.map(str::to_owned),
        operation_id: op.into(),
    })
}

#[test]
fn approving_a_superseding_proposal_rejects_the_one_it_replaces() {
    let mut doc = doc_with_spaces("dev-a");
    let old = apply(&mut doc, propose_instruction("p-old", "Slots a–d", None)).unwrap().proposal_id.unwrap();
    let new = apply(&mut doc, propose_instruction("p-new", "Slots a–f", Some(&old))).unwrap().proposal_id.unwrap();
    assert_eq!(doc.instruction_proposal(&new).unwrap().supersedes_proposal_id.as_deref(), Some(old.as_str()));
    assert_eq!(doc.instruction_proposal(&old).unwrap().status, InstructionProposalStatus::Pending);
    apply(
        &mut doc,
        WorkOutlineMutation::ApproveWorkItemInstructionProposal(ApproveWorkItemInstructionProposalParams {
            proposal_id: new.clone(),
            approved_text: "Slots a–f".into(),
            placement: None,
            allow_stale: false,
            project_only: false,
            operation_id: "ap-new".into(),
        }),
    )
    .unwrap();
    let replaced = doc.instruction_proposal(&old).unwrap();
    assert_eq!(replaced.status, InstructionProposalStatus::Rejected);
    assert!(replaced.review.unwrap().reason.unwrap().contains(&new));
    // A reviewed proposal can no longer be superseded.
    let error = apply(&mut doc, propose_instruction("p-late", "Slots a–g", Some(&old))).unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Invalid);
}

#[test]
fn approving_without_approved_text_names_the_missing_field() {
    let mut doc = doc_with_spaces("dev-a");
    let id = apply(&mut doc, propose_instruction("p-1", "Slots a–d", None)).unwrap().proposal_id.unwrap();
    let error = apply(
        &mut doc,
        WorkOutlineMutation::ApproveWorkItemInstructionProposal(ApproveWorkItemInstructionProposalParams {
            proposal_id: id.clone(),
            approved_text: "  ".into(),
            placement: None,
            allow_stale: false,
            project_only: false,
            operation_id: "ap-1".into(),
        }),
    )
    .unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Invalid);
    assert!(error.message.starts_with("approvedText is required"), "{}", error.message);
    assert!(!error.message.contains("needs text"), "{}", error.message);
    assert_eq!(doc.instruction_proposal(&id).unwrap().status, InstructionProposalStatus::Pending);
}

// ── standing checks: lost reply, restart, delayed sync, new operation ids ──

#[test]
fn a_lost_reply_retried_after_a_restart_returns_the_same_directive() {
    let mut doc = doc_with_spaces("dev-a");
    let first = directive_id(apply_as(&mut doc, &agent("c1"), propose("op-1", "Use option A", &[], None)));
    // The reply was lost and the client restarted from its persisted state.
    let mut restarted = RegistryDoc::from_bytes(&doc.to_bytes().unwrap(), "dev-a").unwrap();
    let retried = directive_id(apply_as(&mut restarted, &agent("c1"), propose("op-1", "Use option A", &[], None)));
    assert_eq!(retried, first);
    assert_eq!(restarted.directive_records(SPACE).len(), 1);
    // A review retried after the restart writes nothing new.
    let approve = review("ap", vec![decide(&first, DirectiveDecisionAction::Approve)], None);
    apply(&mut restarted, approve.clone()).unwrap();
    let at = view(&restarted, &first).review.unwrap().at;
    restarted.apply_work_outline_mutation(&approve, &user("dev-a"), NOW + 5_000).unwrap();
    assert_eq!(view(&restarted, &first).review.unwrap().at, at);
}

#[test]
fn a_delayed_peer_rejection_still_converges_to_approved() {
    let (mut a, mut b, mut server, mut seq) = synced_pair();
    let id = directive_id(apply_as(&mut a, &agent("c1"), propose("op-1", "Use option A", &[], None)));
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    // B goes offline and rejects; A approves and syncs; B syncs much later.
    apply(&mut b, review("rj", vec![decide(&id, DirectiveDecisionAction::Reject)], None)).unwrap();
    apply(&mut a, review("ap", vec![decide(&id, DirectiveDecisionAction::Approve)], None)).unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a]);
    assert_eq!(status(&a, &id), DirectiveStatus::Active);
    assert!(matches!(status(&b, &id), DirectiveStatus::Rejected { .. }), "B has not synced yet");
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    for doc in [&a, &b] {
        assert_eq!(status(doc, &id), DirectiveStatus::Active);
    }
    assert_eq!(a.directive_views(SPACE, NOW), b.directive_views(SPACE, NOW));
}

#[test]
fn a_new_operation_id_is_a_new_change() {
    let mut doc = doc_with_spaces("dev-a");
    // The same words under two keys are two directives (the agent tool's
    // conflict check catches the duplicate before it is written).
    let one = directive_id(apply(&mut doc, propose("op-1", "Use option A", &[], None)));
    let two = directive_id(apply(&mut doc, propose("op-2", "Use option A", &[], None)));
    assert_ne!(one, two);
    assert_eq!((view(&doc, &one).label, view(&doc, &two).label), ("D-1".to_owned(), "D-2".to_owned()));
    // Approving an approved directive again under a new key changes nothing.
    let at = view(&doc, &one).review.unwrap().at;
    doc.apply_work_outline_mutation(
        &review("again", vec![decide(&one, DirectiveDecisionAction::Approve)], None),
        &user("dev-a"),
        NOW + 5_000,
    )
    .unwrap();
    assert_eq!(view(&doc, &one).review.unwrap().at, at);
}

#[test]
fn a_proposal_supersedes_only_the_same_target_or_its_own_chats_proposal() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    let mut on_item = match propose_instruction("p-item", "Lint first", None) {
        WorkOutlineMutation::ProposeWorkItemInstruction(p) => p,
        _ => unreachable!(),
    };
    on_item.target = InstructionProposalTarget::work_item(&w);
    let item_proposal = apply(&mut doc, WorkOutlineMutation::ProposeWorkItemInstruction(on_item)).unwrap().proposal_id.unwrap();
    // A Space-root proposal from the user may not replace an item proposal.
    let error = apply(&mut doc, propose_instruction("p-root", "Lint later", Some(&item_proposal))).unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Invalid);
}

#[test]
fn directive_op_tags_match_the_mutation_variants() {
    for mutation in [propose("o", "t", &[], None), review("r", vec![], None)] {
        assert!(is_directive_mutation(&mutation));
        assert!(is_directive_op(mutation.op_name()));
    }
    for op in ["recordDirectiveCopy", "recordDirectiveSetRevision", "expireDirective"] {
        assert!(is_directive_op(op), "{op}");
    }
    assert!(!is_directive_op("updateWorkItem"));
}

// ── the per-project skip-review rule (IS-T3) ────────────────────────────────

fn project(doc: &mut RegistryDoc, op: &str) -> String {
    let id = item(doc, op, None);
    apply(
        doc,
        WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
            work_item_id: id.clone(),
            changes: WorkItemChanges { is_project: Some(true), ..Default::default() },
            operation_id: format!("{op}-mark"),
        }),
    )
    .unwrap();
    id
}

fn toggle(project: &str, enabled: bool, op: &str) -> WorkOutlineMutation {
    WorkOutlineMutation::SetDirectiveAutoAccept(Box::new(SetDirectiveAutoAcceptParams {
        work_item_id: project.into(),
        enabled,
        operation_id: op.into(),
    }))
}

fn auto_accept(doc: &RegistryDoc, project: &str) -> bool {
    doc.live_item(project).unwrap().directive_auto_accept
}

#[test]
fn set_directive_auto_accept_authorization() {
    let mut doc = doc_with_spaces("dev-a");
    let p = project(&mut doc, "op-p");
    let plain = item(&mut doc, "op-plain", None);
    for who in [agent("c1"), system()] {
        let error = apply_as(&mut doc, &who, toggle(&p, true, "t-1")).unwrap_err();
        assert_eq!(error.code, WorkOutlineErrorCode::Unauthorized);
    }
    // An admin grant does not widen it.
    let error = doc
        .with_admin_scope(Some(SPACE), |d| d.apply_work_outline_mutation(&toggle(&p, true, "t-2"), &agent("c1"), NOW))
        .unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Unauthorized);
    assert!(!auto_accept(&doc, &p), "nothing changed");
    // The user may, on a project that has no Manager.
    apply(&mut doc, toggle(&p, true, "t-3")).unwrap();
    assert!(auto_accept(&doc, &p));
    // Only a project has the rule.
    assert_eq!(apply(&mut doc, toggle(&plain, true, "t-4")).unwrap_err().code, WorkOutlineErrorCode::Invalid);
    // The assistant bridge refuses it by its tag.
    let mutation = toggle(&p, true, "t-5");
    assert!(is_directive_mutation(&mutation));
    assert!(is_directive_op(mutation.op_name()));
}

#[test]
fn set_directive_auto_accept_applies_once_per_operation_id() {
    let mut doc = doc_with_spaces("dev-a");
    let p = project(&mut doc, "op-p");
    assert!(!auto_accept(&doc, &p), "a row that never stored the field reads off");
    apply(&mut doc, toggle(&p, true, "t-1")).unwrap();
    assert!(auto_accept(&doc, &p));
    apply(&mut doc, toggle(&p, false, "t-2")).unwrap();
    assert!(!auto_accept(&doc, &p));
    // A replay of either id, in either order, writes nothing.
    apply(&mut doc, toggle(&p, true, "t-1")).unwrap();
    apply(&mut doc, toggle(&p, false, "t-2")).unwrap();
    assert!(!auto_accept(&doc, &p));
    // A new id is a new toggle and always applies.
    apply(&mut doc, toggle(&p, true, "t-3")).unwrap();
    assert!(auto_accept(&doc, &p));
    // The rule approves nothing.
    assert!(doc.directive_records(SPACE).is_empty());
}

#[test]
fn set_directive_auto_accept_refuses_an_invalid_operation_id() {
    let mut doc = doc_with_spaces("dev-a");
    let p = project(&mut doc, "op-p");
    for op in [String::new(), "   ".to_owned(), "x".repeat(65)] {
        let error = apply(&mut doc, toggle(&p, true, &op)).unwrap_err();
        assert_eq!(error.code, WorkOutlineErrorCode::Invalid, "{op:?}");
    }
    assert!(!auto_accept(&doc, &p), "nothing changed");
    apply(&mut doc, toggle(&p, true, &"x".repeat(64))).unwrap();
    assert!(auto_accept(&doc, &p));
}

#[test]
fn delayed_retry_of_an_earlier_toggle_does_not_override_a_later_one() {
    let mut doc = doc_with_spaces("dev-a");
    let p = project(&mut doc, "op-p");
    apply(&mut doc, toggle(&p, true, "t-1")).unwrap();
    apply(&mut doc, toggle(&p, false, "t-2")).unwrap();
    // The first click's retry arrives late.
    apply(&mut doc, toggle(&p, true, "t-1")).unwrap();
    assert!(!auto_accept(&doc, &p));
    // The ring keeps the last 16 ids: after 16 more toggles the first two are gone.
    for i in 0..16 {
        apply(&mut doc, toggle(&p, i % 2 == 0, &format!("n-{i}"))).unwrap();
    }
    assert!(!auto_accept(&doc, &p), "the last toggle (n-15) turned it off");
    // An id still in the ring is a replay.
    apply(&mut doc, toggle(&p, true, "n-14")).unwrap();
    assert!(!auto_accept(&doc, &p));
    // One that left the ring applies as a new toggle (the documented bound).
    apply(&mut doc, toggle(&p, true, "t-1")).unwrap();
    assert!(auto_accept(&doc, &p));
}

// ── envelope version 2 and live refresh (IS-T2) ──────────────────────────────

mod enforcement {
    use super::*;
    use crate::work_outline::instructions::DirectiveRefresh;
    use mast_proto::work_outline::{ApplyInstructionRevisionParams, CreateInstructionRevisionParams};
    use mast_proto::work_outline_instructions::{
        InstructionApplicationReason, verify_revision_body,
    };


    fn revision(doc: &mut RegistryDoc, op: &str, work_item: &str, base: Option<&str>, directives: bool) -> String {
        apply(
            doc,
            WorkOutlineMutation::CreateInstructionRevision(CreateInstructionRevisionParams {
                work_item_id: work_item.into(),
                operation_id: op.into(),
                role: None,
                base_revision_id: base.map(str::to_owned),
                directives,
                mast_global: false,
            }),
        )
        .unwrap()
        .revision_id
        .unwrap()
    }

    fn select(doc: &mut RegistryDoc, op: &str, chat_id: &str, revision: &str) {
        apply(
            doc,
            WorkOutlineMutation::ApplyInstructionRevision(ApplyInstructionRevisionParams {
                chat_id: chat_id.into(),
                revision_id: revision.into(),
                reason: InstructionApplicationReason::Explicit,
                turn_boundary: None,
                operation_id: op.into(),
            }),
        )
        .unwrap();
    }

    fn body_of(doc: &RegistryDoc, revision: &str) -> mast_proto::work_outline_instructions::InstructionRevisionBody {
        doc.instruction_revision(revision).unwrap().body
    }

    /// One item with `c1` assigned.
    fn started(doc: &mut RegistryDoc) -> String {
        let work = item(doc, "w1", None);
        assign(doc, "a1", "c1", &work);
        work
    }

    #[test]
    fn a_set_with_nothing_to_show_stays_version_1() {
        let mut doc = doc_with_spaces("dev-a");
        let work = started(&mut doc);
        let rev = revision(&mut doc, "r1", &work, None, true);
        let body = body_of(&doc, &rev);
        assert_eq!(body.envelope_version, 1);
        assert!(body.directives.is_none());
        select(&mut doc, "s1", "c1", &rev);
        assert_eq!(doc.directive_refresh("c1", NOW, false), DirectiveRefresh::NotNeeded);
    }

    #[test]
    fn a_revision_with_directives_is_version_2_and_verifies() {
        let mut doc = doc_with_spaces("dev-a");
        let work = started(&mut doc);
        let old = directive_id(apply(&mut doc, propose("d-old", "One job per slot a/b/c, cap 3 total.", &[], None)));
        let new = directive_id(apply(&mut doc, propose("d-new", "Desktop slots a\u{2013}f.", &[old.as_str()], None)));
        let rev = revision(&mut doc, "r1", &work, None, true);
        let body = body_of(&doc, &rev);
        assert_eq!(body.envelope_version, 2);
        assert_eq!(verify_revision_body(&body), Ok(()));
        let section = body.directives.as_ref().unwrap();
        assert!(section.block.contains(&format!("{} [decision \u{b7} cargo.slots] Desktop slots", view(&doc, &new).label)));
        assert!(section.block.contains("Retired"), "{}", section.block);
        assert_eq!(section.retired_count, 1);
        assert_eq!(section.block.matches("cap 3").count(), 1);
        // Asking for directives is a different request from not asking.
        let plain = revision(&mut doc, "r2", &work, None, false);
        assert_eq!(body_of(&doc, &plain).envelope_version, 1);
        // The same operation id and inputs replay to the same row.
        assert_eq!(revision(&mut doc, "r1", &work, None, true), rev);
    }

    #[test]
    fn a_chat_on_the_current_revision_needs_no_refresh() {
        let mut doc = doc_with_spaces("dev-a");
        let work = started(&mut doc);
        directive_id(apply(&mut doc, propose("d1", "Item page uses option A", &[], None)));
        let rev = revision(&mut doc, "r1", &work, None, true);
        select(&mut doc, "s1", "c1", &rev);
        assert_eq!(doc.directive_refresh("c1", NOW, false), DirectiveRefresh::NotNeeded);
    }

    #[test]
    fn a_new_directive_makes_the_selected_revision_stale_and_the_refresh_builds_from_it() {
        let mut doc = doc_with_spaces("dev-a");
        let work = started(&mut doc);
        directive_id(apply(&mut doc, propose("d1", "Item page uses option A", &[], None)));
        let first = revision(&mut doc, "r1", &work, None, true);
        select(&mut doc, "s1", "c1", &first);
        directive_id(apply(&mut doc, propose("d2", "Desktop slots a\u{2013}f.", &[], None)));
        let DirectiveRefresh::Needed { work_item_id, base_revision_id, from_delivery_key, to_delivery_key, .. } =
            doc.directive_refresh("c1", NOW, false)
        else {
            panic!("the chat is behind the ledger");
        };
        assert_eq!((work_item_id.as_str(), base_revision_id.as_str()), (work.as_str(), first.as_str()));
        assert_ne!(from_delivery_key, to_delivery_key);
        // The new revision keeps the selected revision's instructions and
        // adds the current block; applying it ends the refresh.
        let second = revision(&mut doc, "r2", &work, Some(&base_revision_id), true);
        assert_eq!(body_of(&doc, &second).entries, body_of(&doc, &first).entries);
        assert_eq!(
            body_of(&doc, &second).directives.as_ref().map(|d| d.delivery_key.clone()),
            to_delivery_key
        );
        select(&mut doc, "s2", "c1", &second);
        assert_eq!(doc.directive_refresh("c1", NOW, false), DirectiveRefresh::NotNeeded);
    }

    #[test]
    fn renewing_an_approved_override_refreshes_running_chats() {
        let mut doc = doc_with_spaces("dev-a");
        let work = started(&mut doc);
        let target = DirectiveOverrides::Text { scope: DirectiveScope::space_root(), quote: "No builds on the laptop".into() };
        let id = directive_id(apply(
            &mut doc,
            propose_kind("o1", DirectiveKind::Override, DirectiveScope::space_root(), Some(target)),
        ));
        let before = view(&doc, &id);
        assert_eq!(before.weight, DirectiveWeight::Override);
        assert!(matches!(before.expires_when, Some(DirectiveExpiry::At { .. })));
        let rev = revision(&mut doc, "r1", &work, None, true);
        select(&mut doc, "s1", "c1", &rev);
        assert_eq!(doc.directive_refresh("c1", NOW, false), DirectiveRefresh::NotNeeded);

        user_at(&mut doc, review("renew", vec![decide(&id, DirectiveDecisionAction::Renew)], None), NOW + HOUR).unwrap();
        assert_ne!(view_at(&doc, &id, NOW + HOUR).expires_when, before.expires_when);
        let DirectiveRefresh::Needed { from_delivery_key, to_delivery_key, .. } =
            doc.directive_refresh("c1", NOW + HOUR, false)
        else {
            panic!("the override's new lapse must reach running chats");
        };
        assert_ne!(from_delivery_key, to_delivery_key);
    }

    #[test]
    fn a_chat_on_a_version_1_revision_is_refreshed_once_the_project_has_directives() {
        let mut doc = doc_with_spaces("dev-a");
        let work = started(&mut doc);
        let plain = revision(&mut doc, "r1", &work, None, false);
        select(&mut doc, "s1", "c1", &plain);
        assert_eq!(doc.directive_refresh("c1", NOW, false), DirectiveRefresh::NotNeeded);
        directive_id(apply(&mut doc, propose("d1", "Item page uses option A", &[], None)));
        let DirectiveRefresh::Needed { from_delivery_key, to_delivery_key, .. } = doc.directive_refresh("c1", NOW, false) else {
            panic!("a directive now applies");
        };
        assert_eq!((from_delivery_key, to_delivery_key.is_some()), (None, true));
    }

    #[test]
    fn a_chat_with_no_selected_revision_is_never_refreshed() {
        let mut doc = doc_with_spaces("dev-a");
        started(&mut doc);
        directive_id(apply(&mut doc, propose("d1", "Item page uses option A", &[], None)));
        assert_eq!(doc.directive_refresh("c1", NOW, false), DirectiveRefresh::NotNeeded);
    }

    #[test]
    fn an_agent_directive_appearing_never_refreshes_a_chat_but_its_lapse_does() {
        let mut doc = doc_with_spaces("dev-a");
        let work = started(&mut doc);
        // The user's row outlives the agent's (ledger v2 lapses it too).
        let mut long_lived = propose("d1", "Item page uses option A", &[], None);
        if let WorkOutlineMutation::ProposeDirective(p) = &mut long_lived {
            p.expires_when = Some(DirectiveExpiry::At { at: NOW + 30 * DAY });
        }
        directive_id(apply(&mut doc, long_lived));
        let rev = revision(&mut doc, "r1", &work, None, true);
        select(&mut doc, "s1", "c1", &rev);
        // An agent's own proposal: unapproved, so not part of the key.
        let agent_source = Some(DirectiveSource::Agent { chat_id: "c1".into() });
        let proposal = apply_as(&mut doc, &agent("c1"), propose("p1", "Heavy builds on the laptop only", &[], agent_source));
        assert!(proposal.is_ok(), "{proposal:?}");
        assert_eq!(doc.directive_refresh("c1", NOW, false), DirectiveRefresh::NotNeeded);
        // N1: seven days later it lapses unreviewed. A chat may have acted on
        // it as Unapproved, so it joins the retired set and the chat is told.
        assert!(matches!(doc.directive_refresh("c1", NOW + 8 * DAY, false), DirectiveRefresh::Needed { .. }));
    }

    #[test]
    fn rejecting_an_unapproved_directive_a_chat_saw_refreshes_it() {
        let mut doc = doc_with_spaces("dev-a");
        let work = started(&mut doc);
        let agent_source = Some(DirectiveSource::Agent { chat_id: "c1".into() });
        let id = directive_id(apply_as(&mut doc, &agent("c1"), propose("p1", "Heavy builds on the laptop only", &[], agent_source)));
        // The chat's revision shows it as Unapproved.
        let rev = revision(&mut doc, "r1", &work, None, true);
        select(&mut doc, "s1", "c1", &rev);
        assert!(body_of(&doc, &rev).directives.unwrap().block.contains("Heavy builds on the laptop only"));
        assert_eq!(doc.directive_refresh("c1", NOW, false), DirectiveRefresh::NotNeeded);

        apply(&mut doc, review("no", vec![decide(&id, DirectiveDecisionAction::Reject)], None)).unwrap();
        let DirectiveRefresh::Needed { .. } = doc.directive_refresh("c1", NOW, false) else {
            panic!("a rejected Unapproved directive must reach the chat");
        };
        let next = revision(&mut doc, "r2", &work, Some(&rev), true);
        let block = body_of(&doc, &next).directives.unwrap().block;
        let retired = block.find("Retired").expect("a Retired section");
        assert!(block[retired..].contains("Heavy builds on the laptop only\" → rejected"), "{block}");
    }

    #[test]
    fn an_unapproved_override_never_shown_changes_nothing_when_rejected() {
        let mut doc = doc_with_spaces("dev-a");
        let work = started(&mut doc);
        let w = item(&mut doc, "op-w2", None);
        assign(&mut doc, "as-2", "c2", &w);
        directive_id(apply(&mut doc, propose("d1", "Item page uses option A", &[], None)));
        let target = DirectiveOverrides::Text { scope: DirectiveScope::space_root(), quote: "No builds on the laptop".into() };
        let id = directive_id(apply_as(&mut doc, &agent("c2"), propose_kind("o1", DirectiveKind::Override, DirectiveScope::space_root(), Some(target))));
        let rev = revision(&mut doc, "r1", &work, None, true);
        select(&mut doc, "s1", "c1", &rev);
        apply(&mut doc, review("no", vec![decide(&id, DirectiveDecisionAction::Reject)], None)).unwrap();
        assert_eq!(doc.directive_refresh("c1", NOW, false), DirectiveRefresh::NotNeeded);
    }

    #[test]
    fn a_retirement_refreshes_the_chat() {
        let mut doc = doc_with_spaces("dev-a");
        let work = started(&mut doc);
        let old = directive_id(apply(&mut doc, propose("d-old", "One job per slot a/b/c, cap 3 total.", &[], None)));
        let rev = revision(&mut doc, "r1", &work, None, true);
        select(&mut doc, "s1", "c1", &rev);
        directive_id(apply(&mut doc, propose("d-new", "Desktop slots a\u{2013}f.", &[old.as_str()], None)));
        assert!(matches!(doc.directive_refresh("c1", NOW, false), DirectiveRefresh::Needed { .. }));
    }
}

// ── ledger v2 (T3): kinds, approval, lapse, Renew, Seen ─────────────────────

const HOUR: i64 = 60 * 60 * 1000;
const DAY: i64 = 24 * HOUR;

fn propose_kind(op: &str, kind: DirectiveKind, scope: DirectiveScope, overrides: Option<DirectiveOverrides>) -> WorkOutlineMutation {
    WorkOutlineMutation::ProposeDirective(Box::new(ProposeDirectiveParams {
        space_id: Some(SPACE.into()),
        scope,
        kind,
        topic: String::new(),
        text: format!("text of {op}"),
        source: None,
        supersedes: Vec::new(),
        expires_when: None,
        rationale: None,
        overrides,
        routing_reason: None,
        operation_id: op.into(),
    }))
}

fn user_at(doc: &mut RegistryDoc, mutation: WorkOutlineMutation, at: i64) -> Outcome<WorkOutlineMutateReply> {
    let device = doc.device_id().to_owned();
    doc.apply_work_outline_mutation(&mutation, &user(&device), at)
}

fn view_at(doc: &RegistryDoc, id: &str, at: i64) -> DirectiveView {
    doc.directive_views(SPACE, at).into_iter().find(|v| v.id == id).unwrap()
}

#[test]
fn directive_legacy_kinds_can_no_longer_be_proposed() {
    let mut doc = doc_with_spaces("dev-a");
    for kind in [DirectiveKind::Rule, DirectiveKind::Preference, DirectiveKind::Unknown] {
        let error = apply(&mut doc, propose_kind("op-x", kind, DirectiveScope::space_root(), None)).unwrap_err();
        assert_eq!(error.code, WorkOutlineErrorCode::Invalid, "{kind:?}");
    }
    for (op, kind) in [("f", DirectiveKind::Focus), ("t", DirectiveKind::Task), ("d", DirectiveKind::Decision)] {
        let id = directive_id(apply(&mut doc, propose_kind(op, kind, DirectiveScope::space_root(), None)));
        let record = doc.directive_records(SPACE).into_iter().find(|r| r.id == id).unwrap();
        assert_eq!(record.ledger_version, LEDGER_VERSION_2);
        assert_eq!(record.kind, kind);
    }
    assert!(doc.directive_records(SPACE).len() == 3, "refusals write nothing");
}

#[test]
fn directive_override_requires_a_target() {
    let mut doc = doc_with_spaces("dev-a");
    let error = apply(&mut doc, propose_kind("o1", DirectiveKind::Override, DirectiveScope::space_root(), None)).unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Invalid);
    // Only an override takes a target.
    let target = DirectiveOverrides::Text { scope: DirectiveScope::space_root(), quote: "No builds on the laptop".into() };
    let error = apply(&mut doc, propose_kind("d1", DirectiveKind::Decision, DirectiveScope::space_root(), Some(target.clone())))
        .unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Invalid);
    // An empty quote or an unknown instruction is refused.
    let empty = DirectiveOverrides::Text { scope: DirectiveScope::space_root(), quote: "  ".into() };
    assert!(apply(&mut doc, propose_kind("o2", DirectiveKind::Override, DirectiveScope::space_root(), Some(empty))).is_err());
    let missing = DirectiveOverrides::Instruction { instruction_id: "no-such-instruction".into() };
    assert!(apply(&mut doc, propose_kind("o3", DirectiveKind::Override, DirectiveScope::space_root(), Some(missing))).is_err());
    let id = directive_id(apply(&mut doc, propose_kind("o4", DirectiveKind::Override, DirectiveScope::space_root(), Some(target.clone()))));
    assert_eq!(view(&doc, &id).overrides, Some(target));
}

#[test]
fn directive_agent_override_is_inert_until_approved_then_lapses_24_hours_after_approval() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    assign(&mut doc, "as-1", "c1", &w);
    let target = DirectiveOverrides::Text { scope: DirectiveScope::space_root(), quote: "No builds on the laptop".into() };
    let id = directive_id(apply_as(
        &mut doc,
        &agent("c1"),
        propose_kind("o1", DirectiveKind::Override, DirectiveScope::space_root(), Some(target)),
    ));
    let proposed = view_at(&doc, &id, NOW + HOUR);
    assert_eq!(proposed.status, DirectiveStatus::Active);
    assert_eq!(proposed.weight, DirectiveWeight::Inert);
    assert!(!proposed.has_effect() && !proposed.approved);
    assert!(effective_overrides(&doc.directive_views(SPACE, NOW + HOUR)).is_empty());

    let approved_at = NOW + 2 * DAY;
    user_at(&mut doc, review("rv-1", vec![decide(&id, DirectiveDecisionAction::Approve)], None), approved_at).unwrap();
    let live = view_at(&doc, &id, approved_at + DAY - 1);
    assert_eq!(live.weight, DirectiveWeight::Override);
    assert_eq!(live.expires_when, Some(DirectiveExpiry::At { at: approved_at + DAY }));
    assert!(matches!(view_at(&doc, &id, approved_at + DAY).status, DirectiveStatus::Expired { .. }));
}

#[test]
fn directive_agent_cannot_set_an_override_lapse() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    assign(&mut doc, "as-1", "c1", &w);
    let target = DirectiveOverrides::Text { scope: DirectiveScope::space_root(), quote: "No builds".into() };
    let mut mutation = propose_kind("o1", DirectiveKind::Override, DirectiveScope::space_root(), Some(target));
    if let WorkOutlineMutation::ProposeDirective(params) = &mut mutation {
        params.expires_when = Some(DirectiveExpiry::At { at: NOW + 30 * DAY });
    }
    assert_eq!(apply_as(&mut doc, &agent("c1"), mutation).unwrap_err().code, WorkOutlineErrorCode::Unauthorized);
}

#[test]
fn directive_user_sets_the_override_lapse_when_approving() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    assign(&mut doc, "as-1", "c1", &w);
    let target = DirectiveOverrides::Text { scope: DirectiveScope::space_root(), quote: "No builds".into() };
    let id = directive_id(apply_as(
        &mut doc,
        &agent("c1"),
        propose_kind("o1", DirectiveKind::Override, DirectiveScope::space_root(), Some(target)),
    ));
    let mut decision = decide(&id, DirectiveDecisionAction::Approve);
    decision.expires_at = Some(NOW + 3 * DAY);
    user_at(&mut doc, review("rv", vec![decision], None), NOW + HOUR).unwrap();
    assert_eq!(view_at(&doc, &id, NOW + 2 * HOUR).expires_when, Some(DirectiveExpiry::At { at: NOW + 3 * DAY }));
    // A lapse in the past is refused.
    let mut stale = decide(&id, DirectiveDecisionAction::Approve);
    stale.expires_at = Some(NOW);
    assert!(user_at(&mut doc, review("rv-2", vec![stale], None), NOW + HOUR).is_err());
}

#[test]
fn directive_item_scoped_row_lapses_on_completion() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    let id = directive_id(apply(&mut doc, propose_kind("t1", DirectiveKind::Task, DirectiveScope::work_item(w.clone()), None)));
    assert_eq!(view(&doc, &id).expires_when, Some(DirectiveExpiry::ItemCompleted { work_item_id: w.clone() }));
    assert_eq!(view_at(&doc, &id, NOW + 30 * DAY).status, DirectiveStatus::Active, "no time lapse");
    apply(
        &mut doc,
        WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
            work_item_id: w,
            changes: WorkItemChanges { status: Some(WorkItemStatus::Completed), ..Default::default() },
            operation_id: "done".into(),
        }),
    )
    .unwrap();
    assert!(matches!(status(&doc, &id), DirectiveStatus::Expired { .. }));
}

#[test]
fn directive_space_root_row_lapses_7_days_after_approval_and_renew_moves_it() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    assign(&mut doc, "as-1", "c1", &w);
    let id = directive_id(apply_as(
        &mut doc,
        &agent("c1"),
        propose_kind("d1", DirectiveKind::Decision, DirectiveScope::space_root(), None),
    ));
    let pending = view(&doc, &id);
    assert_eq!(pending.status, DirectiveStatus::Active, "in force unapproved");
    assert_eq!(pending.weight, DirectiveWeight::Unapproved);
    assert_eq!(pending.expires_when, Some(DirectiveExpiry::At { at: NOW + 7 * DAY }));

    let approved_at = NOW + 3 * DAY;
    user_at(&mut doc, review("rv", vec![decide(&id, DirectiveDecisionAction::Approve)], None), approved_at).unwrap();
    let lapse = approved_at + 7 * DAY;
    assert_eq!(view_at(&doc, &id, approved_at).expires_when, Some(DirectiveExpiry::At { at: lapse }));
    assert_eq!(view_at(&doc, &id, lapse - 1).status, DirectiveStatus::Active);
    assert!(matches!(view_at(&doc, &id, lapse).status, DirectiveStatus::Expired { .. }));

    user_at(&mut doc, review("renew", vec![decide(&id, DirectiveDecisionAction::Renew)], None), lapse - HOUR).unwrap();
    assert_eq!(view_at(&doc, &id, lapse).expires_when, Some(DirectiveExpiry::At { at: lapse - HOUR + 7 * DAY }));
    assert_eq!(view_at(&doc, &id, lapse).status, DirectiveStatus::Active);
    // Renew is the user's: agents cannot.
    let renew = review("renew-agent", vec![decide(&id, DirectiveDecisionAction::Renew)], None);
    assert_eq!(apply_as(&mut doc, &agent("c1"), renew).unwrap_err().code, WorkOutlineErrorCode::Unauthorized);
}

#[test]
fn directive_renew_needs_a_dated_lapse() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    let id = directive_id(apply(&mut doc, propose_kind("t1", DirectiveKind::Task, DirectiveScope::work_item(w), None)));
    assert!(apply(&mut doc, review("renew", vec![decide(&id, DirectiveDecisionAction::Renew)], None)).is_err());
}

#[test]
fn directive_cited_row_is_approved_at_once_and_undoable_until_seen() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    assign(&mut doc, "as-1", "c1", &w);
    let old = directive_id(apply(&mut doc, propose("op-old", "One job per slot a/b/c", &[], None)));
    let new = directive_id(apply_as(&mut doc, &agent("c1"), propose("op-new", "Use slots a–f", &[&old], Some(cited("c1")))));
    let fresh = view(&doc, &new);
    assert!(fresh.approved && !fresh.provisional && fresh.undoable);
    assert!(matches!(status(&doc, &old), DirectiveStatus::Superseded { .. }));
    assert_eq!(fresh.expires_when, Some(DirectiveExpiry::At { at: NOW + 7 * DAY }));

    // Seen ends Undo; a later reject is refused (retire instead).
    apply(&mut doc, review("seen", vec![decide(&new, DirectiveDecisionAction::Seen)], None)).unwrap();
    assert!(!view(&doc, &new).undoable);
    assert!(apply(&mut doc, review("undo", vec![decide(&new, DirectiveDecisionAction::Reject)], None)).is_err());
    assert!(matches!(status(&doc, &old), DirectiveStatus::Superseded { .. }));
}

#[test]
fn directive_undo_restores_what_it_replaced() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    assign(&mut doc, "as-1", "c1", &w);
    let old = directive_id(apply(&mut doc, propose("op-old", "One job per slot a/b/c", &[], None)));
    let new = directive_id(apply_as(&mut doc, &agent("c1"), propose("op-new", "Use slots a–f", &[&old], Some(cited("c1")))));
    apply(&mut doc, review("undo", vec![decide(&new, DirectiveDecisionAction::Reject)], None)).unwrap();
    assert!(matches!(status(&doc, &new), DirectiveStatus::Rejected { .. }));
    assert_eq!(status(&doc, &old), DirectiveStatus::Active);
}

#[test]
fn directive_accept_user_cited_clears_an_undoable_v2_row_and_leaves_agent_rows() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    assign(&mut doc, "as-1", "c1", &w);
    let cited_id = directive_id(apply_as(&mut doc, &agent("c1"), propose("op-c", "Use slots a–f", &[], Some(cited("c1")))));
    let agent_id = directive_id(apply_as(&mut doc, &agent("c1"), propose("op-a", "Release notes on Fridays", &[], None)));
    assert!(view(&doc, &cited_id).awaits_review() && view(&doc, &agent_id).awaits_review());

    apply(&mut doc, review("accept", vec![], Some(DirectiveAcceptScope::UserCited))).unwrap();
    let cited_view = view(&doc, &cited_id);
    assert!(!cited_view.undoable && !cited_view.awaits_review(), "{cited_view:?}");
    let agent_view = view(&doc, &agent_id);
    assert!(agent_view.unapproved() && agent_view.awaits_review(), "agent rows stay for review");

    // acceptAll clears the rest, including a new undoable row.
    let cited_2 = directive_id(apply_as(&mut doc, &agent("c1"), propose("op-c2", "Use slots a–e", &[], Some(cited("c1")))));
    assert!(view(&doc, &cited_2).undoable);
    apply(&mut doc, review("accept-all", vec![], Some(DirectiveAcceptScope::All))).unwrap();
    assert!(!view(&doc, &agent_id).awaits_review());
    let cited_2_view = view(&doc, &cited_2);
    assert!(!cited_2_view.undoable && !cited_2_view.awaits_review(), "{cited_2_view:?}");
    let record = doc.directive_records(SPACE).into_iter().find(|r| r.id == cited_2).unwrap();
    assert!(record.approval.is_some(), "acceptAll writes the approval that closes the card");
}

#[test]
fn directive_seen_and_the_reject_guard_apply_to_user_cited_rows_only() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    assign(&mut doc, "as-1", "c1", &w);
    let agent_id = directive_id(apply_as(&mut doc, &agent("c1"), propose("op-a", "Release notes on Fridays", &[], None)));
    // Seen writes nothing on an agent row, so a later reject still works.
    apply(&mut doc, review("seen", vec![decide(&agent_id, DirectiveDecisionAction::Seen)], None)).unwrap();
    let record = doc.directive_records(SPACE).into_iter().find(|r| r.id == agent_id).unwrap();
    assert!(record.seen.is_none());
    apply(&mut doc, review("reject", vec![decide(&agent_id, DirectiveDecisionAction::Reject)], None)).unwrap();
    assert!(matches!(status(&doc, &agent_id), DirectiveStatus::Rejected { .. }));
}

/// A paired device row last seen `ago` ms before `NOW` (`None`: never seen).
fn peer(id: &str, name: &str, ago: Option<i64>, v2: bool) -> mast_proto::entities::Device {
    let mut d = device(id, name);
    d.last_seen_at = ago.map(|ago| chrono::DateTime::from_timestamp_millis(NOW - ago).unwrap());
    d.capabilities = if v2 { vec![mast_proto::capabilities::DIRECTIVE_LEDGER_V2.into()] } else { Vec::new() };
    d
}

#[test]
fn directive_rows_stay_v1_while_a_recently_seen_device_lacks_v2() {
    let mut doc = doc_with_spaces("dev-a");
    doc.upsert_device(&peer("dev-a", "laptop", Some(0), true)).unwrap();
    // A recent peer without directive-ledger-v2 blocks.
    doc.upsert_device(&peer("dev-b", "desktop", Some(2 * DAY), false)).unwrap();
    let w = item(&mut doc, "op-w", None);
    assign(&mut doc, "as-1", "c1", &w);

    // The new kinds wait, and the refusal names the device.
    let error = apply(&mut doc, propose_kind("f1", DirectiveKind::Focus, DirectiveScope::space_root(), None)).unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Invalid);
    assert!(error.message.contains("desktop"), "{}", error.message);
    // A decision is written as a legacy row.
    let id = directive_id(apply_as(&mut doc, &agent("c1"), propose("op-a", "Release notes on Fridays", &[], None)));
    let record = doc.directive_records(SPACE).into_iter().find(|r| r.id == id).unwrap();
    assert_eq!((record.ledger_version, record.expires_when.clone()), (0, None));
    assert_eq!(status(&doc, &id), DirectiveStatus::Proposed, "v1 semantics: an agent's row is a proposal");

    // Once the peer advertises v2, rows are v2.
    doc.upsert_device(&peer("dev-b", "desktop", Some(2 * DAY), true)).unwrap();
    let id = directive_id(apply_as(&mut doc, &agent("c1"), propose("op-b", "Release notes on Thursdays", &[], None)));
    let record = doc.directive_records(SPACE).into_iter().find(|r| r.id == id).unwrap();
    assert_eq!(record.ledger_version, LEDGER_VERSION_2);
    assert!(view(&doc, &id).unapproved());
}

#[test]
fn directive_gate_ignores_stale_and_never_seen_devices_but_not_the_writer() {
    let window = mast_proto::directives::limits::LEDGER_GATE_RECENT_DEVICE_MS;
    let mut doc = doc_with_spaces("dev-a");
    doc.upsert_device(&peer("dev-a", "laptop", Some(0), true)).unwrap();
    // Not seen for over 30 days, and never seen: neither blocks.
    doc.upsert_device(&peer("dev-old", "old tower", Some(window + DAY), false)).unwrap();
    doc.upsert_device(&peer("dev-none", "never seen", None, false)).unwrap();
    let id = directive_id(apply(&mut doc, propose_kind("f1", DirectiveKind::Focus, DirectiveScope::space_root(), None)));
    assert_eq!(doc.directive_records(SPACE).into_iter().find(|r| r.id == id).unwrap().ledger_version, LEDGER_VERSION_2);

    // The writing device always counts, even with no recent lastSeenAt.
    doc.upsert_device(&peer("dev-a", "laptop", None, false)).unwrap();
    let error = apply(&mut doc, propose_kind("f2", DirectiveKind::Focus, DirectiveScope::space_root(), None)).unwrap_err();
    assert!(error.message.contains("laptop"), "{}", error.message);
    assert!(!error.message.contains("old tower") && !error.message.contains("never seen"), "{}", error.message);
}

#[test]
fn directive_an_agents_lapse_is_its_scope_item_or_within_7_days() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    let other = item(&mut doc, "op-other", None);
    assign(&mut doc, "as-1", "c1", &w);
    let with = |op: &str, scope: DirectiveScope, expiry: DirectiveExpiry| {
        let mut mutation = propose_kind(op, DirectiveKind::Decision, scope, None);
        if let WorkOutlineMutation::ProposeDirective(p) = &mut mutation {
            p.expires_when = Some(expiry);
        }
        mutation
    };
    let refused = [
        ("commit", DirectiveScope::work_item(w.as_str()), DirectiveExpiry::CommitLanded { sha: "abcdef1".into() }),
        ("other-item", DirectiveScope::work_item(w.as_str()), DirectiveExpiry::ItemCompleted { work_item_id: other.clone() }),
        ("root-item", DirectiveScope::space_root(), DirectiveExpiry::ItemCompleted { work_item_id: w.clone() }),
        ("far", DirectiveScope::work_item(w.as_str()), DirectiveExpiry::At { at: NOW + 8 * DAY }),
    ];
    for (op, scope, expiry) in refused {
        assert!(apply_as(&mut doc, &agent("c1"), with(op, scope, expiry)).is_err(), "{op}");
    }
    let own = with("own", DirectiveScope::work_item(w.as_str()), DirectiveExpiry::ItemCompleted { work_item_id: w.clone() });
    assert!(apply_as(&mut doc, &agent("c1"), own).is_ok());
    let soon = with("soon", DirectiveScope::work_item(w.as_str()), DirectiveExpiry::At { at: NOW + 6 * DAY });
    assert!(apply_as(&mut doc, &agent("c1"), soon).is_ok());
    // The user may name any lapse.
    let commit = with("user-commit", DirectiveScope::work_item(w.as_str()), DirectiveExpiry::CommitLanded { sha: "abcdef1".into() });
    assert!(apply(&mut doc, commit).is_ok());
}

#[test]
fn directive_an_override_needs_an_at_lapse() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    let target = || DirectiveOverrides::Text { scope: DirectiveScope::space_root(), quote: "No builds on the laptop".into() };
    let with = |op: &str, expiry: DirectiveExpiry| {
        let mut mutation = propose_kind(op, DirectiveKind::Override, DirectiveScope::work_item(w.as_str()), Some(target()));
        if let WorkOutlineMutation::ProposeDirective(p) = &mut mutation {
            p.expires_when = Some(expiry);
        }
        mutation
    };
    let error = apply(&mut doc, with("o1", DirectiveExpiry::ItemCompleted { work_item_id: w.clone() })).unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Invalid);
    assert!(error.message.contains("`at` lapse"), "{}", error.message);
    assert!(apply(&mut doc, with("o2", DirectiveExpiry::CommitLanded { sha: "abcdef1".into() })).is_err());
    // A dated override scoped to the item is accepted, and lapses at its time or
    // when the item completes, whichever is first.
    let id = directive_id(apply(&mut doc, with("o3", DirectiveExpiry::At { at: NOW + 2 * DAY })));
    let live = view(&doc, &id);
    assert_eq!(live.weight, DirectiveWeight::Override);
    assert_eq!(live.expires_when, Some(DirectiveExpiry::At { at: NOW + 2 * DAY }));
}

// ---- D-118 F5: the resolved-ledger cache ----

fn fresh_views(doc: &RegistryDoc, at: i64) -> Vec<DirectiveView> {
    mast_proto::directives::resolve_directives(
        &doc.directive_records(SPACE),
        &doc.directive_copies(SPACE),
        &doc.completed_work_items(SPACE),
        at,
    )
}

#[test]
fn directive_cache_resolves_once_per_change() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    directive_id(apply(&mut doc, propose("op-1", "One job per slot a/b/c, cap 3 total", &[], None)));
    let mut params = match propose("op-2", "Until W lands, run tests serially", &[], None) {
        WorkOutlineMutation::ProposeDirective(p) => p,
        _ => unreachable!(),
    };
    params.expires_when = Some(DirectiveExpiry::ItemCompleted { work_item_id: w.clone() });
    let until_w = directive_id(apply(&mut doc, WorkOutlineMutation::ProposeDirective(params)));

    // Repeated reads resolve once.
    let first = doc.directive_views(SPACE, NOW);
    let base = doc.directive_resolve_count();
    for at in [NOW, NOW + 1, NOW + HOUR] {
        assert_eq!(doc.directive_views(SPACE, at), fresh_views(&doc, at));
    }
    assert_eq!(doc.directive_views(SPACE, NOW), first);
    assert_eq!(doc.directive_resolve_count(), base, "cache hits");

    // A directive change resolves once, however many reads follow.
    directive_id(apply(&mut doc, propose("op-3", "Item page uses option A", &[], None)));
    let after_change = doc.directive_resolve_count();
    for _ in 0..3 {
        assert_eq!(doc.directive_views(SPACE, NOW), fresh_views(&doc, NOW));
    }
    let resolved = doc.directive_resolve_count() - base;
    assert_eq!(resolved, 1, "one resolve for one change ({after_change} after the write)");

    // An unrelated work-item edit keeps the cache; a completion drops it.
    let base = doc.directive_resolve_count();
    item(&mut doc, "op-other", None);
    doc.directive_views(SPACE, NOW);
    assert_eq!(doc.directive_resolve_count(), base, "no item completed");
    apply(
        &mut doc,
        WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
            work_item_id: w,
            changes: WorkItemChanges { status: Some(WorkItemStatus::Completed), ..Default::default() },
            operation_id: "done".into(),
        }),
    )
    .unwrap();
    assert!(matches!(status(&doc, &until_w), DirectiveStatus::Expired { .. }));
    assert_eq!(doc.directive_resolve_count(), base + 1);
    assert_eq!(doc.directive_views(SPACE, NOW), fresh_views(&doc, NOW));

    // Crossing a lapse instant resolves again, and the result is current.
    let base = doc.directive_resolve_count();
    let later = NOW + 8 * 24 * HOUR;
    assert_eq!(doc.directive_views(SPACE, later), fresh_views(&doc, later));
    assert_eq!(doc.directive_resolve_count(), base + 1);
    assert_eq!(doc.directive_views(SPACE, later + 1), fresh_views(&doc, later + 1));
    assert_eq!(doc.directive_resolve_count(), base + 1);
}

#[test]
fn directive_review_reads_the_warm_cache() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    assign(&mut doc, "as-1", "c1", &w);
    let ids: Vec<String> = (0..3)
        .map(|n| directive_id(apply_as(&mut doc, &agent("c1"), propose(&format!("op-{n}"), &format!("Use option {n}"), &[], None))))
        .collect();
    doc.directive_views(SPACE, NOW);
    let base = doc.directive_resolve_count();
    apply(&mut doc, review("rv", vec![decide(&ids[0], DirectiveDecisionAction::Approve)], None)).unwrap();
    // The review read the cached resolve; its write invalidates it once.
    doc.directive_views(SPACE, NOW);
    assert!(doc.directive_resolve_count() <= base + 1, "{} resolves", doc.directive_resolve_count() - base);
    let base = doc.directive_resolve_count();
    apply(&mut doc, review("rv-all", vec![], Some(DirectiveAcceptScope::All))).unwrap();
    doc.directive_views(SPACE, NOW);
    assert!(doc.directive_resolve_count() <= base + 1, "{} resolves", doc.directive_resolve_count() - base);
    assert!(ids.iter().all(|id| view(&doc, id).approved));
}

#[test]
fn directive_cache_drops_a_resolve_that_raced_a_write() {
    let mut doc = doc_with_spaces("dev-a");
    directive_id(apply(&mut doc, propose("op-1", "One job per slot a/b/c, cap 3 total", &[], None)));
    // Inputs copied out, then a write lands before the resolve is stored.
    let inputs = doc.directive_ledger_inputs(SPACE);
    directive_id(apply(&mut doc, propose("op-2", "Item page uses option A", &[], None)));
    doc.store_resolved_ledger(SPACE, inputs.resolve(NOW));
    assert!(doc.cached_directive_views(SPACE, NOW).is_none_or(|views| views.len() == 2));
    assert_eq!(doc.directive_views(SPACE, NOW).len(), 2);
}


// ── the ledger-v2 migration (T5) ────────────────────────────────────────────

/// Rewrite a stored row's kind (legacy kinds can no longer be proposed).
fn set_kind(doc: &mut RegistryDoc, id: &str, kind: DirectiveKind) {
    let set = BTreeMap::from([("kind".to_owned(), json!(kind.as_str()))]);
    doc.commit(vec![Planned::update(KIND_DIRECTIVES, id, set)], &[]).unwrap();
}

fn record(doc: &RegistryDoc, id: &str) -> DirectiveRecord {
    doc.directive_records(SPACE).into_iter().find(|r| r.id == id).unwrap()
}

fn in_force(doc: &RegistryDoc, at: i64) -> BTreeSet<String> {
    doc.directive_views(SPACE, at).into_iter().filter(|v| v.in_force()).map(|v| v.id).collect()
}

struct Legacy {
    doc: RegistryDoc,
    work_item: String,
    proposed: String,
    old_proposal: String,
    provisional: String,
    confirmed: String,
    approved: String,
    item_scoped: String,
    done_item: String,
    rule: String,
    cited_rule: String,
    rejected: String,
    retired: String,
}

/// A Space whose ledger holds every first-model state, written while a peer
/// without `directive-ledger-v2` held the gate, which then opens.
fn legacy_fixture() -> Legacy {
    let mut doc = doc_with_spaces("dev-a");
    doc.upsert_device(&peer("dev-a", "laptop", Some(0), true)).unwrap();
    doc.upsert_device(&peer("dev-b", "desktop", Some(DAY), false)).unwrap();
    let work_item = item(&mut doc, "op-w", None);
    let finished = item(&mut doc, "op-done", None);
    assign(&mut doc, "as-1", "c1", &work_item);
    let agent_at = |doc: &mut RegistryDoc, mutation: WorkOutlineMutation, at: i64| {
        directive_id(doc.apply_work_outline_mutation(&mutation, &agent("c1"), at))
    };
    let proposed = agent_at(&mut doc, propose("p-1", "Proposed by an agent", &[], None), NOW - DAY);
    let old_proposal = agent_at(&mut doc, propose("p-2", "Never reviewed", &[], None), NOW - 8 * DAY);
    let provisional = agent_at(&mut doc, propose("p-3", "Cited an hour ago", &[], Some(cited("c1"))), NOW - HOUR);
    let confirmed = agent_at(&mut doc, propose("p-4", "Cited two days ago", &[], Some(cited("c1"))), NOW - 2 * DAY);
    let approved = agent_at(&mut doc, propose("p-5", "Approved decision", &[], None), NOW - 3 * DAY);
    let item_scoped = agent_at(
        &mut doc,
        propose_kind("p-6", DirectiveKind::Decision, DirectiveScope::work_item(work_item.clone()), None),
        NOW - 3 * DAY,
    );
    let done_item = directive_id(user_at(
        &mut doc,
        propose_kind("p-7", DirectiveKind::Decision, DirectiveScope::work_item(finished.clone()), None),
        NOW - 3 * DAY,
    ));
    let rule = agent_at(&mut doc, propose("p-8", "Slots a to c", &[], None), NOW - 10 * DAY);
    let cited_rule = agent_at(&mut doc, propose("p-9", "Desktop only", &[], Some(cited("c1"))), NOW - 10 * DAY);
    let rejected = agent_at(&mut doc, propose("p-10", "Rejected", &[], None), NOW - DAY);
    let retired = agent_at(&mut doc, propose("p-11", "Retired", &[], None), NOW - DAY);
    let decisions = [&approved, &item_scoped, &rule, &retired]
        .iter()
        .map(|id| decide(id, DirectiveDecisionAction::Approve))
        .chain([decide(&rejected, DirectiveDecisionAction::Reject)])
        .collect();
    user_at(&mut doc, review("rv-1", decisions, None), NOW - 2 * DAY).unwrap();
    user_at(&mut doc, review("rv-2", vec![decide(&retired, DirectiveDecisionAction::Retire)], None), NOW - DAY).unwrap();
    set_kind(&mut doc, &rule, DirectiveKind::Rule);
    set_kind(&mut doc, &cited_rule, DirectiveKind::Preference);
    // The finished item completes with its v1 row still in force.
    apply(
        &mut doc,
        WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
            work_item_id: finished,
            changes: WorkItemChanges { status: Some(WorkItemStatus::Completed), ..Default::default() },
            operation_id: "done".into(),
        }),
    )
    .unwrap();
    assert!(doc.directive_records(SPACE).iter().all(|r| !r.is_v2()), "the fixture is first-model only");
    Legacy {
        doc,
        work_item,
        proposed,
        old_proposal,
        provisional,
        confirmed,
        approved,
        item_scoped,
        done_item,
        rule,
        cited_rule,
        rejected,
        retired,
    }
}

#[test]
fn ledger_migration_waits_for_the_v2_gate() {
    let mut f = legacy_fixture();
    let generation = f.doc.generation();
    let report = f.doc.migrate_directive_ledger(SPACE, NOW).unwrap();
    assert_eq!(report.blocked_by, vec!["desktop".to_owned()]);
    assert!(!report.wrote());
    assert_eq!(f.doc.generation(), generation, "nothing is written while the gate is closed");
}

#[test]
fn ledger_migration_rewrites_every_legacy_state_once() {
    let mut f = legacy_fixture();
    f.doc.upsert_device(&peer("dev-b", "desktop", Some(DAY), true)).unwrap();
    let before_force = in_force(&f.doc, NOW);
    let before: HashMap<String, DirectiveStatus> =
        f.doc.directive_views(SPACE, NOW).into_iter().map(|v| (v.id, v.status)).collect();

    let report = f.doc.migrate_directive_ledger(SPACE, NOW).unwrap();
    assert!(report.blocked_by.is_empty());
    let mut migrated = report.migrated.clone();
    migrated.sort();
    let mut expected = vec![
        f.proposed.clone(),
        f.provisional.clone(),
        f.confirmed.clone(),
        f.approved.clone(),
        f.item_scoped.clone(),
        f.rule.clone(),
        f.cited_rule.clone(),
    ];
    expected.sort();
    assert_eq!(migrated, expected);
    assert_eq!(report.kept_v1, vec![f.done_item.clone()]);
    let mut choices = report.choices.clone();
    choices.sort();
    let mut rules = vec![f.rule.clone(), f.cited_rule.clone()];
    rules.sort();
    assert_eq!(choices, rules);
    // One revision for the Space-level set (no project in this Space).
    assert_eq!(report.revisions.len(), 1);
    let revision = f.doc.directive_set_revisions(SPACE).into_iter().find(|r| r.id == report.revisions[0]).unwrap();
    assert_eq!(revision.reason.as_deref(), Some(MIGRATION_REVISION_REASON));
    assert_eq!(revision.created_by.as_ref().map(|a| a.kind), Some(WorkOutlineActorKind::System));

    // No directive in force before is out of force after.
    let after_force = in_force(&f.doc, NOW);
    assert!(before_force.is_subset(&after_force), "{before_force:?} ⊄ {after_force:?}");

    // Agent proposals: in force unapproved, lapsing 7 days after creation.
    let proposed = view(&f.doc, &f.proposed);
    assert!(proposed.unapproved());
    assert_eq!(proposed.expires_when, Some(DirectiveExpiry::At { at: NOW - DAY + 7 * DAY }));
    assert!(matches!(view_at(&f.doc, &f.proposed, NOW + 6 * DAY + 1).status, DirectiveStatus::Expired { .. }));
    // A cited row past its 24 hours is approved and seen; a provisional one
    // is approved and still undoable.
    let confirmed = view(&f.doc, &f.confirmed);
    assert!(confirmed.approved && !confirmed.undoable && !confirmed.awaits_review());
    let provisional = view(&f.doc, &f.provisional);
    assert!(provisional.approved && provisional.undoable);
    // Approved decisions keep their kind; the 7 days start now, or the item.
    let approved = view(&f.doc, &f.approved);
    assert_eq!((approved.kind, approved.status.clone()), (DirectiveKind::Decision, DirectiveStatus::Active));
    assert_eq!(approved.expires_when, Some(DirectiveExpiry::At { at: NOW + 7 * DAY }));
    assert_eq!(
        view(&f.doc, &f.item_scoped).expires_when,
        Some(DirectiveExpiry::ItemCompleted { work_item_id: f.work_item.clone() })
    );
    // Legacy rules: in force at approved weight, no lapse, waiting.
    for id in [&f.rule, &f.cited_rule] {
        let rule = view(&f.doc, id);
        assert!(rule.migration_choice && rule.approved && rule.awaits_review(), "{rule:?}");
        assert_eq!(rule.expires_when, None);
        assert_eq!(view_at(&f.doc, id, NOW + 365 * DAY).status, DirectiveStatus::Active, "never lapses");
    }
    // Rejected, retired and lapsed rows keep their first-model reading.
    for id in [&f.rejected, &f.retired, &f.old_proposal, &f.done_item] {
        assert!(!record(&f.doc, id).is_v2(), "{id}");
        assert_eq!(view(&f.doc, id).status, before[id.as_str()]);
    }

    // A second run writes nothing.
    let generation = f.doc.generation();
    let again = f.doc.migrate_directive_ledger(SPACE, NOW).unwrap();
    assert!(!again.wrote(), "{again:?}");
    assert_eq!(f.doc.generation(), generation);
}

#[test]
fn ledger_migration_records_one_revision_per_project_set() {
    let mut doc = doc_with_spaces("dev-a");
    doc.upsert_device(&peer("dev-b", "desktop", Some(DAY), false)).unwrap();
    let alpha = project(&mut doc, "op-alpha");
    let task = item(&mut doc, "op-task", Some(&alpha));
    let root = directive_id(apply(&mut doc, propose("p-1", "Space rule", &[], None)));
    let scoped = directive_id(apply(
        &mut doc,
        propose_kind("p-2", DirectiveKind::Decision, DirectiveScope::work_item(task), None),
    ));
    doc.upsert_device(&peer("dev-b", "desktop", Some(DAY), true)).unwrap();
    assert!(!record(&doc, &root).is_v2() && !record(&doc, &scoped).is_v2());
    let report = doc.migrate_directive_ledger(SPACE, NOW).unwrap();
    let revisions = doc.directive_set_revisions(SPACE);
    let sets: BTreeSet<Option<String>> = revisions
        .iter()
        .filter(|r| report.revisions.contains(&r.id))
        .map(|r| r.project_item_id.clone())
        .collect();
    assert_eq!(sets, BTreeSet::from([None, Some(alpha.clone())]));
    let project_set = revisions.iter().find(|r| r.project_item_id.as_deref() == Some(alpha.as_str())).unwrap();
    assert_eq!(project_set.entries.len(), 2, "the project's set holds both rows");
}

fn legacy_rule_doc() -> (RegistryDoc, String) {
    let mut f = legacy_fixture();
    f.doc.upsert_device(&peer("dev-b", "desktop", Some(DAY), true)).unwrap();
    f.doc.migrate_directive_ledger(SPACE, NOW).unwrap();
    (f.doc, f.rule)
}

fn choose(id: &str, action: DirectiveDecisionAction) -> DirectiveDecision {
    decide(id, action)
}

#[test]
fn make_instruction_writes_one_space_instruction_and_retires_the_directive() {
    let (mut doc, rule) = legacy_rule_doc();
    let generation = doc.generation();
    let before = doc.work_outline_snapshot(SPACE, true).instructions.len();
    apply(&mut doc, review("mk-1", vec![choose(&rule, DirectiveDecisionAction::MakeInstruction)], None)).unwrap();
    assert_eq!(doc.generation(), generation + 1, "one batch");
    let instructions = doc.work_outline_snapshot(SPACE, true).instructions;
    assert_eq!(instructions.len(), before + 1);
    let made = instructions.iter().find(|i| i.text == "Slots a to c").expect("the new instruction");
    assert_eq!(made.work_item_id, None, "a Space-root rule is a Space instruction");
    let retired = view(&doc, &rule);
    assert!(retired.status.is_retired(), "{:?}", retired.status);
    assert_eq!(retired.expiry.and_then(|m| m.reason).as_deref(), Some(MADE_INSTRUCTION_REASON));
    // A replay of the same review writes nothing more.
    apply(&mut doc, review("mk-1", vec![choose(&rule, DirectiveDecisionAction::MakeInstruction)], None)).unwrap_err();
    assert_eq!(doc.work_outline_snapshot(SPACE, true).instructions.len(), before + 1);
}

#[test]
fn make_global_instruction_writes_user_config_with_the_review() {
    let (mut doc, rule) = legacy_rule_doc();
    let generation = doc.generation();
    let mut decision = choose(&rule, DirectiveDecisionAction::MakeGlobalInstruction);
    decision.text = Some("Desktop slots a to c by default".into());
    apply(&mut doc, review("mk-g", vec![decision], None)).unwrap();
    assert_eq!(doc.generation(), generation + 1, "one batch");
    let global = doc.user_instructions(false);
    assert_eq!(global.len(), 1);
    assert_eq!(global[0].text, "Desktop slots a to c by default");
    assert_eq!(
        doc.overlay_row(mast_proto::user_config::KIND_USER_INSTRUCTIONS, &global[0].id).and_then(|row| super::super::materialize::str_field(&row, "sourceProposalId")),
        Some(rule.clone())
    );
    assert!(view(&doc, &rule).status.is_retired());
}

#[test]
fn keep_as_override_writes_an_approved_override_that_lapses_in_24_hours() {
    let (mut doc, rule) = legacy_rule_doc();
    apply(&mut doc, review("ko-1", vec![choose(&rule, DirectiveDecisionAction::KeepAsOverride)], None)).unwrap();
    let legacy = view(&doc, &rule);
    assert_eq!(legacy.expiry.and_then(|m| m.reason).as_deref(), Some(KEPT_AS_OVERRIDE_REASON));
    let id = derive_id(&format!("ko-1/{rule}"), droles::DIRECTIVE);
    let kept = view(&doc, &id);
    assert_eq!(kept.kind, DirectiveKind::Override);
    assert!(kept.approved && kept.in_force() && !kept.awaits_review(), "{kept:?}");
    assert_eq!(kept.text, "Slots a to c");
    assert_eq!(kept.expires_when, Some(DirectiveExpiry::At { at: NOW + 24 * HOUR }));
    assert!(matches!(view_at(&doc, &id, NOW + 25 * HOUR).status, DirectiveStatus::Expired { .. }));

    // The user may set the lapse; a past one is refused.
    let (mut doc, rule) = legacy_rule_doc();
    let mut decision = choose(&rule, DirectiveDecisionAction::KeepAsOverride);
    decision.expires_at = Some(NOW - 1);
    assert_eq!(apply(&mut doc, review("ko-2", vec![decision.clone()], None)).unwrap_err().code, WorkOutlineErrorCode::Invalid);
    decision.expires_at = Some(NOW + 3 * DAY);
    apply(&mut doc, review("ko-3", vec![decision], None)).unwrap();
    let id = derive_id(&format!("ko-3/{rule}"), droles::DIRECTIVE);
    assert_eq!(view(&doc, &id).expires_when, Some(DirectiveExpiry::At { at: NOW + 3 * DAY }));
}

#[test]
fn a_legacy_rule_is_answered_only_by_a_migration_choice() {
    let (mut doc, rule) = legacy_rule_doc();
    // Approve and Edit are refused; Accept all leaves it waiting.
    for action in [DirectiveDecisionAction::Approve, DirectiveDecisionAction::Edit] {
        let mut decision = choose(&rule, action);
        decision.text = Some("Reworded".into());
        assert_eq!(apply(&mut doc, review("no-1", vec![decision], None)).unwrap_err().code, WorkOutlineErrorCode::Invalid);
    }
    apply(&mut doc, review("all-1", Vec::new(), Some(DirectiveAcceptScope::All))).unwrap();
    assert!(view(&doc, &rule).migration_choice, "Accept all does not answer a legacy rule");
    // A choice on a row that is not waiting is refused.
    let decision_id = doc
        .directive_views(SPACE, NOW)
        .into_iter()
        .find(|v| v.kind == DirectiveKind::Decision && v.in_force())
        .unwrap()
        .id;
    assert_eq!(
        apply(&mut doc, review("no-2", vec![choose(&decision_id, DirectiveDecisionAction::MakeInstruction)], None))
            .unwrap_err()
            .code,
        WorkOutlineErrorCode::Invalid
    );
    // Retire is the third choice.
    apply(&mut doc, review("rt-1", vec![choose(&rule, DirectiveDecisionAction::Retire)], None)).unwrap();
    assert!(view(&doc, &rule).status.is_retired());
}

#[test]
fn an_unapproved_legacy_proposal_waits_for_the_choice_and_lapses_at_creation_plus_7_days() {
    let mut f = legacy_fixture();
    set_kind(&mut f.doc, &f.proposed, DirectiveKind::Rule);
    f.doc.upsert_device(&peer("dev-b", "desktop", Some(DAY), true)).unwrap();
    f.doc.migrate_directive_ledger(SPACE, NOW).unwrap();
    let mut doc = f.doc;
    let rule = f.proposed;
    let due = record(&doc, &rule).created_at + mast_proto::directives::limits::UNREVIEWED_EXPIRY_MS;
    let lapse = Some(DirectiveExpiry::At { at: due });
    let waiting = view(&doc, &rule);
    assert!(waiting.migration_choice && !waiting.approved && waiting.awaits_review(), "{waiting:?}");
    assert_eq!(waiting.weight, DirectiveWeight::Unapproved, "in force at unapproved weight");
    assert_eq!(record(&doc, &rule).expires_when, lapse, "the proposal keeps its creation-time lapse");
    assert!(view_at(&doc, &rule, due - 1).migration_choice);
    assert!(matches!(view_at(&doc, &rule, due).status, DirectiveStatus::Expired { .. }), "it lapses at creation + 7 days");
    // A plain Approve is refused and Accept all leaves it: no approval
    // starts a 7-day clock on a legacy kind.
    assert_eq!(
        apply(&mut doc, review("ap-1", vec![choose(&rule, DirectiveDecisionAction::Approve)], None)).unwrap_err().code,
        WorkOutlineErrorCode::Invalid
    );
    apply(&mut doc, review("all-1", Vec::new(), Some(DirectiveAcceptScope::All))).unwrap();
    let after = view(&doc, &rule);
    assert!(after.migration_choice && !after.approved, "{after:?}");
    assert_eq!(record(&doc, &rule).expires_when, lapse);
    // The user's choice answers it.
    apply(&mut doc, review("ko-1", vec![choose(&rule, DirectiveDecisionAction::KeepAsOverride)], None)).unwrap();
    assert!(view(&doc, &rule).status.is_retired());
}

#[test]
fn a_kept_override_names_no_target_and_keeps_approved_weight() {
    let (mut doc, rule) = legacy_rule_doc();
    apply(&mut doc, review("ko-1", vec![choose(&rule, DirectiveDecisionAction::KeepAsOverride)], None)).unwrap();
    let kept = view(&doc, &derive_id(&format!("ko-1/{rule}"), droles::DIRECTIVE));
    assert_eq!(kept.overrides, None, "the rule's own text is not an instruction it overrides");
    assert_eq!(kept.weight, DirectiveWeight::Approved);
}

#[test]
fn the_migration_preview_writes_nothing() {
    let mut f = legacy_fixture();
    let generation = f.doc.generation();
    assert_eq!(f.doc.ledger_migration_preview(SPACE, NOW).unwrap().blocked_by, vec!["desktop".to_owned()]);
    f.doc.upsert_device(&peer("dev-b", "desktop", Some(DAY), true)).unwrap();
    let generation_open = f.doc.generation();
    assert!(generation_open > generation);
    let preview = f.doc.ledger_migration_preview(SPACE, NOW).unwrap();
    assert!(preview.wrote());
    assert_eq!(f.doc.generation(), generation_open, "a preview commits nothing");
    assert_eq!(preview, f.doc.migrate_directive_ledger(SPACE, NOW).unwrap());
    // Afterwards only the completed item's row is left on v1, and the
    // preview says there is nothing to write.
    let after = f.doc.ledger_migration_preview(SPACE, NOW).unwrap();
    assert!(!after.wrote());
    assert_eq!(after.kept_v1, vec![f.done_item]);
}

#[test]
fn an_approved_legacy_rule_with_no_lapse_stays_in_force_awaiting_the_choice() {
    let (doc, rule) = legacy_rule_doc();
    assert_eq!(record(&doc, &rule).expires_when, None, "the migration writes a legacy rule no lapse");
    let far = view_at(&doc, &rule, NOW + 60 * DAY);
    assert!(far.in_force() && far.approved && far.migration_choice && far.awaits_review(), "{far:?}");
}

#[test]
fn a_legacy_rule_with_a_user_set_lapse_lapses_on_time() {
    // A rule David gave an end time (D-111 style) before the migration keeps
    // it: the migration adds none and the resolver honours it.
    let mut f = legacy_fixture();
    let set = BTreeMap::from([("expiresWhen".to_owned(), json!({"kind": "at", "at": NOW + DAY}))]);
    f.doc.commit(vec![Planned::update(KIND_DIRECTIVES, &f.rule, set)], &[]).unwrap();
    f.doc.upsert_device(&peer("dev-b", "desktop", Some(DAY), true)).unwrap();
    f.doc.migrate_directive_ledger(SPACE, NOW).unwrap();
    assert!(record(&f.doc, &f.rule).is_v2());
    assert_eq!(record(&f.doc, &f.rule).expires_when, Some(DirectiveExpiry::At { at: NOW + DAY }));
    let before = view_at(&f.doc, &f.rule, NOW + DAY - 1);
    assert!(before.in_force() && before.migration_choice, "{before:?}");
    let after = view_at(&f.doc, &f.rule, NOW + DAY);
    assert!(matches!(after.status, DirectiveStatus::Expired { .. }), "{after:?}");
    assert!(!after.migration_choice);
}

// ── T15: the configurable directive lifetime ─────────────────────────────

fn set_lifetime(level: DirectiveLifetimeLevel, item: Option<&str>, ms: Option<i64>, op: &str) -> WorkOutlineMutation {
    WorkOutlineMutation::SetDirectiveLifetime(Box::new(mast_proto::directives::SetDirectiveLifetimeParams {
        space_id: SPACE.into(),
        level,
        work_item_id: item.map(str::to_owned),
        lifetime_ms: ms,
        citation: None,
        operation_id: op.into(),
    }))
}

fn record_of(doc: &RegistryDoc, id: &str) -> DirectiveRecord {
    doc.directive_records(SPACE).into_iter().find(|r| r.id == id).unwrap()
}

use mast_proto::directives::{DirectiveLifetimeLevel, LapseBasis, LifetimeSource};

#[test]
fn lifetime_resolves_item_then_ancestor_then_space_then_global_then_builtin() {
    let mut doc = doc_with_spaces("dev-a");
    let parent = item(&mut doc, "op-p", None);
    let child = item(&mut doc, "op-c", Some(&parent));
    let at = |doc: &RegistryDoc| doc.directive_lifetime_levels(SPACE, Some(&child)).resolved;
    assert_eq!(at(&doc).source, LifetimeSource::Builtin);
    assert_eq!(at(&doc).ms, 7 * DAY);
    apply(&mut doc, set_lifetime(DirectiveLifetimeLevel::Global, None, Some(5 * DAY), "g")).unwrap();
    assert_eq!((at(&doc).ms, at(&doc).source), (5 * DAY, LifetimeSource::Global));
    apply(&mut doc, set_lifetime(DirectiveLifetimeLevel::Space, None, Some(4 * DAY), "s")).unwrap();
    assert_eq!((at(&doc).ms, at(&doc).source), (4 * DAY, LifetimeSource::Space));
    apply(&mut doc, set_lifetime(DirectiveLifetimeLevel::Item, Some(&parent), Some(3 * DAY), "p")).unwrap();
    assert_eq!((at(&doc).ms, at(&doc).source), (3 * DAY, LifetimeSource::Item { work_item_id: parent.clone() }));
    apply(&mut doc, set_lifetime(DirectiveLifetimeLevel::Item, Some(&child), Some(2 * DAY), "c")).unwrap();
    assert_eq!((at(&doc).ms, at(&doc).source), (2 * DAY, LifetimeSource::Item { work_item_id: child.clone() }));
    // Clearing inherits from the next level up.
    apply(&mut doc, set_lifetime(DirectiveLifetimeLevel::Item, Some(&child), None, "c-clear")).unwrap();
    assert_eq!(at(&doc).ms, 3 * DAY);
    // Out of range is refused with a message naming the range.
    for ms in [HOUR - 1, 90 * DAY + 1, 0, -DAY] {
        let error = apply(&mut doc, set_lifetime(DirectiveLifetimeLevel::Space, None, Some(ms), &format!("bad-{ms}"))).unwrap_err();
        assert_eq!(error.code, WorkOutlineErrorCode::Invalid);
        assert!(error.message.contains("1 hour and 90 days"), "{}", error.message);
    }
    assert!(apply(&mut doc, set_lifetime(DirectiveLifetimeLevel::Space, None, Some(HOUR), "min")).is_ok());
    assert!(apply(&mut doc, set_lifetime(DirectiveLifetimeLevel::Space, None, Some(90 * DAY), "max")).is_ok());
    // The system never sets it; a retried operation applies once.
    assert!(apply_as(&mut doc, &system(), set_lifetime(DirectiveLifetimeLevel::Space, None, Some(DAY), "sys")).is_err());
    let generation = doc.generation();
    apply(&mut doc, set_lifetime(DirectiveLifetimeLevel::Space, None, Some(90 * DAY), "max")).unwrap();
    assert_eq!(doc.generation(), generation);
}

#[test]
fn lifetime_a_space_setting_dates_space_rows_but_item_rows_lapse_with_their_item() {
    let mut doc = doc_with_spaces("dev-a");
    apply(&mut doc, set_lifetime(DirectiveLifetimeLevel::Space, None, Some(14 * DAY), "s")).unwrap();
    let w = item(&mut doc, "op-w", None);
    let task = directive_id(apply(&mut doc, propose_kind("t", DirectiveKind::Task, DirectiveScope::space_root(), None)));
    assert_eq!(view(&doc, &task).expires_when, Some(DirectiveExpiry::At { at: NOW + 14 * DAY }));
    assert_eq!(record_of(&doc, &task).lapse_basis, Some(LapseBasis::Default { anchor: NOW }));
    let scoped = directive_id(apply(&mut doc, propose_kind("d", DirectiveKind::Decision, DirectiveScope::work_item(w.clone()), None)));
    assert_eq!(view(&doc, &scoped).expires_when, Some(DirectiveExpiry::ItemCompleted { work_item_id: w }));
    assert_eq!(record_of(&doc, &scoped).lapse_basis, None);
}

#[test]
fn lifetime_overrides_stay_24_hours_and_a_users_date_stands() {
    let mut doc = doc_with_spaces("dev-a");
    let target = DirectiveOverrides::Text { scope: DirectiveScope::space_root(), quote: "No builds on the laptop".into() };
    let over = directive_id(apply(&mut doc, propose_kind("o", DirectiveKind::Override, DirectiveScope::space_root(), Some(target))));
    assert_eq!(view(&doc, &over).expires_when, Some(DirectiveExpiry::At { at: NOW + DAY }));
    let mut dated = propose_kind("dated", DirectiveKind::Decision, DirectiveScope::space_root(), None);
    if let WorkOutlineMutation::ProposeDirective(p) = &mut dated {
        p.expires_when = Some(DirectiveExpiry::At { at: NOW + 30 * DAY });
    }
    let dated = directive_id(apply(&mut doc, dated));
    assert_eq!(record_of(&doc, &dated).lapse_basis, Some(LapseBasis::Explicit));
    apply(&mut doc, set_lifetime(DirectiveLifetimeLevel::Space, None, Some(3 * DAY), "s")).unwrap();
    assert_eq!(view(&doc, &over).expires_when, Some(DirectiveExpiry::At { at: NOW + DAY }));
    assert_eq!(view(&doc, &dated).expires_when, Some(DirectiveExpiry::At { at: NOW + 30 * DAY }));
}

#[test]
fn lifetime_shortening_moves_default_rows_in_one_batch_and_can_expire_them() {
    let mut doc = doc_with_spaces("dev-a");
    let old = directive_id(user_at(&mut doc, propose_kind("old", DirectiveKind::Focus, DirectiveScope::space_root(), None), NOW - 5 * DAY));
    let new = directive_id(apply(&mut doc, propose_kind("new", DirectiveKind::Task, DirectiveScope::space_root(), None)));
    let generation = doc.generation();
    apply(&mut doc, set_lifetime(DirectiveLifetimeLevel::Space, None, Some(3 * DAY), "s")).unwrap();
    assert_eq!(doc.generation(), generation + 1, "the setting and the re-dates are one batch");
    assert_eq!(view(&doc, &new).expires_when, Some(DirectiveExpiry::At { at: NOW + 3 * DAY }));
    // Anchor - 5 d + 3 d is in the past: it reads expired by time.
    assert!(matches!(status(&doc, &old), DirectiveStatus::Expired { .. }), "{:?}", status(&doc, &old));
    // Lengthening again does not revive a row that lapsed.
    apply(&mut doc, set_lifetime(DirectiveLifetimeLevel::Space, None, Some(14 * DAY), "s2")).unwrap();
    assert!(matches!(status(&doc, &old), DirectiveStatus::Expired { .. }));
    assert_eq!(view(&doc, &new).expires_when, Some(DirectiveExpiry::At { at: NOW + 14 * DAY }));
}

#[test]
fn lifetime_renew_restarts_the_lifetime_from_now_and_approval_starts_it() {
    let mut doc = doc_with_spaces("dev-a");
    apply(&mut doc, set_lifetime(DirectiveLifetimeLevel::Space, None, Some(2 * DAY), "s")).unwrap();
    let w = item(&mut doc, "op-w", None);
    assign(&mut doc, "as-1", "c1", &w);
    let id = directive_id(apply_as(&mut doc, &agent("c1"), propose_kind("d", DirectiveKind::Decision, DirectiveScope::space_root(), None)));
    let approved_at = NOW + HOUR;
    user_at(&mut doc, review("rv", vec![decide(&id, DirectiveDecisionAction::Approve)], None), approved_at).unwrap();
    assert_eq!(view_at(&doc, &id, approved_at).expires_when, Some(DirectiveExpiry::At { at: approved_at + 2 * DAY }));
    // D4: Renew resets to the configured window from the renewal, not from
    // the old lapse, and anchors there.
    let renewed_at = approved_at + DAY;
    user_at(&mut doc, review("renew", vec![decide(&id, DirectiveDecisionAction::Renew)], None), renewed_at).unwrap();
    assert_eq!(view_at(&doc, &id, renewed_at).expires_when, Some(DirectiveExpiry::At { at: renewed_at + 2 * DAY }));
    assert_eq!(record_of(&doc, &id).lapse_basis, Some(LapseBasis::Default { anchor: renewed_at }));
    // A later lifetime change moves it from the renewal.
    apply(&mut doc, set_lifetime(DirectiveLifetimeLevel::Space, None, Some(5 * DAY), "s5")).unwrap();
    assert_eq!(view_at(&doc, &id, renewed_at).expires_when, Some(DirectiveExpiry::At { at: renewed_at + 5 * DAY }));
}

#[test]
fn lifetime_bounds_an_agents_date_and_the_refusal_names_value_and_source() {
    let mut doc = doc_with_spaces("dev-a");
    apply(&mut doc, set_lifetime(DirectiveLifetimeLevel::Space, None, Some(3 * DAY), "s")).unwrap();
    let w = item(&mut doc, "op-w", None);
    assign(&mut doc, "as-1", "c1", &w);
    let mut far = propose_kind("far", DirectiveKind::Decision, DirectiveScope::work_item(w.as_str()), None);
    if let WorkOutlineMutation::ProposeDirective(p) = &mut far {
        p.expires_when = Some(DirectiveExpiry::At { at: NOW + 4 * DAY });
    }
    let error = apply_as(&mut doc, &agent("c1"), far).unwrap_err();
    assert!(error.message.contains("3 d (the Space setting)"), "{}", error.message);
}

#[test]
fn lifetime_an_agent_sets_it_only_on_a_cited_user_message_of_its_own_chat() {
    let mut doc = doc_with_spaces("dev-a");
    let with = |citation: Option<DirectiveSource>, op: &str| {
        let mut m = set_lifetime(DirectiveLifetimeLevel::Space, None, Some(14 * DAY), op);
        if let WorkOutlineMutation::SetDirectiveLifetime(p) = &mut m {
            p.citation = citation;
        }
        m
    };
    assert_eq!(apply_as(&mut doc, &agent("c1"), with(None, "none")).unwrap_err().code, WorkOutlineErrorCode::Unauthorized);
    assert!(apply_as(&mut doc, &agent("c1"), with(Some(cited("c2")), "other")).is_err());
    apply_as(&mut doc, &agent("c1"), with(Some(cited("c1")), "ok")).unwrap();
    assert_eq!(doc.directive_lifetime_levels(SPACE, None).space, Some(14 * DAY));
}

#[test]
fn lifetime_upgrade_gives_bases_keeps_dates_and_runs_once() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    let target = DirectiveOverrides::Text { scope: DirectiveScope::space_root(), quote: "No builds on the laptop".into() };
    let created = directive_id(apply(&mut doc, propose_kind("c", DirectiveKind::Task, DirectiveScope::space_root(), None)));
    let over = directive_id(apply(&mut doc, propose_kind("o", DirectiveKind::Override, DirectiveScope::space_root(), Some(target))));
    let scoped = directive_id(apply(&mut doc, propose_kind("i", DirectiveKind::Task, DirectiveScope::work_item(w), None)));
    let mut dated = propose_kind("dated", DirectiveKind::Decision, DirectiveScope::space_root(), None);
    if let WorkOutlineMutation::ProposeDirective(p) = &mut dated {
        p.expires_when = Some(DirectiveExpiry::At { at: NOW + 20 * DAY });
    }
    let dated = directive_id(apply(&mut doc, dated));
    // Strip the bases, as rows written before T15 have none.
    let ids = [&created, &over, &scoped, &dated];
    let plan: Vec<Planned> = ids
        .iter()
        .map(|id| Planned::update(KIND_DIRECTIVES, id, BTreeMap::from([("lapseBasis".to_owned(), Value::Null)])))
        .collect();
    doc.commit(plan, &[]).unwrap();
    let before: Vec<(String, DirectiveStatus, Option<DirectiveExpiry>)> =
        doc.directive_views(SPACE, NOW).into_iter().map(|v| (v.id, v.status, v.expires_when)).collect();

    let report = doc.reconcile_directive_lapses(SPACE, NOW).unwrap();
    assert!(report.restamped.is_empty(), "{report:?}");
    assert_eq!(record_of(&doc, &created).lapse_basis, Some(LapseBasis::Default { anchor: NOW }));
    assert_eq!(record_of(&doc, &over).lapse_basis, Some(LapseBasis::Explicit));
    assert_eq!(record_of(&doc, &dated).lapse_basis, Some(LapseBasis::Explicit));
    assert_eq!(record_of(&doc, &scoped).lapse_basis, None);
    let after: Vec<(String, DirectiveStatus, Option<DirectiveExpiry>)> =
        doc.directive_views(SPACE, NOW).into_iter().map(|v| (v.id, v.status, v.expires_when)).collect();
    assert_eq!(before, after, "every row keeps its status and date");
    let generation = doc.generation();
    assert!(!doc.reconcile_directive_lapses(SPACE, NOW).unwrap().wrote());
    assert_eq!(doc.generation(), generation, "a second run writes nothing");
}

#[test]
fn lifetime_reconcile_restamps_a_peer_row_once() {
    let mut doc = doc_with_spaces("dev-a");
    apply(&mut doc, set_lifetime(DirectiveLifetimeLevel::Space, None, Some(14 * DAY), "s")).unwrap();
    let id = directive_id(apply(&mut doc, propose_kind("t", DirectiveKind::Task, DirectiveScope::space_root(), None)));
    // An older peer wrote the row with the built-in 7 days.
    doc.commit(
        vec![Planned::update(
            KIND_DIRECTIVES,
            &id,
            BTreeMap::from([
                ("expiresWhen".to_owned(), serde_json::to_value(DirectiveExpiry::At { at: NOW + 7 * DAY }).unwrap()),
                ("lapseBasis".to_owned(), Value::Null),
            ]),
        )],
        &[],
    )
    .unwrap();
    let report = doc.reconcile_directive_lapses(SPACE, NOW).unwrap();
    assert_eq!(report.restamped, vec![id.clone()]);
    assert_eq!(view(&doc, &id).expires_when, Some(DirectiveExpiry::At { at: NOW + 14 * DAY }));
    assert!(!doc.reconcile_directive_lapses(SPACE, NOW).unwrap().wrote());
}

/// A pre-T15 ledger-v2 peer (dev-b) seen recently: its writes leave
/// `lapseBasis` as it was.
fn with_pre_t15_peer(doc: &mut RegistryDoc) {
    doc.upsert_device(&peer("dev-b", "old laptop", Some(HOUR), true)).unwrap();
}

/// What a pre-T15 peer's ReviewDirectives Approve writes: the approval and
/// `expiresWhen`, nothing else.
fn old_peer_approve(doc: &mut RegistryDoc, id: &str, approved_at: i64, at: i64) {
    let approval = json!({ "by": actor_row_value(&user("dev-b")), "at": approved_at });
    doc.commit(
        vec![Planned::update(
            KIND_DIRECTIVES,
            id,
            BTreeMap::from([
                ("approval".to_owned(), approval),
                ("expiresWhen".to_owned(), serde_json::to_value(DirectiveExpiry::At { at }).unwrap()),
            ]),
        )],
        &[],
    )
    .unwrap();
}

#[test]
fn lifetime_keeps_a_date_a_pre_t15_peer_set() {
    let mut doc = doc_with_spaces("dev-a");
    with_pre_t15_peer(&mut doc);
    apply(&mut doc, set_lifetime(DirectiveLifetimeLevel::Space, None, Some(14 * DAY), "s")).unwrap();
    let w = item(&mut doc, "op-w", None);
    assign(&mut doc, "as-1", "c1", &w);
    let id = directive_id(apply_as(&mut doc, &agent("c1"), propose_kind("d", DirectiveKind::Decision, DirectiveScope::space_root(), None)));
    assert_eq!(record_of(&doc, &id).lapse_basis, Some(LapseBasis::Default { anchor: NOW }));
    // David approves on the old peer and picks 30 days.
    let approved_at = NOW + HOUR;
    let chosen = approved_at + 30 * DAY;
    old_peer_approve(&mut doc, &id, approved_at, chosen);

    let report = doc.reconcile_directive_lapses(SPACE, approved_at).unwrap();
    assert!(report.restamped.is_empty(), "{report:?}");
    assert_eq!(record_of(&doc, &id).lapse_basis, Some(LapseBasis::Explicit));
    assert_eq!(view_at(&doc, &id, approved_at).expires_when, Some(DirectiveExpiry::At { at: chosen }));
    // A lifetime change leaves David's date, and the reconcile settles.
    apply(&mut doc, set_lifetime(DirectiveLifetimeLevel::Space, None, Some(3 * DAY), "s3")).unwrap();
    assert_eq!(view_at(&doc, &id, approved_at).expires_when, Some(DirectiveExpiry::At { at: chosen }));
    assert!(!doc.reconcile_directive_lapses(SPACE, approved_at).unwrap().wrote());
}

#[test]
fn lifetime_keeps_a_pre_t15_date_even_when_the_setting_changes_first() {
    // The old peer's write lands, then a setting change runs before any
    // reconcile: the change must not re-date it either.
    let mut doc = doc_with_spaces("dev-a");
    with_pre_t15_peer(&mut doc);
    let w = item(&mut doc, "op-w", None);
    assign(&mut doc, "as-1", "c1", &w);
    let id = directive_id(apply_as(&mut doc, &agent("c1"), propose_kind("d", DirectiveKind::Decision, DirectiveScope::space_root(), None)));
    let chosen = NOW + HOUR + 30 * DAY;
    old_peer_approve(&mut doc, &id, NOW + HOUR, chosen);
    apply(&mut doc, set_lifetime(DirectiveLifetimeLevel::Space, None, Some(3 * DAY), "s3")).unwrap();
    assert_eq!(record_of(&doc, &id).lapse_basis, Some(LapseBasis::Explicit));
    assert_eq!(view_at(&doc, &id, NOW).expires_when, Some(DirectiveExpiry::At { at: chosen }));
}

#[test]
fn lifetime_reads_a_pre_t15_default_approval_as_on_the_lifetime() {
    // The old peer approves without a date (it stores approval + 7 d): the
    // row stays on the lifetime, anchored at the approval.
    let mut doc = doc_with_spaces("dev-a");
    with_pre_t15_peer(&mut doc);
    apply(&mut doc, set_lifetime(DirectiveLifetimeLevel::Space, None, Some(14 * DAY), "s")).unwrap();
    let w = item(&mut doc, "op-w", None);
    assign(&mut doc, "as-1", "c1", &w);
    let id = directive_id(apply_as(&mut doc, &agent("c1"), propose_kind("d", DirectiveKind::Decision, DirectiveScope::space_root(), None)));
    let approved_at = NOW + HOUR;
    old_peer_approve(&mut doc, &id, approved_at, approved_at + 7 * DAY);
    doc.reconcile_directive_lapses(SPACE, approved_at).unwrap();
    assert_eq!(record_of(&doc, &id).lapse_basis, Some(LapseBasis::Default { anchor: approved_at }));
    assert_eq!(view_at(&doc, &id, approved_at).expires_when, Some(DirectiveExpiry::At { at: approved_at + 14 * DAY }));
}

#[test]
fn lifetime_dates_on_the_creation_default_are_stored_so_pre_t15_readers_agree() {
    // 5 days, approved 2 days after creation: approval + 5 d is creation +
    // 7 d, which a reader without lapseBasis reads as approval + 7 d. It is
    // stored 1 ms earlier, and the reconcile leaves it there.
    let mut doc = doc_with_spaces("dev-a");
    apply(&mut doc, set_lifetime(DirectiveLifetimeLevel::Space, None, Some(5 * DAY), "s")).unwrap();
    let w = item(&mut doc, "op-w", None);
    assign(&mut doc, "as-1", "c1", &w);
    let id = directive_id(apply_as(&mut doc, &agent("c1"), propose_kind("d", DirectiveKind::Decision, DirectiveScope::space_root(), None)));
    let approved_at = NOW + 2 * DAY;
    user_at(&mut doc, review("rv", vec![decide(&id, DirectiveDecisionAction::Approve)], None), approved_at).unwrap();
    let stored = NOW + 7 * DAY - 1;
    assert_eq!(record_of(&doc, &id).expires_when, Some(DirectiveExpiry::At { at: stored }));
    let mut pre_t15 = record_of(&doc, &id);
    pre_t15.lapse_basis = None;
    assert_eq!(mast_proto::directives::effective_expiry(&pre_t15), Some(DirectiveExpiry::At { at: stored }));
    assert!(!doc.reconcile_directive_lapses(SPACE, approved_at).unwrap().wrote());
    // David's explicit date on the creation default is kept the same way.
    let other = directive_id(apply_as(&mut doc, &agent("c1"), propose_kind("e", DirectiveKind::Decision, DirectiveScope::space_root(), None)));
    let mut pick = decide(&other, DirectiveDecisionAction::Approve);
    pick.expires_at = Some(NOW + 7 * DAY);
    user_at(&mut doc, review("rv2", vec![pick], None), approved_at).unwrap();
    assert_eq!(record_of(&doc, &other).lapse_basis, Some(LapseBasis::Explicit));
    assert_eq!(view_at(&doc, &other, approved_at).expires_when, Some(DirectiveExpiry::At { at: stored }));
}
