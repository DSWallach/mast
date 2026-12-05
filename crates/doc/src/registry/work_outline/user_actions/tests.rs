//! Milestone 4 registry tests: user action requests (create, dedupe,
//! resolve, history, retries, effective status, completion gate, rollups,
//! missing origin Chats, convergence), instruction proposals (approve,
//! reject, concurrent review, provenance, budgets), Space deletion and the
//! sweep, and the agent authorization matrix.

use std::collections::HashMap;

use mast_proto::work_outline::{
    ArchiveWorkItemInstructionParams, ArchiveWorkItemParams, AssignChatToWorkItemParams,
    CreateInstructionRevisionParams, CreateWorkItemExternalReferenceParams,
    CreateWorkItemInstructionParams, CreateWorkItemParams, InstructionPlacement,
    MoveWorkItemParams, RemoveChatFromWorkItemParams, RepairWorkOutlineParams,
    RestoreWorkItemParams, UpdateWorkItemInstructionParams, UpdateWorkItemParams, WorkItemChanges,
    WorkItemEffectiveStatus,
};
use mast_proto::work_outline_execution::{ConfigureExecutionParams, ExecutionScope};
use mast_proto::work_outline_user_actions::{
    InstructionProposalOrigin, UserActionRequestOrigin, user_action_limits,
};
use sha2::{Digest, Sha256};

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

fn space_chat(id: &str, space_id: Option<&str>) -> mast_proto::Chat {
    let mut chat = chat(id, "dev-a");
    chat.space_id = space_id.map(str::to_owned);
    chat.parent_chat_id = None;
    chat
}

/// Spaces, Chats `c1` / `c2` in `SPACE`, `other` in `OTHER_SPACE`.
fn doc_with_spaces(device: &str) -> RegistryDoc {
    let mut doc = RegistryDoc::new(device);
    doc.upsert_space(&space(SPACE, device, "/tmp/one")).unwrap();
    doc.upsert_space(&space(OTHER_SPACE, device, "/tmp/two"))
        .unwrap();
    for (id, space_id) in [("c1", SPACE), ("c2", SPACE), ("other", OTHER_SPACE)] {
        doc.upsert_chat(&space_chat(id, Some(space_id))).unwrap();
    }
    doc
}

fn apply_as(
    doc: &mut RegistryDoc,
    actor: &WorkOutlineActor,
    mutation: WorkOutlineMutation,
) -> Outcome<WorkOutlineMutateReply> {
    doc.apply_work_outline_mutation(&mutation, actor, NOW)
}

fn apply(doc: &mut RegistryDoc, mutation: WorkOutlineMutation) -> Outcome<WorkOutlineMutateReply> {
    let device = doc.device_id().to_owned();
    apply_as(doc, &user(&device), mutation)
}

fn create_item_params(op: &str, space_id: &str, parent: Option<&str>) -> WorkOutlineMutation {
    WorkOutlineMutation::CreateWorkItem(CreateWorkItemParams {
        space_id: space_id.into(),
        parent_work_item_id: parent.map(str::to_owned),
        placement: WorkOutlinePlacement::Last,
        title: format!("Item {op}"),
        description: None,
        status: None,
        operation_id: op.into(),
    })
}

fn item_in(doc: &mut RegistryDoc, space_id: &str, op: &str, parent: Option<&str>) -> String {
    apply(doc, create_item_params(op, space_id, parent))
        .unwrap()
        .work_item_id
        .unwrap()
}

fn item(doc: &mut RegistryDoc, op: &str, parent: Option<&str>) -> String {
    item_in(doc, SPACE, op, parent)
}

fn assign(doc: &mut RegistryDoc, op: &str, chat_id: &str, work_item: &str) {
    apply(doc, assign_params(op, chat_id, work_item)).unwrap();
}

fn assign_params(op: &str, chat_id: &str, work_item: &str) -> WorkOutlineMutation {
    WorkOutlineMutation::AssignChatToWorkItem(AssignChatToWorkItemParams {
        chat_id: chat_id.into(),
        work_item_id: work_item.into(),
        operation_id: op.into(),
    })
}

#[test]
fn catalog_task_specs_follow_live_assignments_and_require_user_writes() {
    let mut doc = doc_with_spaces("dev-a");
    let first = item(&mut doc, "spec-first", None);
    let second = item(&mut doc, "spec-second", None);
    assign(&mut doc, "spec-assignment", "c1", &first);
    assert!(doc.chat_task_spec("c1", SPACE).is_none());

    let spec = mast_proto::WorkItemTaskSpec {
        required_report: true,
        ..Default::default()
    };
    let patch = |op: &str, task_spec| WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
        work_item_id: first.clone(),
        operation_id: op.into(),
        changes: WorkItemChanges { task_spec, ..Default::default() },
    });
    assert!(apply_as(&mut doc, &agent("c1"), patch("agent-spec", FieldPatch::Set(spec.clone()))).is_err());
    apply(&mut doc, patch("user-spec", FieldPatch::Set(spec.clone()))).unwrap();
    assert_eq!(doc.chat_task_spec("c1", SPACE), Some(spec));
    assert!(doc.chat_task_spec("c1", OTHER_SPACE).is_none());

    assign(&mut doc, "spec-reassignment", "c1", &second);
    assert!(doc.chat_task_spec("c1", SPACE).is_none());
    assign(&mut doc, "spec-return", "c1", &first);
    apply(&mut doc, patch("clear-spec", FieldPatch::Clear)).unwrap();
    assert!(doc.chat_task_spec("c1", SPACE).is_none());
}

fn request_params(
    op: &str,
    work_item: &str,
    chat_id: &str,
    dedupe: Option<&str>,
) -> WorkOutlineMutation {
    WorkOutlineMutation::CreateUserActionRequest(CreateUserActionRequestParams {
        options: Vec::new(),
        links: Vec::new(),
        facts: Vec::new(),
        kind: None,
        priority: None,
        work_item_id: work_item.into(),
        origin: UserActionRequestOrigin {
            kind: Default::default(),
            chat_id: chat_id.into(),
            message_id: Some("m-1".into()),
            tool_call_id: Some("t-1".into()),
        },
        text: "Approve the migration?".into(),
        info: Some("It drops a column".into()),
        dedupe_key: dedupe.map(str::to_owned),
        operation_id: op.into(),
    })
}

fn request(doc: &mut RegistryDoc, op: &str, work_item: &str, dedupe: Option<&str>) -> String {
    apply(doc, request_params(op, work_item, "c1", dedupe))
        .unwrap()
        .user_action_request_id
        .unwrap()
}

fn resolve_params(op: &str, id: &str, note: Option<&str>) -> WorkOutlineMutation {
    WorkOutlineMutation::ResolveUserActionRequest(ResolveUserActionRequestParams {
        outcome: None,
        values: None,
        via: None,
        user_action_request_id: id.into(),
        note: note.map(str::to_owned),
        answer: None,
        operation_id: op.into(),
    })
}

fn status_params(
    op: &str,
    work_item: &str,
    status: WorkItemStatus,
    resolve: bool,
) -> WorkOutlineMutation {
    WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
        work_item_id: work_item.into(),
        changes: WorkItemChanges {
            status: Some(status),
            resolve_open_requests: resolve,
            ..Default::default()
        },
        operation_id: op.into(),
    })
}

#[test]
fn merged_pr_completion_only_resolves_its_own_request() {
    let mut doc = doc_with_spaces("dev-a");
    let item_id = item(&mut doc, "completion-item", None);
    let actor = WorkOutlineActor { kind: WorkOutlineActorKind::System, device_id: "dev-a".into(), chat_id: None, message_id: None };
    let request_id = apply_as(&mut doc, &actor, WorkOutlineMutation::CreateUserActionRequest(CreateUserActionRequestParams {
        options: vec![], links: vec![], facts: vec![], kind: Some(UserActionKind::Approve), priority: None,
        work_item_id: item_id.clone(), origin: UserActionRequestOrigin { kind: UserActionOriginKind::System, ..Default::default() },
        text: "Mark done?".into(), info: None, dedupe_key: Some("merged-pr-completion:acme/repo#1".into()), operation_id: "merged-request".into(),
    })).unwrap().user_action_request_id.unwrap();
    let other = request(&mut doc, "other-request", &item_id, None);
    let complete = || WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
        work_item_id: item_id.clone(), changes: WorkItemChanges { status: Some(WorkItemStatus::Completed), completion_request_id: Some(request_id.clone()), ..Default::default() }, operation_id: "complete-merged".into(),
    });
    assert!(apply(&mut doc, complete()).is_err());
    apply(&mut doc, resolve_params("resolve-other", &other, None)).unwrap();
    apply(&mut doc, complete()).unwrap();
    let snapshot = doc.work_outline_snapshot(SPACE, true);
    assert_eq!(snapshot.item(&item_id).unwrap().status, WorkItemStatus::Completed);
    assert!(!snapshot.user_action_request(&request_id).unwrap().is_open());
}

fn propose_params(
    op: &str,
    target: InstructionProposalTarget,
    chat_id: Option<&str>,
) -> WorkOutlineMutation {
    WorkOutlineMutation::ProposeWorkItemInstruction(ProposeWorkItemInstructionParams {
        space_id: None,
        target,
        origin: InstructionProposalOrigin {
            chat_id: chat_id.map(str::to_owned),
            message_id: Some("m-9".into()),
            tool_call_id: None,
        },
        text: "Always run the linter before committing".into(),
        action: ProposalAction::Add,
        instruction_id: None,
        rationale: None,
        supersedes_proposal_id: None,
        operation_id: op.into(),
    })
}

fn modify_params(
    op: &str,
    action: ProposalAction,
    instruction_id: &str,
    text: &str,
) -> WorkOutlineMutation {
    WorkOutlineMutation::ProposeWorkItemInstruction(ProposeWorkItemInstructionParams {
        space_id: None,
        target: InstructionProposalTarget::default(),
        origin: InstructionProposalOrigin::default(),
        text: text.into(),
        action,
        instruction_id: Some(instruction_id.into()),
        rationale: Some("clearer".into()),
        supersedes_proposal_id: None,
        operation_id: op.into(),
    })
}

