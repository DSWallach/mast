//! Directive ledger registry tests: creation, numbering and replay; the
//! user-only review rule (agents, admin agents and the system are refused);
//! source claims; provisional supersession; concurrent approve and reject
//! across two replicas; cycle refusal; accept-all scopes; expiry; copies;
//! set revisions; the agent scope rule; superseding instruction proposals.

use std::collections::HashMap;

use mast_proto::directives::{
    DirectiveAcceptScope, DirectiveDecision, DirectiveDecisionAction, DirectiveScope,
    DirectiveStatus, text_hash,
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
use crate::registry::tests::{chat, server_round, space};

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
        kind: DirectiveKind::Rule,
        topic: "cargo.slots".into(),
        text: text.into(),
        source,
        supersedes: supersedes.iter().map(|s| (*s).to_owned()).collect(),
        expires_when: None,
        rationale: None,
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
    DirectiveDecision { directive_id: id.into(), action, text: None, supersedes: None, reason: None }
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
    assert_eq!(status(&doc, &id), DirectiveStatus::Proposed);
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
    assert_eq!(status(&doc, &id), DirectiveStatus::Proposed, "nothing changed");
    apply(&mut doc, review("rv-user", vec![decide(&id, DirectiveDecisionAction::Approve)], None)).unwrap();
    assert_eq!(status(&doc, &id), DirectiveStatus::Active);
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
    assert!(new.provisional);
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
    assert_eq!(status(&doc, &d3), DirectiveStatus::Proposed);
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
    assert_eq!(status(&doc, &agent_only), DirectiveStatus::Proposed);
    assert!(!view(&doc, &cited_one).provisional);
    apply(&mut doc, review("acc-a", vec![], Some(DirectiveAcceptScope::All))).unwrap();
    assert_eq!(status(&doc, &agent_only), DirectiveStatus::Active);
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

    const DAY: i64 = 24 * 60 * 60 * 1000;

    fn revision(doc: &mut RegistryDoc, op: &str, work_item: &str, base: Option<&str>, directives: bool) -> String {
        apply(
            doc,
            WorkOutlineMutation::CreateInstructionRevision(CreateInstructionRevisionParams {
                work_item_id: work_item.into(),
                operation_id: op.into(),
                role: None,
                base_revision_id: base.map(str::to_owned),
                directives,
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
        assert_eq!(doc.directive_refresh("c1", NOW), DirectiveRefresh::NotNeeded);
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
        assert!(section.block.contains(&format!("{} [rule \u{b7} cargo.slots] Desktop slots", view(&doc, &new).label)));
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
        assert_eq!(doc.directive_refresh("c1", NOW), DirectiveRefresh::NotNeeded);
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
            doc.directive_refresh("c1", NOW)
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
        assert_eq!(doc.directive_refresh("c1", NOW), DirectiveRefresh::NotNeeded);
    }

    #[test]
    fn a_chat_on_a_version_1_revision_is_refreshed_once_the_project_has_directives() {
        let mut doc = doc_with_spaces("dev-a");
        let work = started(&mut doc);
        let plain = revision(&mut doc, "r1", &work, None, false);
        select(&mut doc, "s1", "c1", &plain);
        assert_eq!(doc.directive_refresh("c1", NOW), DirectiveRefresh::NotNeeded);
        directive_id(apply(&mut doc, propose("d1", "Item page uses option A", &[], None)));
        let DirectiveRefresh::Needed { from_delivery_key, to_delivery_key, .. } = doc.directive_refresh("c1", NOW) else {
            panic!("a directive now applies");
        };
        assert_eq!((from_delivery_key, to_delivery_key.is_some()), (None, true));
    }

    #[test]
    fn a_chat_with_no_selected_revision_is_never_refreshed() {
        let mut doc = doc_with_spaces("dev-a");
        started(&mut doc);
        directive_id(apply(&mut doc, propose("d1", "Item page uses option A", &[], None)));
        assert_eq!(doc.directive_refresh("c1", NOW), DirectiveRefresh::NotNeeded);
    }

    #[test]
    fn a_proposal_appearing_or_expiring_never_refreshes_a_chat() {
        let mut doc = doc_with_spaces("dev-a");
        let work = started(&mut doc);
        directive_id(apply(&mut doc, propose("d1", "Item page uses option A", &[], None)));
        let rev = revision(&mut doc, "r1", &work, None, true);
        select(&mut doc, "s1", "c1", &rev);
        // An agent's own proposal: not in force, so not part of the key.
        let agent_source = Some(DirectiveSource::Agent { chat_id: "c1".into() });
        let proposal = apply_as(&mut doc, &agent("c1"), propose("p1", "Heavy builds on the laptop only", &[], agent_source));
        assert!(proposal.is_ok(), "{proposal:?}");
        assert_eq!(doc.directive_refresh("c1", NOW), DirectiveRefresh::NotNeeded);
        // Seven days later it reads as rejected (unreviewed): still nothing.
        assert_eq!(doc.directive_refresh("c1", NOW + 8 * DAY), DirectiveRefresh::NotNeeded);
    }

    #[test]
    fn a_retirement_refreshes_the_chat() {
        let mut doc = doc_with_spaces("dev-a");
        let work = started(&mut doc);
        let old = directive_id(apply(&mut doc, propose("d-old", "One job per slot a/b/c, cap 3 total.", &[], None)));
        let rev = revision(&mut doc, "r1", &work, None, true);
        select(&mut doc, "s1", "c1", &rev);
        directive_id(apply(&mut doc, propose("d-new", "Desktop slots a\u{2013}f.", &[old.as_str()], None)));
        assert!(matches!(doc.directive_refresh("c1", NOW), DirectiveRefresh::Needed { .. }));
    }
}
