//! Mast-global instructions in effective resolution, revisions and
//! proposals (T2, D-85). Every test name contains `effective_instructions`
//! or `instruction_revision` so the REQ-2 acceptance filter runs them all.

use std::collections::HashMap;

use super::*;
use crate::registry::tests::{chat, server_round, space};
use mast_proto::user_config::{CreateUserInstructionParams, UpdateUserInstructionParams};
use mast_proto::work_outline::{
    AssignChatToWorkItemParams, CreateWorkItemParams, RemoveChatFromWorkItemParams,
};
use mast_proto::work_outline_instructions::{
    INSTRUCTION_ENVELOPE_VERSION_MAST_GLOBAL, InstructionApplicationReason, InstructionSourceKind,
    MAST_GLOBAL_SCOPE_TITLE, mast_global_limits, verify_revision_body,
};
use mast_proto::work_outline_user_actions::{
    ApproveWorkItemInstructionProposalParams, InstructionProposalOrigin, InstructionProposalStatus,
    InstructionProposalTarget, ProposeWorkItemInstructionParams,
    RejectWorkItemInstructionProposalParams,
};

const SPACE: &str = "sp-1";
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

fn apply(doc: &mut RegistryDoc, mutation: WorkOutlineMutation) -> Outcome<WorkOutlineMutateReply> {
    let device = doc.device_id().to_owned();
    doc.apply_work_outline_mutation(&mutation, &user(&device), NOW)
}

/// A doc with Space `sp-1`, items A > B, chat `c1` (hosted on `host`)
/// assigned to B.
fn fixture(device: &str, host: &str) -> (RegistryDoc, String, String) {
    let mut doc = RegistryDoc::new(device);
    doc.upsert_space(&space(SPACE, device, "/tmp/one")).unwrap();
    let mut c = chat("c1", host);
    c.space_id = Some(SPACE.into());
    c.parent_chat_id = None;
    doc.upsert_chat(&c).unwrap();
    let a = new_item(&mut doc, "op-a", None);
    let b = new_item(&mut doc, "op-b", Some(&a));
    apply(
        &mut doc,
        WorkOutlineMutation::AssignChatToWorkItem(AssignChatToWorkItemParams {
            chat_id: "c1".into(),
            work_item_id: b.clone(),
            operation_id: "op-assign".into(),
        }),
    )
    .unwrap();
    (doc, a, b)
}