fn approve_stale_params(op: &str, proposal: &str, text: &str) -> WorkOutlineMutation {
    WorkOutlineMutation::ApproveWorkItemInstructionProposal(
        ApproveWorkItemInstructionProposalParams {
            proposal_id: proposal.into(),
            approved_text: text.into(),
            placement: None,
            allow_stale: true,
            project_only: false,
            operation_id: op.into(),
        },
    )
}

fn instruct_in(doc: &mut RegistryDoc, op: &str, work_item: &str, text: &str) -> String {
    apply(
        doc,
        WorkOutlineMutation::CreateWorkItemInstruction(CreateWorkItemInstructionParams {
            space_id: SPACE.into(),
            scope: InstructionScope::WorkItem {
                work_item_id: work_item.into(),
            },
            text: text.into(),
            placement: None,
            source: None,
            operation_id: op.into(),
        }),
    )
    .unwrap()
    .instruction_id
    .unwrap()
}

fn approve_params(op: &str, proposal: &str, text: &str) -> WorkOutlineMutation {
    WorkOutlineMutation::ApproveWorkItemInstructionProposal(
        ApproveWorkItemInstructionProposalParams {
            proposal_id: proposal.into(),
            approved_text: text.into(),
            placement: None,
            allow_stale: false,
            project_only: false,
            operation_id: op.into(),
        },
    )
}

fn reject_params(op: &str, proposal: &str) -> WorkOutlineMutation {
    WorkOutlineMutation::RejectWorkItemInstructionProposal(
        RejectWorkItemInstructionProposalParams {
            proposal_id: proposal.into(),
            reason: Some("too broad".into()),
            operation_id: op.into(),
        },
    )
}

fn snap(doc: &RegistryDoc) -> WorkOutlineSnapshot {
    doc.work_outline_snapshot(SPACE, true)
}

fn pending_ops(doc: &RegistryDoc) -> usize {
    doc.pending.iter().map(|b| b.ops.len()).sum()
}

// ── requests ────────────────────────────────────────────────────────────────

#[test]
fn request_links_and_facts_round_trip_and_legacy_row() {
    use mast_proto::{RequestFact, RequestLink, RequestLinkTarget};
    let mut doc = doc_with_spaces("dev-a");
    let item_id = item(&mut doc, "links-item", None);
    let mut mutation = request_params("links-request", &item_id, "c1", None);
    let link = RequestLink {
        label: "Plan".into(),
        target: RequestLinkTarget::Artifact {
            id: "artifact".into(),
        },
    };
    let fact = RequestFact {
        label: "Status".into(),
        value: "Ready".into(),
    };
    let option = mast_proto::work_outline_user_actions::RequestOption {
        id: "a".into(),
        label: "Option A".into(),
        detail: Some("Details".into()),
        recommended: true,
    };
    if let WorkOutlineMutation::CreateUserActionRequest(ref mut params) = mutation {
        params.links = vec![link.clone()];
        params.facts = vec![fact.clone()];
        params.options = vec![option.clone()];
    }
    let id = apply(&mut doc, mutation)
        .unwrap()
        .user_action_request_id
        .unwrap();
    let mut row = doc.overlay_row(KIND_USER_ACTION_REQUESTS, &id).unwrap();
    let decoded = decode_request(&row).unwrap().view;
    assert_eq!(decoded.links, vec![link]);
    assert_eq!(decoded.facts, vec![fact]);
    assert_eq!(decoded.options, vec![option]);
    row.fields.remove("links");
    row.fields.remove("facts");
    row.fields.remove("options");
    let legacy = decode_request(&row).unwrap().view;
    assert!(legacy.links.is_empty());
    assert!(legacy.facts.is_empty());
    assert!(legacy.options.is_empty());
}

#[test]
fn request_kind_round_trip_and_legacy_row() {
    use mast_proto::work_outline_user_actions::{UserActionKind, UserActionPriority};
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "kind-item", None);
    let mut mutation = request_params("kind-request", &w, "c1", None);
    if let WorkOutlineMutation::CreateUserActionRequest(ref mut p) = mutation {
        p.kind = Some(UserActionKind::Handoff);
        p.priority = Some(UserActionPriority::Fyi);
    }
    let id = apply(&mut doc, mutation)
        .unwrap()
        .user_action_request_id
        .unwrap();
    let mut row = doc.overlay_row(KIND_USER_ACTION_REQUESTS, &id).unwrap();
    let decoded = decode_request(&row).unwrap().view;
    assert_eq!(decoded.effective_kind(), UserActionKind::Handoff);
    assert_eq!(decoded.priority, Some(UserActionPriority::Fyi));
    row.fields.remove("kind");
    row.fields.remove("priority");
    row.fields
        .insert("text".into(), json!("Ready to merge: feature"));
    let legacy = decode_request(&row).unwrap().view;
    assert_eq!(legacy.kind, Some(UserActionKind::Handoff));
    assert_eq!(legacy.effective_kind(), UserActionKind::Handoff);
    assert_eq!(legacy.priority, None);
}

#[test]
fn request_create_dedupe_resolve_and_history() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    let first = request(&mut doc, "op-r1", &w, Some("migration"));
    assert_eq!(first, derive_id("op-r1", roles::REQUEST));
    let duplicate = request(&mut doc, "op-r2", &w, Some("migration"));
    let unrelated = request(&mut doc, "op-r3", &w, None);

    let s = snap(&doc);
    let view = s.user_action_request(&first).unwrap();
    assert_eq!(view.space_id, SPACE);
    assert_eq!(view.work_item_id, w);
    assert_eq!(view.chat_id, "c1");
    assert_eq!(view.message_id.as_deref(), Some("m-1"));
    assert_eq!(view.tool_call_id.as_deref(), Some("t-1"));
    assert_eq!(view.info.as_deref(), Some("It drops a column"));
    assert_eq!(view.created_at, NOW);
    assert_eq!(
        view.created_by.as_ref().unwrap().kind,
        WorkOutlineActorKind::User
    );
    assert!(view.is_unresolved() && view.origin_chat_available);
    assert!(s.user_action_request(&duplicate).unwrap().deduped);
    assert!(!s.user_action_request(&unrelated).unwrap().deduped);
    let item_view = s.item(&w).unwrap();
    assert_eq!(
        item_view.rollup.unresolved_user_action_count, 2,
        "deduped not counted"
    );
    assert_eq!(
        item_view.effective_status,
        WorkItemEffectiveStatus::UserActionRequired
    );

    // Resolving the duplicate resolves the whole dedupe group in one batch.
    let before = doc.pending_len();
    apply(
        &mut doc,
        resolve_params("op-x1", &duplicate, Some("Approved")),
    )
    .unwrap();
    assert_eq!(doc.pending_len(), before + 1);
    let s = snap(&doc);
    for id in [&first, &duplicate] {
        let view = s.user_action_request(id).unwrap();
        assert_eq!(view.state, UserActionRequestState::Resolved);
        let resolution = view.resolution.as_ref().unwrap();
        assert_eq!(resolution.note.as_deref(), Some("Approved"));
        assert_eq!(resolution.at, NOW);
        assert_eq!(resolution.by.kind, WorkOutlineActorKind::User);
        assert!(!view.deduped);
    }
    assert_eq!(s.item(&w).unwrap().rollup.unresolved_user_action_count, 1);

    // Monotone: resolving again writes nothing; history keeps the first note.
    let before = pending_ops(&doc);
    apply(&mut doc, resolve_params("op-x2", &first, Some("again"))).unwrap();
    assert_eq!(pending_ops(&doc), before);
    assert_eq!(
        snap(&doc)
            .user_action_request(&first)
            .unwrap()
            .resolution
            .as_ref()
            .unwrap()
            .note
            .as_deref(),
        Some("Approved")
    );

    // A new request with the same key after resolution is a fresh request.
    let again = request(&mut doc, "op-r4", &w, Some("migration"));
    assert!(
        snap(&doc)
            .user_action_request(&again)
            .unwrap()
            .is_unresolved()
    );
}

#[test]
fn request_retries_never_duplicate() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    let id = request(&mut doc, "op-r", &w, None);
    let before = pending_ops(&doc);
    assert_eq!(request(&mut doc, "op-r", &w, None), id);
    assert_eq!(pending_ops(&doc), before, "replay writes nothing");
    let conflict = apply(&mut doc, request_params("op-r", &w, "c2", None)).unwrap_err();
    assert_eq!(conflict.code, WorkOutlineErrorCode::OperationConflict);
    assert_eq!(snap(&doc).user_action_requests.len(), 1);
    // A tombstoned request is never revived.
    doc.delete_row_ops(&[(KIND_USER_ACTION_REQUESTS, id.as_str())]);
    let gone = apply(&mut doc, request_params("op-r", &w, "c1", None)).unwrap_err();
    assert_eq!(gone.code, WorkOutlineErrorCode::NotFound);
}

#[test]
fn request_validation() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    let code = |doc: &mut RegistryDoc, m| apply(doc, m).unwrap_err().code;
    assert_eq!(
        code(&mut doc, request_params("a", "missing", "c1", None)),
        WorkOutlineErrorCode::NotFound
    );
    assert_eq!(
        code(&mut doc, request_params("b", &w, "nope", None)),
        WorkOutlineErrorCode::NotFound
    );
    assert_eq!(
        code(&mut doc, request_params("c", &w, "other", None)),
        WorkOutlineErrorCode::CrossSpace
    );
    doc.upsert_chat(&space_chat("np", None)).unwrap();
    assert_eq!(
        code(&mut doc, request_params("d", &w, "np", None)),
        WorkOutlineErrorCode::Projectless
    );
    let WorkOutlineMutation::CreateUserActionRequest(mut long) =
        request_params("e", &w, "c1", None)
    else {
        unreachable!()
    };
    long.text = "x".repeat(user_action_limits::MAX_REQUEST_TEXT_CHARS + 1);
    assert_eq!(
        code(&mut doc, WorkOutlineMutation::CreateUserActionRequest(long)),
        WorkOutlineErrorCode::LimitExceeded
    );
    apply(
        &mut doc,
        WorkOutlineMutation::ArchiveWorkItem(ArchiveWorkItemParams {
            work_item_id: w.clone(),
            descendant_archive_policy: DescendantArchivePolicy::ArchiveDescendants,
            operation_id: "arch".into(),
        }),
    )
    .unwrap();
    assert_eq!(
        code(&mut doc, request_params("f", &w, "c1", None)),
        WorkOutlineErrorCode::Archived
    );
}

#[test]
fn effective_status_reveals_the_unchanged_base_status() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    apply(
        &mut doc,
        status_params("s1", &w, WorkItemStatus::Active, false),
    )
    .unwrap();
    let r1 = request(&mut doc, "op-r1", &w, None);
    let r2 = request(&mut doc, "op-r2", &w, None);
    let s = snap(&doc);
    let view = s.item(&w).unwrap();
    assert_eq!(view.status, WorkItemStatus::Active, "base status unchanged");
    assert_eq!(
        view.effective_status,
        WorkItemEffectiveStatus::UserActionRequired
    );
    assert_eq!(view.rollup.active_count, 1, "stored status still counted");
    apply(&mut doc, resolve_params("x1", &r1, None)).unwrap();
    assert_eq!(
        snap(&doc).item(&w).unwrap().effective_status,
        WorkItemEffectiveStatus::UserActionRequired
    );
    apply(&mut doc, resolve_params("x2", &r2, None)).unwrap();
    let s = snap(&doc);
    let view = s.item(&w).unwrap();
    assert_eq!(view.effective_status, WorkItemEffectiveStatus::Active);
    assert_eq!(view.rollup.unresolved_user_action_count, 0);
    assert_eq!(view.rollup.user_action_required_count, 0);
}

#[test]
fn completing_with_open_requests_errors_or_resolves_every_one_explicitly() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    let r1 = request(&mut doc, "op-r1", &w, Some("k"));
    let r2 = request(&mut doc, "op-r2", &w, Some("k"));
    let r3 = request(&mut doc, "op-r3", &w, None);
    let before = pending_ops(&doc);
    let error = apply(
        &mut doc,
        status_params("s1", &w, WorkItemStatus::Completed, false),
    )
    .unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::OpenUserActionRequests);
    assert_eq!(
        error.open_request_count(),
        Some(2),
        "deduped duplicate not counted"
    );
    assert_eq!(pending_ops(&doc), before, "nothing written");
    assert_eq!(snap(&doc).item(&w).unwrap().status, WorkItemStatus::Pending);

    // Other statuses are not gated.
    apply(
        &mut doc,
        status_params("s2", &w, WorkItemStatus::Active, false),
    )
    .unwrap();

    let batches = doc.pending_len();
    apply(
        &mut doc,
        status_params("s3", &w, WorkItemStatus::Completed, true),
    )
    .unwrap();
    assert_eq!(
        doc.pending_len(),
        batches + 1,
        "status + resolutions in one batch"
    );
    let s = snap(&doc);
    let view = s.item(&w).unwrap();
    assert_eq!(view.status, WorkItemStatus::Completed);
    assert_eq!(view.effective_status, WorkItemEffectiveStatus::Completed);
    for id in [&r1, &r2, &r3] {
        let request = s.user_action_request(id).unwrap();
        assert_eq!(request.state, UserActionRequestState::Resolved);
        assert_eq!(
            request.resolution.as_ref().unwrap().note.as_deref(),
            Some(COMPLETION_RESOLUTION_NOTE)
        );
    }
    // A completed item with a new request shows it; re-completing resolves it.
    let r4 = request(&mut doc, "op-r4", &w, None);
    assert_eq!(
        snap(&doc).item(&w).unwrap().effective_status,
        WorkItemEffectiveStatus::UserActionRequired
    );
    assert_eq!(
        apply(
            &mut doc,
            status_params("s4", &w, WorkItemStatus::Completed, false)
        )
        .unwrap_err()
        .code,
        WorkOutlineErrorCode::OpenUserActionRequests
    );
    apply(
        &mut doc,
        status_params("s5", &w, WorkItemStatus::Completed, true),
    )
    .unwrap();
    assert!(!snap(&doc).user_action_request(&r4).unwrap().is_open());
}

#[test]
fn rollups_reach_every_ancestor() {
    let mut doc = doc_with_spaces("dev-a");
    let root = item(&mut doc, "op-root", None);
    let mid = item(&mut doc, "op-mid", Some(&root));
    let leaf = item(&mut doc, "op-leaf", Some(&mid));
    let sibling = item(&mut doc, "op-sib", Some(&root));
    for (op, id) in [("a1", &mid), ("a2", &leaf), ("a3", &sibling)] {
        apply(
            &mut doc,
            status_params(op, id, WorkItemStatus::Active, false),
        )
        .unwrap();
    }
    request(&mut doc, "r1", &leaf, None);
    request(&mut doc, "r2", &leaf, None);
    request(&mut doc, "r3", &sibling, None);
    let s = snap(&doc);
    let rollup = |id: &str| s.item(id).unwrap().rollup.clone();
    assert_eq!(rollup(&leaf).unresolved_user_action_count, 2);
    assert_eq!(rollup(&leaf).user_action_required_count, 1);
    assert_eq!(rollup(&mid).unresolved_user_action_count, 0);
    assert_eq!(rollup(&mid).user_action_required_count, 1);
    assert_eq!(rollup(&mid).subtree_unresolved_user_action_count, 2);
    // "Flagship 3 active · 2 user action required".
    assert_eq!(rollup(&root).active_count, 3);
    assert_eq!(rollup(&root).user_action_required_count, 2);
    assert_eq!(rollup(&root).subtree_unresolved_user_action_count, 3);
    assert_eq!(
        s.item(&root).unwrap().effective_status,
        WorkItemEffectiveStatus::Pending,
        "ancestors keep their own status"
    );
}

#[test]
fn requests_stay_inspectable_when_the_origin_chat_is_archived_or_deleted() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    let r1 = request(&mut doc, "r1", &w, None);
    let r2 = apply(&mut doc, request_params("r2", &w, "c2", None))
        .unwrap()
        .user_action_request_id
        .unwrap();
    doc.set_chat_archived("c1", true).unwrap();
    doc.delete_chat("c2").unwrap();
    let s = snap(&doc);
    for id in [&r1, &r2] {
        let view = s.user_action_request(id).unwrap();
        assert!(!view.origin_chat_available);
        assert!(view.is_unresolved(), "still counts");
    }
    assert_eq!(s.user_action_request(&r2).unwrap().chat_id, "c2");
    // Resolvable without its Chat.
    apply(&mut doc, resolve_params("x", &r2, None)).unwrap();
    assert!(!snap(&doc).user_action_request(&r2).unwrap().is_open());
}

#[test]
fn snapshot_bounds_resolved_history_but_lists_every_open_request() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    let total = user_action_limits::MAX_RECENT_RESOLVED_REQUESTS + 5;
    for i in 0..total {
        let id = request(&mut doc, &format!("r{i}"), &w, None);
        doc.apply_work_outline_mutation(
            &resolve_params(&format!("x{i}"), &id, None),
            &user("dev-a"),
            NOW + i as i64,
        )
        .unwrap();
    }
    for i in 0..3 {
        request(&mut doc, &format!("open{i}"), &w, None);
    }
    let s = snap(&doc);
    let open = s
        .user_action_requests
        .iter()
        .filter(|r| r.is_open())
        .count();
    let resolved = s.user_action_requests.len() - open;
    assert_eq!(open, 3);
    assert_eq!(resolved, user_action_limits::MAX_RECENT_RESOLVED_REQUESTS);
    // The oldest resolutions are the ones dropped.
    assert!(
        s.user_action_request(&derive_id("r0", roles::REQUEST))
            .is_none()
    );
    assert!(
        s.user_action_request(&derive_id(&format!("r{}", total - 1), roles::REQUEST))
            .is_some()
    );
}

// ── two replicas ────────────────────────────────────────────────────────────

fn synced_pair() -> (
    RegistryDoc,
    RegistryDoc,
    HashMap<(String, String), RegistryRow>,
    u64,
    String,
) {
    let mut a = doc_with_spaces("dev-a");
    let mut b = RegistryDoc::new("dev-b");
    let mut server = HashMap::new();
    let mut seq = 0;
    let w = item(&mut a, "op-w", None);
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    (a, b, server, seq, w)
}

#[test]
fn two_replicas_converge_on_requests() {
    let (mut a, mut b, mut server, mut seq, w) = synced_pair();
    // Concurrent duplicates on both devices collapse to one canonical.
    let ra = request(&mut a, "ra", &w, Some("deploy"));
    let rb = request(&mut b, "rb", &w, Some("deploy"));
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    let (sa, sb) = (snap(&a), snap(&b));
    assert_eq!(sa, sb);
    assert_eq!(sa.item(&w).unwrap().rollup.unresolved_user_action_count, 1);
    let deduped: Vec<bool> = [&ra, &rb]
        .iter()
        .map(|id| sa.user_action_request(id).unwrap().deduped)
        .collect();
    assert_eq!(deduped.iter().filter(|d| **d).count(), 1);

    // Concurrent resolutions with different notes converge (resolved on
    // both; one note wins everywhere).
    let rc = request(&mut a, "rc", &w, None);
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    apply(&mut a, resolve_params("xa", &rc, Some("from a"))).unwrap();
    apply(&mut b, resolve_params("xb", &rc, Some("from b"))).unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    let (sa, sb) = (snap(&a), snap(&b));
    assert_eq!(sa, sb);
    assert!(!sa.user_action_request(&rc).unwrap().is_open());

    // Resolve on one device, re-create on the other: never reopened.
    apply(&mut a, resolve_params("xd", &ra, None)).unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    assert_eq!(snap(&a), snap(&b));
    assert!(snap(&b).user_action_requests.iter().all(|r| !r.is_open()));
}