fn new_item(doc: &mut RegistryDoc, op: &str, parent: Option<&str>) -> String {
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

fn instruct(doc: &mut RegistryDoc, op: &str, work_item: Option<&str>, text: &str) -> String {
    apply(
        doc,
        WorkOutlineMutation::CreateWorkItemInstruction(CreateWorkItemInstructionParams {
            space_id: SPACE.into(),
            scope: match work_item {
                None => InstructionScope::SpaceRoot,
                Some(id) => InstructionScope::WorkItem { work_item_id: id.into() },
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

fn global(doc: &mut RegistryDoc, op: &str, text: &str) -> Outcome<String> {
    let device = doc.device_id().to_owned();
    doc.create_user_instruction(
        &CreateUserInstructionParams {
            operation_id: op.into(),
            text: text.into(),
            before_id: None,
            source: None,
        },
        &user(&device),
        NOW,
    )
}

fn revision(
    doc: &mut RegistryDoc,
    op: &str,
    work_item: &str,
    base: Option<&str>,
    mast_global: bool,
) -> Outcome<String> {
    apply(
        doc,
        WorkOutlineMutation::CreateInstructionRevision(CreateInstructionRevisionParams {
            work_item_id: work_item.into(),
            operation_id: op.into(),
            role: None,
            base_revision_id: base.map(str::to_owned),
            directives: true,
            mast_global,
        }),
    )
    .map(|reply| reply.revision_id.unwrap())
}

fn select(doc: &mut RegistryDoc, op: &str, revision: &str) {
    apply(
        doc,
        WorkOutlineMutation::ApplyInstructionRevision(ApplyInstructionRevisionParams {
            chat_id: "c1".into(),
            revision_id: revision.into(),
            reason: InstructionApplicationReason::Explicit,
            turn_boundary: None,
            operation_id: op.into(),
        }),
    )
    .unwrap();
}

fn body(doc: &RegistryDoc, revision: &str) -> mast_proto::InstructionRevisionBody {
    doc.instruction_revision(revision).unwrap().body
}

/// The refresh as the engine runs it (`refresh_instruction_revision`, for a
/// send or a Mast-global push): follow a `Needed` answer for chat `c1` into a
/// revision on its base and apply it at the next Turn. `None` when nothing is
/// needed.
fn refresh(doc: &mut RegistryDoc, op: &str) -> Option<String> {
    let DirectiveRefresh::Needed { work_item_id, base_revision_id, role, .. } =
        doc.directive_refresh("c1", NOW, true)
    else {
        return None;
    };
    let id = apply(
        doc,
        WorkOutlineMutation::CreateInstructionRevision(CreateInstructionRevisionParams {
            work_item_id,
            operation_id: op.into(),
            role,
            base_revision_id: Some(base_revision_id),
            directives: true,
            mast_global: true,
        }),
    )
    .unwrap()
    .revision_id
    .unwrap();
    select(doc, &format!("{op}-apply"), &id);
    Some(id)
}

#[test]
fn effective_instructions_put_mast_global_first_then_space_root_then_items() {
    let (mut doc, a, b) = fixture("dev-a", "dev-a");
    instruct(&mut doc, "i-b", Some(&b), "Item B rule");
    instruct(&mut doc, "i-a", Some(&a), "Item A rule");
    instruct(&mut doc, "i-root", None, "Space root rule");
    let first = global(&mut doc, "g-1", "Global one").unwrap();
    let archived = global(&mut doc, "g-2", "Global archived").unwrap();
    global(&mut doc, "g-3", "Global three").unwrap();
    doc.update_user_instruction(
        &UpdateUserInstructionParams { id: archived, archived: Some(true), ..Default::default() },
        &user("dev-a"),
        NOW,
    )
    .unwrap();
    let effective = doc.effective_instructions_of(&b).unwrap();
    let texts: Vec<_> = effective.entries.iter().map(|e| e.text.as_str()).collect();
    assert_eq!(
        texts,
        ["Global one", "Global three", "Space root rule", "Item A rule", "Item B rule"]
    );
    let head = &effective.entries[0];
    assert_eq!(head.instruction_id, first);
    assert_eq!(head.source_kind, InstructionSourceKind::MastGlobal);
    assert_eq!(head.scope_title, MAST_GLOBAL_SCOPE_TITLE);
    assert_eq!(effective.entries[2].source_kind, InstructionSourceKind::SpaceRoot);
    // Mast-global entries count against their own budget, not the Space's.
    assert_eq!(effective.entry_count, 3);
    assert_eq!(effective.mast_global_entry_count, 2);
    assert_eq!(effective.mast_global_chars as usize, "Global one".len() + "Global three".len());
    // The snapshot a chat's drift compares against is unchanged by them.
    let snapshot = doc.work_outline_snapshot(SPACE, true);
    assert_eq!(snapshot.effective_instructions(&b).entries.len(), 3);
}

#[test]
fn instruction_revision_is_version_3_only_for_a_host_that_reads_mast_global() {
    let (mut doc, _, b) = fixture("dev-a", "dev-a");
    instruct(&mut doc, "i-root", None, "Space root rule");
    let before = revision(&mut doc, "r-before", &b, None, false).unwrap();
    global(&mut doc, "g-1", "Global one").unwrap();
    // An older host: Mast-global entries are left out and the body (bytes
    // and hash) is the one it got before any existed.
    let old_host = revision(&mut doc, "r-old", &b, None, false).unwrap();
    assert_eq!(body(&doc, &old_host), body(&doc, &before));
    assert_eq!(body(&doc, &old_host).envelope_version, 1);
    // A host that reads version 3 gets the section, first.
    let new_host = revision(&mut doc, "r-new", &b, None, true).unwrap();
    let v3 = body(&doc, &new_host);
    assert_eq!(v3.envelope_version, INSTRUCTION_ENVELOPE_VERSION_MAST_GLOBAL);
    assert_eq!(verify_revision_body(&v3), Ok(()));
    assert_eq!(v3.entries[0].source_kind, InstructionSourceKind::MastGlobal);
    assert_eq!(v3.entries[1].text, "Space root rule");
    let text = mast_proto::InstructionEnvelope::from_revision("r-new", &v3).unwrap().rendered;
    assert!(text.contains("[Mast global]"), "{text}");
    assert!(text.find("Global one") < text.find("Space root rule"));
    // Mast-global content is never drift.
    assert_eq!(
        mast_proto::instruction_content_key(&v3.entries),
        mast_proto::instruction_content_key(&body(&doc, &before).entries)
    );
}

#[test]
fn instruction_revision_of_a_chat_on_device_b_changes_after_a_mast_global_edit_on_device_a() {
    let (mut b_doc, _, item_b) = fixture("dev-b", "dev-b");
    let mut a_doc = RegistryDoc::new("dev-a");
    let mut server = HashMap::new();
    let mut seq = 0u64;
    server_round(&mut server, &mut seq, &mut [&mut a_doc, &mut b_doc]);

    // The chat runs on B with a version 3 revision selected.
    global(&mut b_doc, "g-1", "Prefer small commits.").unwrap();
    let first = revision(&mut b_doc, "r-1", &item_b, None, true).unwrap();
    select(&mut b_doc, "s-1", &first);
    server_round(&mut server, &mut seq, &mut [&mut a_doc, &mut b_doc]);
    assert_eq!(b_doc.directive_refresh("c1", NOW, true), DirectiveRefresh::NotNeeded);

    // The user edits a Mast-global instruction on A.
    global(&mut a_doc, "g-2", "Never push to the fedora remote.").unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a_doc, &mut b_doc]);

    // An older host is never asked to take it.
    assert_eq!(b_doc.directive_refresh("c1", NOW, false), DirectiveRefresh::NotNeeded);
    let DirectiveRefresh::Needed { base_revision_id, mast_global_changed, mast_global_key, .. } =
        b_doc.directive_refresh("c1", NOW, true)
    else {
        panic!("the chat on B is behind the Mast-global list");
    };
    assert!(mast_global_changed);
    assert_eq!(base_revision_id, first);
    let second = refresh(&mut b_doc, "r-2").expect("a new revision for the chat on B");
    assert_eq!(b_doc.selected_instruction_revision("c1").unwrap().revision_id, second);
    let (old, new) = (body(&b_doc, &first), body(&b_doc, &second));
    assert_ne!(new.envelope_sha256, old.envelope_sha256);
    assert_ne!(new.hash, old.hash);
    assert_eq!(mast_global_key, Some(mast_proto::mast_global_content_key(&new.entries)));
    let texts: Vec<_> = new.entries.iter().map(|e| e.text.as_str()).collect();
    assert_eq!(texts, ["Prefer small commits.", "Never push to the fedora remote."]);
    assert_eq!(b_doc.directive_refresh("c1", NOW, true), DirectiveRefresh::NotNeeded);
    assert_eq!(refresh(&mut b_doc, "r-3"), None);
}

#[test]
fn instruction_revision_mast_global_reaches_a_chat_with_no_selected_revision() {
    let (mut doc, _, b) = fixture("dev-a", "dev-a");
    instruct(&mut doc, "i-b", Some(&b), "Item B rule");
    // No Mast-global instructions: an unpinned chat stays as it was.
    assert_eq!(doc.directive_refresh("c1", NOW, true), DirectiveRefresh::NotNeeded);
    global(&mut doc, "g-1", "Prefer small commits.").unwrap();
    // An older host is never asked.
    assert_eq!(doc.directive_refresh("c1", NOW, false), DirectiveRefresh::NotNeeded);
    let DirectiveRefresh::Needed { base_revision_id, work_item_id, mast_global_changed, .. } =
        doc.directive_refresh("c1", NOW, true)
    else {
        panic!("the unpinned chat gets the Mast-global list");
    };
    assert!(mast_global_changed);
    assert_eq!((base_revision_id.as_str(), work_item_id.as_str()), ("", b.as_str()));
    let first = refresh(&mut doc, "r-1").unwrap();
    // An empty base: the Mast-global entries, none of the item's unapplied text.
    let texts: Vec<_> = body(&doc, &first).entries.iter().map(|e| e.text.clone()).collect();
    assert_eq!(texts, ["Prefer small commits."]);
    assert_eq!(refresh(&mut doc, "r-2"), None);
}

#[test]
fn instruction_revision_mast_global_waits_for_a_chat_with_no_assignment() {
    let (mut doc, _, b) = fixture("dev-a", "dev-a");
    instruct(&mut doc, "i-b", Some(&b), "Item B rule");
    let first = revision(&mut doc, "r-1", &b, None, true).unwrap();
    select(&mut doc, "s-1", &first);
    apply(
        &mut doc,
        WorkOutlineMutation::RemoveChatFromWorkItem(RemoveChatFromWorkItemParams {
            chat_id: "c1".into(),
            operation_id: "op-unassign".into(),
        }),
    )
    .unwrap();
    assert_eq!(doc.directive_refresh("c1", NOW, true), DirectiveRefresh::NotNeeded);
    global(&mut doc, "g-1", "Prefer small commits.").unwrap();
    // An unassigned chat cannot apply a revision, so it is not asked to; it
    // takes the list once it is assigned again.
    assert_eq!(doc.directive_refresh("c1", NOW, true), DirectiveRefresh::NotNeeded);
    apply(
        &mut doc,
        WorkOutlineMutation::AssignChatToWorkItem(AssignChatToWorkItemParams {
            chat_id: "c1".into(),
            work_item_id: b.clone(),
            operation_id: "op-reassign".into(),
        }),
    )
    .unwrap();
    let second = refresh(&mut doc, "r-2").expect("the reassigned chat gets the Mast-global list");
    let texts: Vec<_> = body(&doc, &second).entries.iter().map(|e| e.text.clone()).collect();
    assert_eq!(texts, ["Prefer small commits.", "Item B rule"]);
    assert_eq!(refresh(&mut doc, "r-3"), None);
}

#[test]
fn instruction_revision_mast_global_clamped_by_the_body_cap_is_refreshed_once() {
    // A Space envelope near the body cap and an in-budget Mast-global list
    // that does not all fit: the refresh never fails, leaves trailing
    // Mast-global entries out with a warning, and is not repeated on every
    // send.
    let (mut doc, _, b) = fixture("dev-a", "dev-a");
    for n in 0..8 {
        instruct(&mut doc, &format!("i-{n}"), None, &"s".repeat(1_100));
    }
    let first = revision(&mut doc, "r-1", &b, None, true).unwrap();
    select(&mut doc, "s-1", &first);
    for n in 0..4 {
        global(&mut doc, &format!("g-{n}"), &"g".repeat(1_000)).unwrap();
    }
    let second = refresh(&mut doc, "r-2").expect("a clamped revision, not a failure");
    let new = body(&doc, &second);
    assert_eq!(verify_revision_body(&new), Ok(()));
    let kept = new.entries.iter().filter(|e| e.source_kind == InstructionSourceKind::MastGlobal).count();
    assert!(kept > 0 && kept < 4, "{kept}");
    assert_eq!(new.entries.len() - kept, 8, "every Space entry stays");
    assert!(new.mast_global_warning.as_deref().is_some_and(|w| w.contains("revision size limit")));
    assert_eq!(doc.directive_refresh("c1", NOW, true), DirectiveRefresh::NotNeeded);
    assert_eq!(refresh(&mut doc, "r-3"), None);
}

#[test]
fn instruction_revision_mast_global_budget_is_separate_and_names_the_overflow() {
    let (mut doc, _, b) = fixture("dev-a", "dev-a");
    for i in 0..20 {
        instruct(&mut doc, &format!("i-{i}"), None, "Space rule");
    }
    for i in 0..mast_global_limits::MAX_ENTRIES {
        global(&mut doc, &format!("g-{i}"), "Global rule").unwrap();
    }
    // 20 + 16 entries is over the Space's 32, but each budget counts apart.
    let rev = revision(&mut doc, "r-1", &b, None, true).unwrap();
    assert_eq!(body(&doc, &rev).entries.len(), 20 + mast_global_limits::MAX_ENTRIES);
    let error = global(&mut doc, "g-over", "One too many").unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::LimitExceeded);
    assert!(error.message.contains("1 instruction over"), "{}", error.message);
    // Characters too.
    let (mut doc, _, _) = fixture("dev-a", "dev-a");
    for i in 0..4 {
        global(&mut doc, &format!("c-{i}"), &"x".repeat(1_000)).unwrap();
    }
    let error = global(&mut doc, "c-over", "xy").unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::LimitExceeded);
    assert!(error.message.contains("2 characters over"), "{}", error.message);
}

fn propose_global(doc: &mut RegistryDoc, op: &str, text: &str) -> String {
    doc.apply_work_outline_mutation(
        &WorkOutlineMutation::ProposeWorkItemInstruction(ProposeWorkItemInstructionParams {
            space_id: None,
            target: InstructionProposalTarget::mast_global(),
            origin: InstructionProposalOrigin::default(),
            text: text.into(),
            action: Default::default(),
            instruction_id: None,
            rationale: None,
            supersedes_proposal_id: None,
            operation_id: op.into(),
        }),
        &agent("c1"),
        NOW,
    )
    .unwrap()
    .proposal_id
    .unwrap()
}

fn approve(proposal: &str, op: &str, text: &str) -> WorkOutlineMutation {
    WorkOutlineMutation::ApproveWorkItemInstructionProposal(ApproveWorkItemInstructionProposalParams {
        proposal_id: proposal.into(),
        approved_text: text.into(),
        placement: None,
        allow_stale: false,
        project_only: false,
        operation_id: op.into(),
    })
}

#[test]
fn instruction_revision_mast_global_proposal_is_approved_only_by_the_user() {
    let (mut doc, _, b) = fixture("dev-a", "dev-a");
    let proposal = propose_global(&mut doc, "p-1", "Use the desktop for builds.");
    let view = doc.instruction_proposal(&proposal).unwrap();
    assert_eq!(view.space_id, SPACE);
    assert_eq!(view.target, InstructionProposalTarget::mast_global());

    // An admin grant does not cover it, for approval or rejection.
    let mutation = approve(&proposal, "a-1", "Use the desktop for builds.");
    let error = doc
        .with_admin_scope(Some(SPACE), |d| d.apply_work_outline_mutation(&mutation, &agent("c1"), NOW))
        .unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Unauthorized);
    let reject = WorkOutlineMutation::RejectWorkItemInstructionProposal(RejectWorkItemInstructionProposalParams {
        proposal_id: proposal.clone(),
        reason: None,
        operation_id: "r-1".into(),
    });
    let error = doc
        .with_admin_scope(Some(SPACE), |d| d.apply_work_outline_mutation(&reject, &agent("c1"), NOW))
        .unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Unauthorized);
    // Nor does plain agent policy.
    let error = doc.apply_work_outline_mutation(&mutation, &agent("c1"), NOW).unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Unauthorized);
    assert!(doc.user_instructions(true).is_empty(), "nothing was written");

    // The user approves: one Mast-global row, and every chat sees it.
    let row = apply(&mut doc, mutation).unwrap().instruction_id.unwrap();
    let rows = doc.user_instructions(false);
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].id.as_str(), rows[0].text.as_str()), (row.as_str(), "Use the desktop for builds."));
    assert_eq!(rows[0].meta.created_by.kind, WorkOutlineActorKind::User);
    assert_eq!(doc.instruction_proposal(&proposal).unwrap().status, InstructionProposalStatus::Approved);
    let effective = doc.effective_instructions_of(&b).unwrap();
    assert_eq!(effective.entries[0].instruction_id, row);
    // The row keeps where it came from, as an approved Space instruction does.
    let stored = doc
        .overlay_row(mast_proto::user_config::KIND_USER_INSTRUCTIONS, &row)
        .unwrap();
    assert_eq!(stored.fields.get("sourceProposalId"), Some(&serde_json::json!(proposal)));
    let provenance = stored.fields.get("provenance").expect("provenance");
    assert_eq!(provenance["chatId"], serde_json::json!("c1"));
    assert_eq!(provenance["excerpt"], serde_json::json!("Use the desktop for builds."));
    // A replay writes nothing new.
    let again = apply(&mut doc, approve(&proposal, "a-1", "Use the desktop for builds.")).unwrap();
    assert_eq!(again.instruction_id, Some(row));
    assert_eq!(doc.user_instructions(false).len(), 1);
}