#[test]
fn concurrent_approve_and_reject_converge_to_approved() {
    let (mut a, mut b, mut server, mut seq, w) = synced_pair();
    let p = apply(
        &mut a,
        propose_params("op-p", InstructionProposalTarget::work_item(&w), Some("c1")),
    )
    .unwrap()
    .proposal_id
    .unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    apply(&mut a, approve_params("ap", &p, "Run the linter")).unwrap();
    // B rejects later in HLC order, so its review wins the register.
    b.clock.last_ms = Utc::now().timestamp_millis() + 60_000;
    apply(&mut b, reject_params("rj", &p)).unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    let (sa, sb) = (snap(&a), snap(&b));
    assert_eq!(sa, sb);
    let proposal = sa.instruction_proposal(&p).unwrap();
    assert_eq!(proposal.status, InstructionProposalStatus::Approved);
    let review = proposal.review.as_ref().unwrap();
    assert_eq!(review.state, ProposalReviewState::Approved);
    assert_eq!(
        review.instruction_id.as_deref(),
        Some(derive_id(&p, roles::INSTRUCTION).as_str())
    );
    // The stored register says rejected; the reader still says approved.
    let stored = a
        .overlay_row(KIND_WORK_ITEM_INSTRUCTION_PROPOSALS, &p)
        .unwrap();
    assert_eq!(stored.fields["review"]["state"], json!("rejected"));
}

// ── proposals ───────────────────────────────────────────────────────────────

#[test]
fn approval_creates_a_provenance_linked_instruction_in_one_batch() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    let p = apply(
        &mut doc,
        propose_params("op-p", InstructionProposalTarget::work_item(&w), Some("c1")),
    )
    .unwrap()
    .proposal_id
    .unwrap();
    assert_eq!(p, derive_id("op-p", roles::PROPOSAL));
    let s = snap(&doc);
    let proposal = s.instruction_proposal(&p).unwrap();
    assert_eq!(proposal.status, InstructionProposalStatus::Pending);
    assert_eq!(proposal.target, InstructionProposalTarget::work_item(&w));
    assert_eq!(proposal.source_ref.chat_id.as_deref(), Some("c1"));
    assert!(
        s.instructions.is_empty(),
        "a proposal is not an instruction"
    );

    let batches = doc.pending_len();
    let instruction_id = apply(&mut doc, approve_params("op-a", &p, "Run the linter first"))
        .unwrap()
        .instruction_id
        .unwrap();
    assert_eq!(
        doc.pending_len(),
        batches + 1,
        "instruction + review in one batch"
    );
    assert_eq!(instruction_id, derive_id(&p, roles::INSTRUCTION));
    let s = snap(&doc);
    let instruction = s
        .instructions
        .iter()
        .find(|i| i.id == instruction_id)
        .unwrap();
    assert_eq!(
        instruction.text, "Run the linter first",
        "the reviewed text"
    );
    assert_eq!(instruction.work_item_id.as_deref(), Some(w.as_str()));
    assert_eq!(instruction.source_proposal_id.as_deref(), Some(p.as_str()));
    let source = instruction.source.as_ref().unwrap();
    assert_eq!(source.chat_id.as_deref(), Some("c1"));
    assert_eq!(source.message_id.as_deref(), Some("m-9"));
    let excerpt = "Always run the linter before committing";
    assert_eq!(source.excerpt.as_deref(), Some(excerpt));
    assert_eq!(
        source.content_hash.as_deref(),
        Some(format!("{:x}", Sha256::digest(excerpt.as_bytes())).as_str())
    );
    assert_eq!(s.effective_instructions(&w).entries.len(), 1);
    let proposal = s.instruction_proposal(&p).unwrap();
    assert_eq!(proposal.status, InstructionProposalStatus::Approved);
    assert_eq!(proposal.text, excerpt, "the proposal keeps its own text");

    // Approving again (any operation id) is a no-op returning the same id.
    let before = pending_ops(&doc);
    assert_eq!(
        apply(&mut doc, approve_params("op-a2", &p, "different"))
            .unwrap()
            .instruction_id
            .unwrap(),
        instruction_id
    );
    assert_eq!(pending_ops(&doc), before);
    // Rejecting an approved proposal is refused.
    assert_eq!(
        apply(&mut doc, reject_params("op-r", &p)).unwrap_err().code,
        WorkOutlineErrorCode::Invalid
    );
}

#[test]
fn rejection_is_durable_and_idempotent() {
    let mut doc = doc_with_spaces("dev-a");
    let p = apply(
        &mut doc,
        propose_params("op-p", InstructionProposalTarget::space_root(), Some("c1")),
    )
    .unwrap()
    .proposal_id
    .unwrap();
    assert_eq!(snap(&doc).instruction_proposal(&p).unwrap().space_id, SPACE);
    apply(&mut doc, reject_params("op-r", &p)).unwrap();
    let s = snap(&doc);
    let proposal = s.instruction_proposal(&p).unwrap();
    assert_eq!(proposal.status, InstructionProposalStatus::Rejected);
    assert_eq!(
        proposal.review.as_ref().unwrap().reason.as_deref(),
        Some("too broad")
    );
    let before = pending_ops(&doc);
    apply(&mut doc, reject_params("op-r2", &p)).unwrap();
    assert_eq!(pending_ops(&doc), before);
    // A later approval still wins (the user changed their mind).
    let id = apply(&mut doc, approve_params("op-a", &p, "Prefer small PRs"))
        .unwrap()
        .instruction_id
        .unwrap();
    let s = snap(&doc);
    assert_eq!(
        s.instruction_proposal(&p).unwrap().status,
        InstructionProposalStatus::Approved
    );
    let instruction = s.instructions.iter().find(|i| i.id == id).unwrap();
    assert!(instruction.work_item_id.is_none(), "Space-root instruction");
}

#[test]
fn proposal_validation_and_space_resolution() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    let code = |doc: &mut RegistryDoc, m| apply(doc, m).unwrap_err().code;
    // Space root needs a Space: none from params or origin.
    assert_eq!(
        code(
            &mut doc,
            propose_params("a", InstructionProposalTarget::space_root(), None)
        ),
        WorkOutlineErrorCode::Invalid
    );
    // Origin in another Space than the target.
    assert_eq!(
        code(
            &mut doc,
            propose_params("b", InstructionProposalTarget::work_item(&w), Some("other"))
        ),
        WorkOutlineErrorCode::CrossSpace
    );
    assert_eq!(
        code(
            &mut doc,
            propose_params("c", InstructionProposalTarget::work_item("nope"), None)
        ),
        WorkOutlineErrorCode::NotFound
    );
    let WorkOutlineMutation::ProposeWorkItemInstruction(mut with_space) =
        propose_params("d", InstructionProposalTarget::space_root(), None)
    else {
        unreachable!()
    };
    with_space.space_id = Some(SPACE.into());
    let p = apply(
        &mut doc,
        WorkOutlineMutation::ProposeWorkItemInstruction(with_space.clone()),
    )
    .unwrap()
    .proposal_id
    .unwrap();
    // Replay, conflict.
    assert_eq!(
        apply(
            &mut doc,
            WorkOutlineMutation::ProposeWorkItemInstruction(with_space.clone())
        )
        .unwrap()
        .proposal_id
        .unwrap(),
        p
    );
    with_space.text = "other".into();
    assert_eq!(
        code(
            &mut doc,
            WorkOutlineMutation::ProposeWorkItemInstruction(with_space)
        ),
        WorkOutlineErrorCode::OperationConflict
    );
}

#[test]
fn approval_enforces_instruction_budgets() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    // Fill the effective budget close to the limit with existing instructions.
    for i in 0..2 {
        apply(
            &mut doc,
            WorkOutlineMutation::CreateWorkItemInstruction(CreateWorkItemInstructionParams {
                space_id: SPACE.into(),
                scope: InstructionScope::WorkItem {
                    work_item_id: w.clone(),
                },
                text: "y".repeat(4_000),
                placement: None,
                source: None,
                operation_id: format!("i{i}"),
            }),
        )
        .unwrap();
    }
    let p = apply(
        &mut doc,
        propose_params("op-p", InstructionProposalTarget::work_item(&w), Some("c1")),
    )
    .unwrap()
    .proposal_id
    .unwrap();
    let before = pending_ops(&doc);
    let error = apply(&mut doc, approve_params("op-a", &p, &"z".repeat(1_500))).unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::LimitExceeded);
    assert!(
        error.message.starts_with("Approving this proposal"),
        "{}",
        error.message
    );
    assert_eq!(pending_ops(&doc), before, "nothing written");
    assert_eq!(
        snap(&doc).instruction_proposal(&p).unwrap().status,
        InstructionProposalStatus::Pending
    );
    // A shorter reviewed text fits.
    apply(&mut doc, approve_params("op-a2", &p, "short")).unwrap();
}

#[test]
fn approval_of_an_archived_target_fails_and_placement_is_honored() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "op-w", None);
    let existing = apply(
        &mut doc,
        WorkOutlineMutation::CreateWorkItemInstruction(CreateWorkItemInstructionParams {
            space_id: SPACE.into(),
            scope: InstructionScope::WorkItem {
                work_item_id: w.clone(),
            },
            text: "existing".into(),
            placement: None,
            source: None,
            operation_id: "i1".into(),
        }),
    )
    .unwrap()
    .instruction_id
    .unwrap();
    let p = apply(
        &mut doc,
        propose_params("op-p", InstructionProposalTarget::work_item(&w), Some("c1")),
    )
    .unwrap()
    .proposal_id
    .unwrap();
    let id = apply(
        &mut doc,
        WorkOutlineMutation::ApproveWorkItemInstructionProposal(
            ApproveWorkItemInstructionProposalParams {
                proposal_id: p,
                approved_text: "first".into(),
                placement: Some(InstructionPlacement::First),
                allow_stale: false,
                project_only: false,
                operation_id: "op-a".into(),
            },
        ),
    )
    .unwrap()
    .instruction_id
    .unwrap();
    let entries: Vec<String> = snap(&doc)
        .effective_instructions(&w)
        .entries
        .iter()
        .map(|e| e.instruction_id.clone())
        .collect();
    assert_eq!(entries, vec![id, existing]);

    let p2 = apply(
        &mut doc,
        propose_params(
            "op-p2",
            InstructionProposalTarget::work_item(&w),
            Some("c1"),
        ),
    )
    .unwrap()
    .proposal_id
    .unwrap();
    apply(
        &mut doc,
        WorkOutlineMutation::ArchiveWorkItem(ArchiveWorkItemParams {
            work_item_id: w.clone(),
            descendant_archive_policy: DescendantArchivePolicy::ArchiveDescendants,
            operation_id: "arch".into(),
        }),
    )
    .unwrap();
    assert_eq!(
        apply(&mut doc, approve_params("op-a2", &p2, "x"))
            .unwrap_err()
            .code,
        WorkOutlineErrorCode::Archived
    );
}

// ── Space deletion and the sweep ────────────────────────────────────────────

#[test]
fn space_deletion_and_sweep_cover_requests_and_proposals() {
    let (mut a, mut b, mut server, mut seq, w) = synced_pair();
    let r = request(&mut a, "r", &w, None);
    let p = apply(
        &mut a,
        propose_params("p", InstructionProposalTarget::work_item(&w), Some("c1")),
    )
    .unwrap()
    .proposal_id
    .unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    a.delete_space(SPACE).unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    for doc in [&a, &b] {
        assert_eq!(
            doc.row_state(KIND_USER_ACTION_REQUESTS, &r),
            RowState::Tombstoned
        );
        assert_eq!(
            doc.row_state(KIND_WORK_ITEM_INSTRUCTION_PROPOSALS, &p),
            RowState::Tombstoned
        );
        assert!(!snap(doc).available);
    }

    // A request created concurrently on a device that has not seen the
    // deletion is swept.
    let (mut a, mut b, mut server, mut seq, w) = synced_pair();
    b.upsert_chat(&space_chat("c1", Some(SPACE))).unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    a.delete_space(SPACE).unwrap();
    let late = request(&mut b, "late", &w, None);
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    assert_eq!(
        a.row_state(KIND_USER_ACTION_REQUESTS, &late),
        RowState::Live
    );
    assert!(a.sweep_work_outline_orphans() >= 1);
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    for doc in [&a, &b] {
        assert_eq!(
            doc.row_state(KIND_USER_ACTION_REQUESTS, &late),
            RowState::Tombstoned
        );
    }
}

// ── agent authorization matrix ──────────────────────────────────────────────

struct Fixture {
    doc: RegistryDoc,
    /// Parent of the agent's item.
    parent: String,
    /// The item Chat `c1` is assigned to.
    own: String,
    child: String,
    sibling: String,
    other_space_item: String,
    /// A request raised by `c2` on `sibling`.
    foreign_request: String,
}

fn fixture() -> Fixture {
    let mut doc = doc_with_spaces("dev-a");
    let parent = item(&mut doc, "op-parent", None);
    let own = item(&mut doc, "op-own", Some(&parent));
    let child = item(&mut doc, "op-child", Some(&own));
    let sibling = item(&mut doc, "op-sib", Some(&parent));
    let other_space_item = item_in(&mut doc, OTHER_SPACE, "op-other", None);
    assign(&mut doc, "as1", "c1", &own);
    let foreign_request = apply(&mut doc, request_params("fr", &sibling, "c2", None))
        .unwrap()
        .user_action_request_id
        .unwrap();
    Fixture {
        doc,
        parent,
        own,
        child,
        sibling,
        other_space_item,
        foreign_request,
    }
}

fn as_agent(f: &mut Fixture, mutation: WorkOutlineMutation) -> Outcome<WorkOutlineMutateReply> {
    apply_as(&mut f.doc, &agent("c1"), mutation)
}

fn denied(f: &mut Fixture, mutation: WorkOutlineMutation) {
    let name = mutation.op_name();
    let error = as_agent(f, mutation).unwrap_err();
    assert_eq!(
        error.code,
        WorkOutlineErrorCode::Unauthorized,
        "{name}: {error:?}"
    );
}

#[test]
fn agents_can_update_only_their_own_open_requests() {
    let mut f = fixture();
    let own = f.own.clone();
    let id = request(&mut f.doc, "editable-request", &own, Some("topic"));
    let WorkOutlineMutation::CreateUserActionRequest(mut params) = request_params("edit", &own, "c1", Some("topic")) else { unreachable!() };
    params.text = "Updated question".into();
    let update = |id: String, params: CreateUserActionRequestParams| WorkOutlineMutation::UpdateUserActionRequest(mast_proto::UpdateUserActionRequestParams { user_action_request_id: id, request: params });
    as_agent(&mut f, update(id.clone(), params.clone())).unwrap();
    assert_eq!(f.doc.user_action_request(&id).unwrap().text, "Updated question");
    let foreign = f.foreign_request.clone();
    denied(&mut f, update(foreign, params.clone()));
    params.origin.kind = UserActionOriginKind::System;
    denied(&mut f, update(id.clone(), params.clone()));
    params.origin.kind = UserActionOriginKind::Chat;
    apply(&mut f.doc, resolve_params("resolve-edit", &id, None)).unwrap();
    assert!(as_agent(&mut f, update(id, params)).is_err());
}

#[test]
fn agent_may_create_children_only_under_its_item() {
    let mut f = fixture();
    let (own, child, sibling, parent) = (
        f.own.clone(),
        f.child.clone(),
        f.sibling.clone(),
        f.parent.clone(),
    );
    let id = as_agent(&mut f, create_item_params("ac1", SPACE, Some(&own)))
        .unwrap()
        .work_item_id
        .unwrap();
    let created = snap(&f.doc).item(&id).unwrap().created_by.clone().unwrap();
    assert_eq!(created.kind, WorkOutlineActorKind::Agent);
    assert_eq!(
        created.chat_id.as_deref(),
        Some("c1"),
        "indicates the creating Chat"
    );
    as_agent(&mut f, create_item_params("ac2", SPACE, Some(&child))).unwrap();
    denied(&mut f, create_item_params("ac3", SPACE, Some(&sibling)));
    denied(&mut f, create_item_params("ac4", SPACE, Some(&parent)));
    denied(&mut f, create_item_params("ac5", SPACE, None));
    let other = f.other_space_item.clone();
    denied(&mut f, create_item_params("ac6", OTHER_SPACE, Some(&other)));
}

#[test]
fn agent_may_associate_only_its_own_chat_within_its_space() {
    let mut f = fixture();
    let (own, child, sibling, parent, other) = (
        f.own.clone(),
        f.child.clone(),
        f.sibling.clone(),
        f.parent.clone(),
        f.other_space_item.clone(),
    );
    // Associated: never wider than its current item's subtree.
    denied(&mut f, assign_params("as2", "c1", &sibling));
    denied(&mut f, assign_params("as2p", "c1", &parent));
    as_agent(&mut f, assign_params("as2c", "c1", &child)).unwrap();
    // Now under `child`: `own` is outside the new subtree.
    denied(&mut f, assign_params("as2o", "c1", &own));
    denied(&mut f, assign_params("as3", "c2", &sibling));
    denied(&mut f, assign_params("as4", "c1", &other));
    // Unassociated: any item of its Space.
    apply_as(
        &mut f.doc,
        &agent("c2"),
        assign_params("as5", "c2", &sibling),
    )
    .unwrap();
    denied(
        &mut f,
        WorkOutlineMutation::RemoveChatFromWorkItem(RemoveChatFromWorkItemParams {
            chat_id: "c1".into(),
            operation_id: "rm".into(),
        }),
    );
}

#[test]
fn agent_of_an_execution_bound_chat_cannot_reassociate() {
    let mut f = fixture();
    let (own, child) = (f.own.clone(), f.child.clone());
    let hlc = f.doc.mint_hlc();
    f.doc
        .write_ops(vec![crate::registry::RowOp {
            kind: KIND_CHAT_EXECUTION_BINDINGS.into(),
            id: "c1".into(),
            op: crate::registry::OpKind::Upsert,
            set: Some(BTreeMap::from([("spaceId".to_owned(), json!(SPACE))])),
            hlc,
            clocks: None,
        }])
        .unwrap();
    denied(&mut f, assign_params("ab1", "c1", &child));
    // Re-associating with the item it was started for changes nothing.
    as_agent(&mut f, assign_params("ab2", "c1", &own)).unwrap();
}

#[test]
fn agent_resolve_closes_the_in_reach_members_of_a_dedupe_group() {
    let mut f = fixture();
    let own = f.own.clone();
    assign(&mut f.doc, "as-c2", "c2", &own);
    let mine = as_agent(&mut f, request_params("g1", &own, "c1", Some("deploy")))
        .unwrap()
        .user_action_request_id
        .unwrap();
    let theirs = apply_as(
        &mut f.doc,
        &agent("c2"),
        request_params("g2", &own, "c2", Some("deploy")),
    )
    .unwrap()
    .user_action_request_id
    .unwrap();
    let mine_again = as_agent(&mut f, request_params("g3", &own, "c1", Some("deploy")))
        .unwrap()
        .user_action_request_id
        .unwrap();
    as_agent(&mut f, resolve_params("gx", &mine, None)).unwrap();
    let s = snap(&f.doc);
    assert!(!s.user_action_request(&mine).unwrap().is_unresolved());
    assert!(!s.user_action_request(&mine_again).unwrap().is_unresolved());
    // Another Chat's duplicate on the agent's own item is in its subtree, so
    // it closes with the group.
    assert!(!s.user_action_request(&theirs).unwrap().is_unresolved());
    assert_eq!(s.item(&own).unwrap().rollup.unresolved_user_action_count, 0);
}