#[test]
fn instruction_revision_mast_global_proposal_over_budget_is_refused() {
    let (mut doc, _, _) = fixture("dev-a", "dev-a");
    for i in 0..mast_global_limits::MAX_ENTRIES {
        global(&mut doc, &format!("g-{i}"), "Global rule").unwrap();
    }
    let proposal = propose_global(&mut doc, "p-1", "One more.");
    let error = apply(&mut doc, approve(&proposal, "a-1", "One more.")).unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::LimitExceeded);
    assert!(error.message.contains("Mast-global"), "{}", error.message);
    assert_eq!(doc.user_instructions(false).len(), mast_global_limits::MAX_ENTRIES);
    assert_eq!(doc.instruction_proposal(&proposal).unwrap().status, InstructionProposalStatus::Pending);
}

#[test]
fn instruction_revision_mast_global_merged_over_budget_is_clamped_never_failing() {
    // Two devices each stay within the budget offline; merged they are over
    // it. Launches and refreshes never fail: both devices keep the same
    // leading 16 in (orderKey, id) order and carry a warning.
    let (mut b_doc, _, item_b) = fixture("dev-b", "dev-b");
    let mut a_doc = RegistryDoc::new("dev-a");
    let mut server = HashMap::new();
    let mut seq = 0u64;
    server_round(&mut server, &mut seq, &mut [&mut a_doc, &mut b_doc]);
    global(&mut b_doc, "g-b0", "B rule 0.").unwrap();
    let running = revision(&mut b_doc, "r-1", &item_b, None, true).unwrap();
    select(&mut b_doc, "s-1", &running);
    server_round(&mut server, &mut seq, &mut [&mut a_doc, &mut b_doc]);
    for i in 1..9 {
        global(&mut b_doc, &format!("g-b{i}"), &format!("B rule {i}.")).unwrap();
    }
    for i in 0..9 {
        global(&mut a_doc, &format!("g-a{i}"), &format!("A rule {i}.")).unwrap();
    }
    // A has its 9 and B's first; B has its 9: each within the budget.
    assert_eq!(a_doc.user_instructions(false).len(), 10);
    assert_eq!(b_doc.user_instructions(false).len(), 9);
    server_round(&mut server, &mut seq, &mut [&mut a_doc, &mut b_doc]);
    assert_eq!(b_doc.user_instructions(false).len(), 18);

    // The view on both devices: 16 kept, the same ones, with a warning.
    let on_b = b_doc.effective_instructions_of(&item_b).unwrap();
    let on_a = a_doc.effective_instructions_of(&item_b).unwrap();
    assert_eq!(on_b.mast_global_entry_count as usize, mast_global_limits::MAX_ENTRIES);
    assert_eq!(on_b.entries, on_a.entries);
    assert!(on_b.within_budget, "{:?}", on_b.budget_error);
    let warning = on_b.mast_global_warning.clone().expect("warned");
    assert!(warning.contains("The last 2 instructions"), "{warning}");

    // The running chat's refresh and a new launch both succeed.
    let DirectiveRefresh::Needed { mast_global_key, .. } = b_doc.directive_refresh("c1", NOW, true)
    else {
        panic!("the merged list is new to the running chat");
    };
    let refreshed = refresh(&mut b_doc, "r-2").expect("refreshed, not failed");
    let refreshed_body = body(&b_doc, &refreshed);
    assert_eq!(verify_revision_body(&refreshed_body), Ok(()));
    assert_eq!(refreshed_body.mast_global_warning.as_deref(), Some(warning.as_str()));
    let global_ids: Vec<_> = refreshed_body
        .entries
        .iter()
        .filter(|e| e.source_kind == InstructionSourceKind::MastGlobal)
        .map(|e| e.instruction_id.clone())
        .collect();
    let view_ids: Vec<_> = on_b.entries.iter().map(|e| e.instruction_id.clone()).collect();
    assert_eq!(global_ids, view_ids[..mast_global_limits::MAX_ENTRIES]);
    assert_eq!(mast_global_key, Some(mast_proto::mast_global_content_key(&refreshed_body.entries)));
    let launch = revision(&mut b_doc, "r-3", &item_b, None, true).unwrap();
    assert_eq!(body(&b_doc, &launch).entries, refreshed_body.entries);
    // Once applied, the chat is not refreshed again on every send.
    assert_eq!(b_doc.directive_refresh("c1", NOW, true), DirectiveRefresh::NotNeeded);

    // Writes that grow the list stay refused; archiving one passes.
    let error = global(&mut b_doc, "g-more", "More.").unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::LimitExceeded);
    let first = b_doc.user_instructions(false)[0].id.clone();
    b_doc
        .update_user_instruction(
            &UpdateUserInstructionParams { id: first, archived: Some(true), ..Default::default() },
            &user("dev-b"),
            NOW,
        )
        .unwrap();
}