/// `answer` is the user's chat message carried by an agent: only an agent
/// actor may write it, and the resolution records it with its source.
#[test]
fn an_answer_is_agent_only_and_recorded_with_its_source() {
    let mut f = fixture();
    let own = f.own.clone();
    let id = as_agent(&mut f, request_params("a1", &own, "c1", None))
        .unwrap()
        .user_action_request_id
        .unwrap();
    let with_answer = |op: &str, request: &str| {
        WorkOutlineMutation::ResolveUserActionRequest(ResolveUserActionRequestParams {
            outcome: None,
            values: None,
            via: None,
            user_action_request_id: request.into(),
            note: Some("go ahead".into()),
            answer: Some(mast_proto::UserActionAnswer {
                chat_id: "c1".into(),
                message_id: "m-1".into(),
                text: "go ahead".into(),
            }),
            operation_id: op.into(),
        })
    };
    // A user (or system) never carries an answer: it is not theirs to relay.
    let error = apply(&mut f.doc, with_answer("u1", &id)).unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Invalid, "{error:?}");
    assert!(snap(&f.doc).user_action_request(&id).unwrap().is_open());
    // An empty answer is invalid.
    let mut empty = with_answer("e1", &id);
    if let WorkOutlineMutation::ResolveUserActionRequest(p) = &mut empty {
        p.answer.as_mut().unwrap().text = " ".into();
    }
    assert_eq!(
        as_agent(&mut f, empty).unwrap_err().code,
        WorkOutlineErrorCode::Invalid
    );
    as_agent(&mut f, with_answer("g1", &id)).unwrap();
    let s = snap(&f.doc);
    let resolution = s
        .user_action_request(&id)
        .unwrap()
        .resolution
        .clone()
        .unwrap();
    assert!(resolution.answered_by_user());
    assert_eq!(resolution.by.kind, WorkOutlineActorKind::Agent);
    assert_eq!(resolution.note.as_deref(), Some("go ahead"));
    let answer = resolution.answer.unwrap();
    assert_eq!(
        (answer.chat_id.as_str(), answer.message_id.as_str()),
        ("c1", "m-1")
    );
}

/// A coordinator (`c1`) closes what its direct child (`c3`) raised, including
/// the child's whole dedupe group. The target used to be dropped from the group
/// by the CALLER's Chat id, so a deduped request resolved to a no-op.
#[test]
fn coordinator_resolve_closes_its_childs_dedupe_group_and_nothing_else() {
    let mut f = fixture();
    let child = f.child.clone();
    let mut c3 = space_chat("c3", Some(SPACE));
    c3.parent_chat_id = Some("c1".into());
    f.doc.upsert_chat(&c3).unwrap();
    let mut c4 = space_chat("c4", Some(SPACE));
    c4.parent_chat_id = Some("c3".into());
    f.doc.upsert_chat(&c4).unwrap();
    assign(&mut f.doc, "as-c3", "c3", &child);
    let sibling = f.sibling.clone();
    // c4 sits outside c1's subtree.
    assign(&mut f.doc, "as-c4", "c4", &sibling);
    assign(&mut f.doc, "as-c2", "c2", &child);
    let raise = |f: &mut Fixture, op: &str, chat: &str, key: Option<&str>| {
        let item = if chat == "c4" { &sibling } else { &child };
        apply_as(
            &mut f.doc,
            &agent(chat),
            request_params(op, item, chat, key),
        )
        .unwrap()
        .user_action_request_id
        .unwrap()
    };
    let first = raise(&mut f, "k1", "c3", Some("ready"));
    let again = raise(&mut f, "k2", "c3", Some("ready"));
    let other_chat = raise(&mut f, "k3", "c2", Some("ready"));
    let grandchild = raise(&mut f, "k4", "c4", None);
    let plain = raise(&mut f, "k5", "c3", None);

    // The coordinator resolves one deduped request: every group member on the
    // item (its subtree) closes, including another chat's duplicate.
    as_agent(&mut f, resolve_params("cx", &first, Some("Merged"))).unwrap();
    let s = snap(&f.doc);
    for id in [&first, &again] {
        assert!(!s.user_action_request(id).unwrap().is_unresolved(), "{id}");
    }
    assert!(!s.user_action_request(&other_chat).unwrap().is_unresolved());
    // An undeduped child request resolves too.
    as_agent(&mut f, resolve_params("cy", &plain, None)).unwrap();
    assert!(
        !snap(&f.doc)
            .user_action_request(&plain)
            .unwrap()
            .is_unresolved()
    );
    // Requests outside the coordinator's subtree stay out of reach, loudly.
    denied(&mut f, resolve_params("cz", &grandchild, None));
    assert!(
        snap(&f.doc)
            .user_action_request(&grandchild)
            .unwrap()
            .is_unresolved()
    );
    // An unrelated Chat cannot resolve the child's request either.
    let again_open = raise(&mut f, "k6", "c4", Some("later"));
    let err = apply_as(
        &mut f.doc,
        &agent("c2"),
        resolve_params("cw", &again_open, None),
    )
    .unwrap_err();
    assert_eq!(err.code, WorkOutlineErrorCode::Unauthorized);
    assert!(
        snap(&f.doc)
            .user_action_request(&again_open)
            .unwrap()
            .is_unresolved()
    );
}

#[test]
fn agent_may_set_active_or_completed_on_its_subtree_and_never_auto_resolves() {
    let mut f = fixture();
    let (own, child, sibling) = (f.own.clone(), f.child.clone(), f.sibling.clone());
    as_agent(
        &mut f,
        status_params("u1", &own, WorkItemStatus::Active, false),
    )
    .unwrap();
    as_agent(
        &mut f,
        status_params("u2", &child, WorkItemStatus::Completed, false),
    )
    .unwrap();
    denied(
        &mut f,
        status_params("u3", &own, WorkItemStatus::Pending, false),
    );
    denied(
        &mut f,
        status_params("u4", &sibling, WorkItemStatus::Active, false),
    );
    denied(
        &mut f,
        WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
            work_item_id: own.clone(),
            changes: WorkItemChanges {
                title: Some("renamed".into()),
                status: Some(WorkItemStatus::Active),
                ..Default::default()
            },
            operation_id: "u5".into(),
        }),
    );
    // Completing with open requests: an error for agents, never resolve-all.
    as_agent(&mut f, request_params("rq", &own, "c1", None)).unwrap();
    assert_eq!(
        as_agent(
            &mut f,
            status_params("u6", &own, WorkItemStatus::Completed, false)
        )
        .unwrap_err()
        .code,
        WorkOutlineErrorCode::OpenUserActionRequests
    );
    denied(
        &mut f,
        status_params("u7", &own, WorkItemStatus::Completed, true),
    );
    assert!(
        snap(&f.doc)
            .item(&own)
            .unwrap()
            .rollup
            .unresolved_user_action_count
            == 1
    );
}

#[test]
fn agent_requests_are_bound_to_its_chat_and_item() {
    let mut f = fixture();
    let (own, sibling, foreign) = (f.own.clone(), f.sibling.clone(), f.foreign_request.clone());
    let id = as_agent(&mut f, request_params("r1", &own, "c1", None))
        .unwrap()
        .user_action_request_id
        .unwrap();
    assert_eq!(
        snap(&f.doc)
            .user_action_request(&id)
            .unwrap()
            .created_by
            .as_ref()
            .unwrap()
            .kind,
        WorkOutlineActorKind::Agent
    );
    denied(&mut f, request_params("r2", &own, "c2", None));
    denied(&mut f, request_params("r3", &sibling, "c1", None));
    as_agent(&mut f, resolve_params("x1", &id, Some("done"))).unwrap();
    denied(&mut f, resolve_params("x2", &foreign, None));
    assert_eq!(
        as_agent(&mut f, resolve_params("x3", "missing", None))
            .unwrap_err()
            .code,
        WorkOutlineErrorCode::NotFound
    );
}

#[test]
fn agent_proposals_target_its_item_parent_or_space_root() {
    let mut f = fixture();
    let (own, parent, sibling, child) = (
        f.own.clone(),
        f.parent.clone(),
        f.sibling.clone(),
        f.child.clone(),
    );
    for (op, target) in [
        ("p1", InstructionProposalTarget::work_item(&own)),
        ("p2", InstructionProposalTarget::work_item(&parent)),
        ("p3", InstructionProposalTarget::space_root()),
    ] {
        // No origin Chat: the agent's Chat is recorded.
        let id = as_agent(&mut f, propose_params(op, target, None))
            .unwrap()
            .proposal_id
            .unwrap();
        let proposal = snap(&f.doc).instruction_proposal(&id).unwrap().clone();
        assert_eq!(proposal.source_ref.chat_id.as_deref(), Some("c1"));
        assert_eq!(proposal.space_id, SPACE);
    }
    denied(
        &mut f,
        propose_params("p4", InstructionProposalTarget::work_item(&sibling), None),
    );
    denied(
        &mut f,
        propose_params("p5", InstructionProposalTarget::work_item(&child), None),
    );
    denied(&mut f, propose_params("p-template-outside", InstructionProposalTarget {
        scope: ProposalTargetScope::ChildTemplate,
        work_item_id: Some(sibling.clone()),
        ..Default::default()
    }, None));
    denied(
        &mut f,
        propose_params("p6", InstructionProposalTarget::work_item(&own), Some("c2")),
    );
    let WorkOutlineMutation::ProposeWorkItemInstruction(mut foreign_root) =
        propose_params("p7", InstructionProposalTarget::space_root(), None)
    else {
        unreachable!()
    };
    foreign_root.space_id = Some(OTHER_SPACE.into());
    denied(
        &mut f,
        WorkOutlineMutation::ProposeWorkItemInstruction(foreign_root),
    );
}

#[test]
fn agent_may_link_supported_references_only_within_its_subtree() {
    let mut f = fixture();
    let (own, child, sibling, other, parent) = (
        f.own.clone(), f.child.clone(), f.sibling.clone(),
        f.other_space_item.clone(), f.parent.clone(),
    );
    apply(
        &mut f.doc,
        WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
            work_item_id: parent,
            changes: WorkItemChanges { is_project: Some(true), ..Default::default() },
            operation_id: "link-project".into(),
        }),
    ).unwrap();
    let reference = |op: &str, item: &str, provider: &str, kind: &str| {
        WorkOutlineMutation::CreateWorkItemExternalReference(CreateWorkItemExternalReferenceParams {
            work_item_id: item.into(),
            provider: provider.into(),
            reference_type: kind.into(),
            external_id: op.into(),
            url: format!("https://example.com/{op}"),
            cached_title: None,
            operation_id: op.into(),
        })
    };
    as_agent(&mut f, reference("link-own", &own, "github", "pullRequest")).unwrap();
    as_agent(&mut f, reference("link-child", &child, "linear", "issue")).unwrap();
    as_agent(&mut f, reference("link-project-own", &own, "linear", "project")).unwrap();
    as_agent(&mut f, reference("link-project-child", &child, "linear", "project")).unwrap();
    denied(&mut f, reference("link-sibling", &sibling, "github", "pullRequest"));
    denied(&mut f, reference("link-other", &other, "linear", "issue"));
    denied(&mut f, reference("link-project-sibling", &sibling, "linear", "project"));
    denied(&mut f, reference("link-project-other", &other, "linear", "project"));
    denied(&mut f, reference("link-type", &own, "linear", "other"));
    denied(&mut f, reference("link-provider", &own, "other", "issue"));
}

#[test]
fn agent_is_denied_every_other_operation() {
    let mut f = fixture();
    let (own, child) = (f.own.clone(), f.child.clone());
    let proposal = apply(
        &mut f.doc,
        propose_params("up", InstructionProposalTarget::work_item(&own), Some("c1")),
    )
    .unwrap()
    .proposal_id
    .unwrap();
    let instruction = apply(
        &mut f.doc,
        WorkOutlineMutation::CreateWorkItemInstruction(CreateWorkItemInstructionParams {
            space_id: SPACE.into(),
            scope: InstructionScope::WorkItem {
                work_item_id: own.clone(),
            },
            text: "user instruction".into(),
            placement: None,
            source: None,
            operation_id: "ui".into(),
        }),
    )
    .unwrap()
    .instruction_id
    .unwrap();
    let denied_ops = vec![
        WorkOutlineMutation::MoveWorkItem(MoveWorkItemParams {
            work_item_id: child.clone(),
            destination_parent_work_item_id: None,
            placement: WorkOutlinePlacement::Last,
            operation_id: "d1".into(),
        }),
        WorkOutlineMutation::ArchiveWorkItem(ArchiveWorkItemParams {
            work_item_id: child.clone(),
            descendant_archive_policy: DescendantArchivePolicy::ArchiveDescendants,
            operation_id: "d2".into(),
        }),
        WorkOutlineMutation::RestoreWorkItem(RestoreWorkItemParams {
            work_item_id: child.clone(),
            operation_id: "d3".into(),
        }),
        WorkOutlineMutation::CreateWorkItemExternalReference(
            CreateWorkItemExternalReferenceParams {
                work_item_id: own.clone(),
                provider: "github".into(),
                reference_type: "issue".into(),
                external_id: "1".into(),
                url: "https://example.com/1".into(),
                cached_title: None,
                operation_id: "d4".into(),
            },
        ),
        WorkOutlineMutation::RepairWorkOutline(RepairWorkOutlineParams {
            space_id: SPACE.into(),
            operation_id: "d5".into(),
        }),
        WorkOutlineMutation::CreateWorkItemInstruction(CreateWorkItemInstructionParams {
            space_id: SPACE.into(),
            scope: InstructionScope::WorkItem {
                work_item_id: own.clone(),
            },
            text: "sneaky".into(),
            placement: None,
            source: None,
            operation_id: "d6".into(),
        }),
        WorkOutlineMutation::UpdateWorkItemInstruction(UpdateWorkItemInstructionParams {
            instruction_id: instruction.clone(),
            text: "changed".into(),
            operation_id: "d7".into(),
        }),
        WorkOutlineMutation::ArchiveWorkItemInstruction(ArchiveWorkItemInstructionParams {
            instruction_id: instruction.clone(),
            operation_id: "d8".into(),
        }),
        WorkOutlineMutation::CreateInstructionRevision(CreateInstructionRevisionParams {
            work_item_id: own.clone(),
            operation_id: "d9".into(),
            role: None,
            base_revision_id: None,
            directives: false,
        }),
        WorkOutlineMutation::ConfigureExecution(ConfigureExecutionParams {
            scope: ExecutionScope::WorkItem {
                work_item_id: own.clone(),
            },
            configuration: None,
            operation_id: "d10".into(),
        }),
        approve_params("d11", &proposal, "self-approve"),
        reject_params("d12", &proposal),
    ];
    let before = pending_ops(&f.doc);
    for mutation in denied_ops {
        denied(&mut f, mutation);
    }
    assert_eq!(pending_ops(&f.doc), before, "denials write nothing");
    // The same operations still work for the user.
    apply(&mut f.doc, approve_params("ok", &proposal, "approved")).unwrap();
}

#[test]
fn agent_without_assignment_or_project_is_narrowed_further() {
    let mut f = fixture();
    let own = f.own.clone();
    // c2 has no assignment: it may only associate itself, or propose for
    // the Space root.
    let as_c2 = |f: &mut Fixture, m| apply_as(&mut f.doc, &agent("c2"), m);
    assert_eq!(
        as_c2(&mut f, create_item_params("n1", SPACE, Some(&own)))
            .unwrap_err()
            .code,
        WorkOutlineErrorCode::Unauthorized
    );
    assert_eq!(
        as_c2(
            &mut f,
            propose_params("n2", InstructionProposalTarget::work_item(&own), None)
        )
        .unwrap_err()
        .code,
        WorkOutlineErrorCode::Unauthorized
    );
    as_c2(
        &mut f,
        propose_params("n3", InstructionProposalTarget::space_root(), None),
    )
    .unwrap();
    as_c2(&mut f, assign_params("n4", "c2", &own)).unwrap();
    // Now assigned, it may create under its item.
    as_c2(&mut f, create_item_params("n5", SPACE, Some(&own))).unwrap();

    f.doc.upsert_chat(&space_chat("np", None)).unwrap();
    let error = apply_as(
        &mut f.doc,
        &agent("np"),
        propose_params("n6", InstructionProposalTarget::space_root(), None),
    )
    .unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Unauthorized);
    let missing = apply_as(
        &mut f.doc,
        &agent("ghost"),
        assign_params("n7", "ghost", &own),
    )
    .unwrap_err();
    assert_eq!(missing.code, WorkOutlineErrorCode::Unauthorized);
    let no_chat = WorkOutlineActor {
        chat_id: None,
        ..agent("c1")
    };
    assert_eq!(
        apply_as(&mut f.doc, &no_chat, assign_params("n8", "c1", &own))
            .unwrap_err()
            .code,
        WorkOutlineErrorCode::Unauthorized
    );
}

// ── edit and remove proposals ────────────────────────────────────────────────

#[test]
fn edit_proposal_records_its_base_and_approval_edits_the_same_instruction() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "w", None);
    let i = instruct_in(&mut doc, "i1", &w, "Run the linter");
    let p = apply(
        &mut doc,
        modify_params("p1", ProposalAction::Edit, &i, "Run the linter and tests"),
    )
    .unwrap()
    .proposal_id
    .unwrap();
    let s = snap(&doc);
    let proposal = s.instruction_proposal(&p).unwrap();
    assert_eq!(proposal.action, ProposalAction::Edit);
    assert_eq!(proposal.instruction_id.as_deref(), Some(i.as_str()));
    assert_eq!(proposal.base_text.as_deref(), Some("Run the linter"));
    assert_eq!(proposal.rationale.as_deref(), Some("clearer"));
    assert_eq!(proposal.target, InstructionProposalTarget::work_item(&w));
    assert_eq!(proposal.status, InstructionProposalStatus::Pending);
    assert!(!proposal.is_stale_against(s.instructions.iter().find(|x| x.id == i).unwrap()));

    let reply = apply(&mut doc, approve_params("a1", &p, "Run linter, tests")).unwrap();
    assert_eq!(reply.instruction_id.as_deref(), Some(i.as_str()));
    let s = snap(&doc);
    assert_eq!(s.instructions.len(), 1, "no second instruction");
    assert_eq!(s.instructions[0].text, "Run linter, tests");
    assert_eq!(s.instructions[0].id, i, "same instruction, new text");
    let proposal = s.instruction_proposal(&p).unwrap();
    assert_eq!(proposal.status, InstructionProposalStatus::Approved);
    // Approving again writes nothing.
    let batches = doc.pending_len();
    apply(&mut doc, approve_params("a2", &p, "other")).unwrap();
    assert_eq!(doc.pending_len(), batches);
    // Rejecting an approved edit is refused, like an add.
    assert!(apply(&mut doc, reject_params("r1", &p)).is_err());
}

#[test]
fn stale_edit_needs_allow_stale_and_remove_archives() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "w", None);
    let i = instruct_in(&mut doc, "i1", &w, "Run the linter");
    let p = apply(
        &mut doc,
        modify_params("p1", ProposalAction::Edit, &i, "Run the linter and tests"),
    )
    .unwrap()
    .proposal_id
    .unwrap();
    let rm = apply(
        &mut doc,
        modify_params("p2", ProposalAction::Remove, &i, ""),
    )
    .unwrap()
    .proposal_id
    .unwrap();
    // Someone edits the instruction after the proposals.
    apply(
        &mut doc,
        WorkOutlineMutation::UpdateWorkItemInstruction(UpdateWorkItemInstructionParams {
            instruction_id: i.clone(),
            text: "Run clippy".into(),
            operation_id: "e1".into(),
        }),
    )
    .unwrap();
    let s = snap(&doc);
    let current = s.instructions.iter().find(|x| x.id == i).unwrap();
    assert!(
        s.instruction_proposal(&p)
            .unwrap()
            .is_stale_against(current)
    );
    let error = apply(
        &mut doc,
        approve_params("a1", &p, "Run the linter and tests"),
    )
    .unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Invalid);
    assert_eq!(
        snap(&doc).instructions[0].text,
        "Run clippy",
        "nothing written"
    );
    apply(
        &mut doc,
        approve_stale_params("a2", &p, "Run clippy and tests"),
    )
    .unwrap();
    assert_eq!(snap(&doc).instructions[0].text, "Run clippy and tests");
    // The remove is now stale too; apply anyway archives.
    assert!(apply(&mut doc, approve_params("a3", &rm, "")).is_err());
    apply(&mut doc, approve_stale_params("a4", &rm, "")).unwrap();
    let s = snap(&doc);
    assert!(
        s.instructions
            .iter()
            .find(|x| x.id == i)
            .unwrap()
            .archived()
    );
    assert_eq!(
        s.instruction_proposal(&rm).unwrap().status,
        InstructionProposalStatus::Approved
    );
}

#[test]
fn modification_proposals_validate() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "w", None);
    let i = instruct_in(&mut doc, "i1", &w, "Run the linter");
    let invalid_code = |doc: &mut RegistryDoc, m| apply(doc, m).unwrap_err().code;
    assert_eq!(
        invalid_code(
            &mut doc,
            modify_params("v1", ProposalAction::Edit, "nope", "x")
        ),
        WorkOutlineErrorCode::NotFound
    );
    assert_eq!(
        invalid_code(
            &mut doc,
            modify_params("v2", ProposalAction::Edit, &i, "Run the linter")
        ),
        WorkOutlineErrorCode::Invalid,
        "no change"
    );
    assert_eq!(
        invalid_code(&mut doc, modify_params("v3", ProposalAction::Edit, &i, "")),
        WorkOutlineErrorCode::Invalid
    );
    assert_eq!(
        invalid_code(
            &mut doc,
            modify_params("v4", ProposalAction::Remove, &i, "text")
        ),
        WorkOutlineErrorCode::Invalid
    );
    assert_eq!(
        invalid_code(&mut doc, modify_params("v5", ProposalAction::Add, &i, "x")),
        WorkOutlineErrorCode::Invalid
    );
    // An archived instruction cannot be proposed against.
    apply(
        &mut doc,
        WorkOutlineMutation::ArchiveWorkItemInstruction(ArchiveWorkItemInstructionParams {
            instruction_id: i.clone(),
            operation_id: "ar".into(),
        }),
    )
    .unwrap();
    assert_eq!(
        invalid_code(
            &mut doc,
            modify_params("v6", ProposalAction::Remove, &i, "")
        ),
        WorkOutlineErrorCode::Archived
    );
}

#[test]
fn agent_modifications_reach_only_inherited_instructions() {
    let mut f = fixture();
    let (own, parent, sibling) = (f.own.clone(), f.parent.clone(), f.sibling.clone());
    let on_own = instruct_in(&mut f.doc, "io", &own, "own rule");
    let on_parent = instruct_in(&mut f.doc, "ip", &parent, "parent rule");
    let on_sibling = instruct_in(&mut f.doc, "is", &sibling, "sibling rule");
    for (op, id) in [("m1", &on_own), ("m2", &on_parent)] {
        let proposal = as_agent(
            &mut f,
            modify_params(op, ProposalAction::Edit, id, "changed rule"),
        )
        .unwrap()
        .proposal_id
        .unwrap();
        let view = snap(&f.doc)
            .instruction_proposal(&proposal)
            .unwrap()
            .clone();
        assert_eq!(view.source_ref.chat_id.as_deref(), Some("c1"));
    }
    denied(
        &mut f,
        modify_params("m3", ProposalAction::Remove, &on_sibling, ""),
    );
    assert_eq!(
        as_agent(
            &mut f,
            modify_params("m4", ProposalAction::Edit, "missing", "x")
        )
        .unwrap_err()
        .code,
        WorkOutlineErrorCode::NotFound
    );
    // Agents never approve.
    let p = snap(&f.doc).instruction_proposals[0].id.clone();
    denied(&mut f, approve_params("m5", &p, "x"));
}

#[test]
fn resolution_outcome_values_and_via_round_trip() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "outcome-item", None);
    let id = request(&mut doc, "outcome-request", &w, None);
    let mut mutation = resolve_params("outcome-resolve", &id, Some("Looks good"));
    if let WorkOutlineMutation::ResolveUserActionRequest(p) = &mut mutation {
        p.outcome = Some("approved".into());
        p.values = Some(serde_json::json!({"selection": "a"}));
        p.via = Some("card".into());
    }
    apply(&mut doc, mutation).unwrap();
    let snapshot = snap(&doc);
    let resolution = snapshot
        .user_action_request(&id)
        .unwrap()
        .resolution
        .as_ref()
        .unwrap();
    assert_eq!(resolution.outcome.as_deref(), Some("approved"));
    assert_eq!(
        resolution.values,
        Some(serde_json::json!({"selection": "a"}))
    );
    assert_eq!(resolution.via.as_deref(), Some("card"));
}

#[test]
fn agent_cannot_forge_user_decision_provenance() {
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "provenance-item", None);
    let id = request(&mut doc, "provenance-request", &w, None);
    for (index, (outcome, via)) in [
        ("approved", "agent"),
        ("declined", "card"),
        ("answered", "chat"),
    ]
    .iter()
    .enumerate()
    {
        let mut mutation = resolve_params(&format!("forgery-{index}"), &id, None);
        if let WorkOutlineMutation::ResolveUserActionRequest(p) = &mut mutation {
            p.outcome = Some((*outcome).into());
            p.via = Some((*via).into());
        }
        assert!(apply_as(&mut doc, &agent("c1"), mutation).is_err());
        assert!(snap(&doc).user_action_request(&id).unwrap().is_open());
    }
}

fn rule_proposal_params(op: &str, work_item: &str, key: Option<&str>, kind: Option<UserActionKind>) -> CreateUserActionRequestParams {
    let WorkOutlineMutation::CreateUserActionRequest(mut params) = request_params(op, work_item, "c1", key) else { unreachable!() };
    params.kind = kind;
    params
}

#[test]
fn the_rule_proposal_key_is_raised_only_by_an_agent_approve_request() {
    use mast_proto::work_outline::{derive_id, roles};
    let mut doc = doc_with_spaces("dev-a");
    let w = item(&mut doc, "marker-item", None);
    assign(&mut doc, "marker-assign", "c1", &w);
    let key = format!("{}{}", mast_proto::APPROVAL_RULE_PROPOSAL_DEDUPE_PREFIX, "ab".repeat(16));
    let create = |op: &str, kind| WorkOutlineMutation::CreateUserActionRequest(rule_proposal_params(op, &w, Some(&key), kind));
    let exists = |doc: &RegistryDoc, op: &str| snap(doc).user_action_request(&derive_id(op, roles::REQUEST)).is_some();

    // Not the user's own write, not a plain ask or review from an agent, not the system.
    assert!(apply(&mut doc, create("marker-user", Some(UserActionKind::Approve))).is_err());
    assert!(apply_as(&mut doc, &agent("c1"), create("marker-ask", None)).is_err());
    assert!(apply_as(&mut doc, &agent("c1"), create("marker-review", Some(UserActionKind::Review))).is_err());
    let system = WorkOutlineActor { kind: WorkOutlineActorKind::System, device_id: "dev-a".into(), chat_id: None, message_id: None };
    let mut from_system = rule_proposal_params("marker-system", &w, Some(&key), Some(UserActionKind::Approve));
    from_system.origin = UserActionRequestOrigin { kind: UserActionOriginKind::System, ..Default::default() };
    assert!(apply_as(&mut doc, &system, WorkOutlineMutation::CreateUserActionRequest(from_system)).is_err());
    for op in ["marker-user", "marker-ask", "marker-review", "marker-system"] {
        assert!(!exists(&doc, op), "{op} wrote a request");
    }

    // An agent's approve request is the proposal; it survives its own content updates.
    let id = apply_as(&mut doc, &agent("c1"), create("marker-ok", Some(UserActionKind::Approve))).unwrap().user_action_request_id.unwrap();
    let update = |kind, info: &str| {
        let mut request = rule_proposal_params("marker-update", &w, Some(&key), kind);
        request.info = Some(info.into());
        WorkOutlineMutation::UpdateUserActionRequest(mast_proto::UpdateUserActionRequestParams { user_action_request_id: id.clone(), request })
    };
    assert!(apply(&mut doc, update(Some(UserActionKind::Approve), "user edit")).is_err());
    assert!(apply_as(&mut doc, &agent("c1"), update(None, "downgraded")).is_err());
    assert!(apply_as(&mut doc, &agent("c1"), update(Some(UserActionKind::Review), "downgraded")).is_err());
    assert_eq!(snap(&doc).user_action_request(&id).unwrap().info.as_deref(), Some("It drops a column"));
    apply_as(&mut doc, &agent("c1"), update(Some(UserActionKind::Approve), "new digest")).unwrap();
    assert_eq!(snap(&doc).user_action_request(&id).unwrap().info.as_deref(), Some("new digest"));

    // A plain request cannot be turned into a proposal by changing its key.
    let plain = request(&mut doc, "marker-plain", &w, Some("plain-key"));
    let mut retag = rule_proposal_params("marker-retag", &w, Some(&key), Some(UserActionKind::Approve));
    retag.dedupe_key = Some(key.clone());
    let retag = WorkOutlineMutation::UpdateUserActionRequest(mast_proto::UpdateUserActionRequestParams { user_action_request_id: plain.clone(), request: retag });
    assert!(apply_as(&mut doc, &agent("c1"), retag).is_err());
    assert_eq!(snap(&doc).user_action_request(&plain).unwrap().dedupe_key.as_deref(), Some("plain-key"));
}

#[test]
fn the_narrow_request_read_matches_the_snapshot_across_spaces_and_archived_chats() {
    let mut doc = doc_with_spaces("dev-a");
    let mine = item(&mut doc, "eq-item", None);
    let theirs = item_in(&mut doc, OTHER_SPACE, "eq-other-item", None);
    for n in 0..user_action_limits::MAX_RECENT_RESOLVED_REQUESTS + 3 {
        let id = request(&mut doc, &format!("eq-resolved-{n}"), &mine, None);
        apply(&mut doc, resolve_params(&format!("eq-resolve-{n}"), &id, None)).unwrap();
    }
    request(&mut doc, "eq-open", &mine, Some("same"));
    request(&mut doc, "eq-dupe", &mine, Some("same"));
    apply(&mut doc, request_params("eq-from-c2", &mine, "c2", Some("c2-key"))).unwrap();
    apply(&mut doc, request_params("eq-from-c2-dupe", &mine, "c2", Some("c2-key"))).unwrap();
    apply(&mut doc, request_params("eq-other", &theirs, "other", None)).unwrap();
    // An archived origin Chat changes which duplicate counts as current.
    doc.set_chat_archived("c2", true).unwrap();

    for space in [SPACE, OTHER_SPACE, "sp-missing"] {
        let narrow = doc.artifact_question_requests(space);
        let full = doc.work_outline_snapshot(space, true).user_action_requests;
        assert_eq!(narrow, full, "Space {space}");
    }
    assert!(doc.artifact_question_requests(SPACE).iter().all(|request| request.space_id == SPACE));
    assert_eq!(doc.artifact_question_requests(OTHER_SPACE).len(), 1);
}
