//! Reviewer and Verifier: leaf check roles, one of each per item, under the
//! item's nearest live Manager, Lead or Coordinator, outside every cap.

use super::*;
use mast_proto::StandingRoleKind::{Reviewer, Verifier};

async fn start_check(
    rig: &Rig,
    kind: mast_proto::StandingRoleKind,
    item: &str,
    op: &str,
    parent: Option<&str>,
) -> Result<String, WorkOutlineError> {
    start_check_in(rig, kind, item, op, parent, None).await
}

/// [`start_check`] asking for `sandbox` (else the rig's workspace-write on Auto).
async fn start_check_in(
    rig: &Rig,
    kind: mast_proto::StandingRoleKind,
    item: &str,
    op: &str,
    parent: Option<&str>,
    sandbox: Option<SandboxLevel>,
) -> Result<String, WorkOutlineError> {
    let mut p = params(rig, op, &format!("Check this slice {op}"));
    p.work_item_id = item.into();
    p.parent_chat_id = parent.map(str::to_owned);
    p.standing_role = Some(kind);
    if let Some(sandbox) = sandbox {
        p.config.as_mut().unwrap().sandbox = sandbox;
    }
    let chat = launch(rig, &p).await?.chat_id;
    wait_for(|| rig.core.workspace.standing_role_chat(kind, item).as_deref() == Some(chat.as_str()), "check role holder").await;
    Ok(chat)
}

fn first_prompt(rig: &Rig, op: &str) -> String {
    let marker = format!("Check this slice {op}");
    rig.mock.turns().into_iter().find(|turn| turn.prompt.contains(&marker)).map(|turn| turn.prompt).unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn reviewer_and_verifier_sit_under_the_nearest_role_one_of_each() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    let leaf = lead_item(&rig, "Leaf", Some(&slice), json!({})).await;
    // Rule 4: only the nearest live role (the Lead here) is the parent.
    for parent in [Some(manager.as_str()), None] {
        let refused = start_check(&rig, Reviewer, &leaf, "reviewer-wrong-parent", parent).await.unwrap_err();
        assert!(refused.message.contains("nearest live Manager, Lead or Coordinator"), "{}", refused.message);
    }
    let reviewer = start_check(&rig, Reviewer, &leaf, "reviewer", Some(&lead)).await.unwrap();
    // Rule 6: workspace-write, with the no-commit role text. The request was
    // workspace-write on Auto: Auto would run full access, so it is dropped.
    let config = rig.core.workspace.chat(&reviewer).unwrap().unwrap().config.unwrap();
    assert_eq!((config.sandbox, config.auto_approve), (SandboxLevel::WorkspaceWrite, false));
    wait_for(|| !first_prompt(&rig, "reviewer").is_empty(), "the Reviewer's first turn").await;
    assert!(first_prompt(&rig, "reviewer").contains("Never commit, push, merge"), "{}", first_prompt(&rig, "reviewer"));
    // Rule 3: one Reviewer per item; a Verifier sits beside it.
    let second = start_check(&rig, Reviewer, &leaf, "reviewer-2", Some(&lead)).await.unwrap_err();
    assert!(second.message.contains("This item already has a Reviewer"), "{}", second.message);
    let verifier = start_check(&rig, Verifier, &leaf, "verifier", Some(&lead)).await.unwrap();
    wait_for(|| !first_prompt(&rig, "verifier").is_empty(), "the Verifier's first turn").await;
    assert!(first_prompt(&rig, "verifier").contains("normal build admission"));
    let second = start_check(&rig, Verifier, &leaf, "verifier-2", Some(&lead)).await.unwrap_err();
    assert!(second.message.contains("This item already has a Verifier"), "{}", second.message);
    // Rule 2: nothing can be set under a check role.
    let nested = lead_item(&rig, "Nested", Some(&leaf), json!({})).await;
    for leaf_parent in [&reviewer, &verifier] {
        let refused = start_role(&rig, Lead, &nested, &format!("under-{leaf_parent}"), Some(leaf_parent)).await.unwrap_err();
        assert!(refused.message.contains("Nothing can be set under a Reviewer, Verifier or Coordinator"), "{}", refused.message);
    }
    // An archived Reviewer frees the item for a new one.
    rig.core.workspace.set_chat_archived(&reviewer, true).unwrap();
    let again = start_check(&rig, Reviewer, &leaf, "reviewer-3", Some(&lead)).await.unwrap();
    assert_ne!(again, reviewer);
    assert_eq!(parent_of(&rig, &again).as_deref(), Some(lead.as_str()));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn check_roles_take_no_worker_sub_role_or_project_slot() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    // On the Lead's own item: the Lead is the item's nearest role.
    start_check(&rig, Reviewer, &slice, "slice-reviewer", Some(&lead)).await.unwrap();
    start_check(&rig, Verifier, &slice, "slice-verifier", Some(&lead)).await.unwrap();
    // Rule 5: the Lead still runs its full six Workers.
    for n in 0..mast_proto::MAX_WORKERS_PER_LEAD {
        let item = lead_item(&rig, &format!("Work {n}"), Some(&slice), json!({})).await;
        start_worker(&rig, &item, &format!("worker-{n}"), &lead).await.unwrap();
    }
    let extra = lead_item(&rig, "Work extra", Some(&slice), json!({})).await;
    let refused = start_worker(&rig, &extra, "worker-extra", &lead).await.unwrap_err();
    assert!(refused.message.contains("Workers"), "{}", refused.message);
    // And the project still has room for its other three item roles.
    for n in 0..(mast_proto::MAX_LEADS_PER_PROJECT - 1) {
        let item = lead_item(&rig, &format!("Other {n}"), None, json!({})).await;
        start_check(&rig, Reviewer, &item, &format!("other-reviewer-{n}"), Some(&manager)).await.unwrap();
        start_lead(&rig, &item, &format!("other-lead-{n}"), Some(&manager)).await.unwrap();
    }
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_coordinator_takes_a_reviewer_but_no_sub_role() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Coordinated", None, json!({})).await;
    let coordinator = start_role(&rig, Coordinator, &slice, "coordinator", Some(&manager)).await.unwrap();
    let leaf = lead_item(&rig, "Leaf", Some(&slice), json!({})).await;
    let refused = start_check(&rig, Reviewer, &leaf, "reviewer-manager", Some(&manager)).await.unwrap_err();
    assert!(refused.message.contains("nearest live"), "{}", refused.message);
    let reviewer = start_check(&rig, Reviewer, &leaf, "reviewer", Some(&coordinator)).await.unwrap();
    assert_eq!(parent_of(&rig, &reviewer).as_deref(), Some(coordinator.as_str()));
    rig.core.shutdown().await;
}

fn sandbox_of(rig: &Rig, chat: &str) -> (SandboxLevel, bool) {
    let config = rig.core.workspace.chat(chat).unwrap().unwrap().config.unwrap();
    (config.sandbox, config.auto_approve)
}

/// A Reviewer is never wider than its parent allows a child, on launch and
/// on adopt: Auto is resolved and dropped, and a read-only Manager (not a
/// Lead, whose read-only cap is workspace-write) keeps it read-only. A
/// read-only request is never widened.
#[tokio::test(flavor = "multi_thread")]
async fn a_reviewer_is_never_wider_than_its_parent_on_launch_or_adopt() {
    let (rig, manager) = lead_rig().await;
    let mut read_only = rig.core.workspace.chat(&manager).unwrap().unwrap().config.unwrap();
    read_only.sandbox = SandboxLevel::ReadOnly;
    read_only.auto_approve = false;
    rig.core.workspace.set_chat_config(&manager, &read_only).unwrap();
    // Launch: the item's nearest role is the read-only Manager.
    let launched = lead_item(&rig, "Launched check", None, json!({})).await;
    let reviewer = start_check(&rig, Reviewer, &launched, "ro-parent-reviewer", Some(&manager)).await.unwrap();
    assert_eq!(sandbox_of(&rig, &reviewer), (SandboxLevel::ReadOnly, false), "launch narrows to the parent");
    // Adopt: an ordinary workspace-write chat on Auto is narrowed before it
    // takes the role.
    let adopted_item = lead_item(&rig, "Adopted check", None, json!({})).await;
    let chat = ordinary_chat(&rig, "ro-parent-ordinary").await;
    assert_eq!(sandbox_of(&rig, &chat), (SandboxLevel::WorkspaceWrite, true));
    adopt_item_role(&rig, &adopted_item, &chat, "reviewer", "ro-parent-adopt").await.unwrap();
    assert_eq!(rig.core.workspace.standing_role_chat(Reviewer, &adopted_item).as_deref(), Some(chat.as_str()));
    assert_eq!(sandbox_of(&rig, &chat), (SandboxLevel::ReadOnly, false), "adopt narrows to the parent");
    // Under a Lead, read-only asked stays read-only.
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    let asked = start_check_in(&rig, Reviewer, &slice, "ro-request", Some(&lead), Some(SandboxLevel::ReadOnly)).await.unwrap();
    assert_eq!(sandbox_of(&rig, &asked), (SandboxLevel::ReadOnly, false), "a read-only request is never widened");
    rig.core.shutdown().await;
}

/// A Reviewer or Verifier starts no Worker or child chat, whatever role it
/// reports to: under a Manager too, where no Lead is above it.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_role_under_a_manager_starts_no_worker() {
    let (rig, manager) = lead_rig().await;
    let item = lead_item(&rig, "Checked", None, json!({})).await;
    let reviewer = start_check(&rig, Reviewer, &item, "reviewer", Some(&manager)).await.unwrap();
    let verifier = start_check(&rig, Verifier, &item, "verifier", Some(&manager)).await.unwrap();
    for parent in [&reviewer, &verifier] {
        let refused = start_worker(&rig, &item, &format!("worker-under-{parent}"), parent).await.unwrap_err();
        assert!(refused.message.contains("Nothing can be set under a Reviewer, Verifier or Coordinator"), "{}", refused.message);
    }
    // The Manager itself still starts Workers.
    start_worker(&rig, &item, "worker-under-manager", &manager).await.unwrap();
    rig.core.shutdown().await;
}

/// A Reviewer's hand-off successor carries no standing role of its own on
/// launch, yet it is narrowed like the Reviewer: a wider stored config on the
/// predecessor (workspace-write on Auto) does not reach it under a read-only
/// Manager.
#[tokio::test(flavor = "multi_thread")]
async fn a_reviewer_hand_off_successor_is_never_wider_than_its_parent() {
    let (rig, manager) = lead_rig().await;
    let mut read_only = rig.core.workspace.chat(&manager).unwrap().unwrap().config.unwrap();
    read_only.sandbox = SandboxLevel::ReadOnly;
    read_only.auto_approve = false;
    rig.core.workspace.set_chat_config(&manager, &read_only).unwrap();
    // A Verifier's successor is capped the same way, though it has no
    // workspace-write ceiling of its own.
    for (kind, name) in [(Reviewer, "reviewer"), (Verifier, "verifier")] {
        let item = lead_item(&rig, &format!("Handed {name}"), None, json!({})).await;
        let holder = start_check(&rig, kind, &item, name, Some(&manager)).await.unwrap();
        settle(&rig, &holder).await;
        // The predecessor's stored config is wider than its parent allows.
        let mut wide = rig.core.workspace.chat(&holder).unwrap().unwrap().config.unwrap();
        wide.sandbox = SandboxLevel::DangerFullAccess;
        wide.auto_approve = true;
        rig.core.workspace.set_chat_config(&holder, &wide).unwrap();
        rig.client
            .call(methods::HAND_OFF_ORCHESTRATOR, json!({ "chatId": holder, "summary": "Continue the check", "operationId": format!("{name}-handoff") }))
            .await
            .unwrap();
        wait_for(|| rig.core.workspace.standing_role_chat(kind, &item).is_some_and(|chat| chat != holder), "check-role successor").await;
        let successor = rig.core.workspace.standing_role_chat(kind, &item).unwrap();
        assert_eq!(rig.core.workspace.chat(&successor).unwrap().unwrap().parent_chat_id.as_deref(), Some(manager.as_str()));
        assert_eq!(sandbox_of(&rig, &successor), (SandboxLevel::ReadOnly, false), "the {name} successor is narrowed to the parent");
    }
    rig.core.shutdown().await;
}

/// A Reviewer start that queued its message and stopped before adopting is
/// surfaced by the next start, which is refused with the check-role wording,
/// not the Manager's.
#[tokio::test(flavor = "multi_thread")]
async fn a_half_started_reviewer_refuses_a_second_start_in_check_role_words() {
    let (rig, manager) = lead_rig().await;
    let item = lead_item(&rig, "Half started", None, json!({})).await;
    let check = |op: &str| {
        let mut p = params(&rig, op, &format!("Check this slice {op}"));
        p.work_item_id = item.clone();
        p.parent_chat_id = Some(manager.clone());
        p.standing_role = Some(Reviewer);
        p
    };
    let launcher = service(&rig);
    launcher.inject_fault(Some(LaunchStep::RoleAdopted));
    assert!(launcher.create_chat_for_work_item(&check("half")).await.is_err(), "stops before adopting");
    launcher.inject_fault(None);
    let refused = launcher.create_chat_for_work_item(&check("second")).await.unwrap_err();
    assert!(refused.message.contains("This item already has a Reviewer"), "{}", refused.message);
    assert!(!refused.message.contains("Manager already started"), "{}", refused.message);
    assert_eq!(rig.core.workspace.standing_role_chat(Reviewer, &item).as_deref(), Some(derive_id("half", roles::CHAT).as_str()));
    rig.core.shutdown().await;
}

/// A Reviewer or Verifier is a leaf, so a chat that runs live Workers is
/// refused it: those Workers would keep their wider configs and their own
/// way to set the item's status. Once they are archived, it may take it.
#[tokio::test(flavor = "multi_thread")]
async fn a_chat_with_live_workers_cannot_become_a_reviewer_or_verifier() {
    let (rig, _manager) = lead_rig().await;
    let item = lead_item(&rig, "Checked", None, json!({})).await;
    let chat = ordinary_chat(&rig, "busy-ordinary").await;
    // A half-started Reviewer under the chat (provisional, never adopted) is
    // a check-role child, not a Worker: alone, it blocks nothing.
    let other = lead_item(&rig, "Other", None, json!({})).await;
    rig.core
        .workspace
        .create_provisional_role_chat_under(
            "half-reviewer",
            SPACE,
            None,
            rig.repo.to_string_lossy().into_owned(),
            mast_proto::standing_role_provisional_marker(Reviewer, &other, "half-op"),
            Some(chat.clone()),
        )
        .unwrap();
    let worker = "busy-worker";
    rig.core.workspace.create_chat_with_parent(worker, Some(SPACE), None, None, None, Some(chat.clone())).unwrap();
    for (role, op) in [("reviewer", "busy-reviewer"), ("verifier", "busy-verifier")] {
        let refused = adopt_item_role(&rig, &item, &chat, role, op).await.unwrap_err();
        assert!(refused.to_string().contains("This chat has live Workers"), "{refused}");
    }
    assert!(rig.core.workspace.standing_role_chat(Reviewer, &item).is_none(), "a refusal fills no slot");
    assert!(rig.core.workspace.standing_role_chat(Verifier, &item).is_none());
    assert!(rig.core.workspace.chat(&chat).unwrap().unwrap().parent_chat_id.is_none(), "a refusal moves nothing");
    // An archived Worker no longer counts.
    rig.core.workspace.set_chat_archived(worker, true).unwrap();
    adopt_item_role(&rig, &item, &chat, "reviewer", "idle-reviewer").await.unwrap();
    assert_eq!(rig.core.workspace.standing_role_chat(Reviewer, &item).as_deref(), Some(chat.as_str()));
    rig.core.shutdown().await;
}

/// An adopted Reviewer with no stored config has nothing to narrow when it
/// takes the role, so its first send is narrowed instead: the run, and the
/// config that send stamps, are no wider than the parent lets a child run,
/// whatever the send asked (workspace-write on Auto here).
#[tokio::test(flavor = "multi_thread")]
async fn an_adopted_reviewer_with_no_config_runs_its_first_send_within_its_parent() {
    let (rig, manager) = lead_rig().await;
    let mut read_only = rig.core.workspace.chat(&manager).unwrap().unwrap().config.unwrap();
    read_only.sandbox = SandboxLevel::ReadOnly;
    read_only.auto_approve = false;
    rig.core.workspace.set_chat_config(&manager, &read_only).unwrap();
    let item = lead_item(&rig, "Checked", None, json!({})).await;
    let chat = "config-less-reviewer";
    rig.core.workspace.create_chat(chat, Some(SPACE), None, None, None).unwrap();
    assert!(rig.core.workspace.chat_config(chat).is_none(), "the chat starts with no config");
    adopt_item_role(&rig, &item, chat, "reviewer", "config-less-adopt").await.unwrap();
    assert_eq!(rig.core.workspace.chat(chat).unwrap().unwrap().parent_chat_id.as_deref(), Some(manager.as_str()));

    let cwd = rig.repo.to_string_lossy().into_owned();
    queue_run(&rig, chat, "first review", &cwd);
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("first review")), "the first run").await;
    settle(&rig, chat).await;
    assert_eq!(follow_up_run(&rig, "first review").sandbox, SandboxLevel::ReadOnly, "the run is capped at the parent");
    assert_eq!(sandbox_of(&rig, chat), (SandboxLevel::ReadOnly, false), "the stamped config keeps the cap");
    rig.core.shutdown().await;
}

/// A Verifier is never wider than its parent allows a child, on adopt, at
/// dispatch and on its first send, with no workspace-write ceiling (it
/// builds): a full-access chat adopted under a read-only Manager runs
/// read-only, and under a workspace-write one runs workspace-write.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_access_chat_adopted_as_verifier_runs_within_its_parent() {
    let (rig, manager) = lead_rig().await;
    let mut parent = rig.core.workspace.chat(&manager).unwrap().unwrap().config.unwrap();
    parent.auto_approve = false;
    for (op, parent_sandbox) in [("ro", SandboxLevel::ReadOnly), ("ww", SandboxLevel::WorkspaceWrite)] {
        parent.sandbox = parent_sandbox;
        rig.core.workspace.set_chat_config(&manager, &parent).unwrap();
        let item = lead_item(&rig, &format!("Verified {op}"), None, json!({})).await;
        let chat = ordinary_chat(&rig, &format!("verifier-{op}-ordinary")).await;
        let mut full = rig.core.workspace.chat_config(&chat).unwrap();
        full.sandbox = SandboxLevel::DangerFullAccess;
        full.auto_approve = false;
        rig.core.workspace.set_chat_config(&chat, &full).unwrap();
        adopt_item_role(&rig, &item, &chat, "verifier", &format!("verifier-{op}-adopt")).await.unwrap();
        assert_eq!(sandbox_of(&rig, &chat), (parent_sandbox, false), "adopt narrows to the {op} parent");
        // A send asking for workspace-write on Auto (full access) still runs within the parent.
        let prompt = format!("verify {op}");
        let cwd = rig.repo.to_string_lossy().into_owned();
        queue_run(&rig, &chat, &prompt, &cwd);
        wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains(&prompt)), "the Verifier's run").await;
        settle(&rig, &chat).await;
        assert_eq!(follow_up_run(&rig, &prompt).sandbox, parent_sandbox, "the run is capped at the {op} parent");
    }
    rig.core.shutdown().await;
}

/// A Verifier launched, or adopted with no stored config, under a
/// read-only Manager runs read-only on its first send, and its stamped
/// config keeps the cap. (Its hand-off successor: see
/// `a_reviewer_hand_off_successor_is_never_wider_than_its_parent`.)
#[tokio::test(flavor = "multi_thread")]
async fn a_verifier_is_capped_on_launch_and_first_send() {
    let (rig, manager) = lead_rig().await;
    let mut read_only = rig.core.workspace.chat(&manager).unwrap().unwrap().config.unwrap();
    read_only.sandbox = SandboxLevel::ReadOnly;
    read_only.auto_approve = false;
    rig.core.workspace.set_chat_config(&manager, &read_only).unwrap();
    // Launch: a full-access request is capped.
    let launched = lead_item(&rig, "Launched verify", None, json!({})).await;
    let verifier = start_check_in(&rig, Verifier, &launched, "verifier-launch", Some(&manager), Some(SandboxLevel::DangerFullAccess)).await.unwrap();
    assert_eq!(sandbox_of(&rig, &verifier), (SandboxLevel::ReadOnly, false), "launch narrows to the parent");
    // Adopt with no stored config: the first send is capped and stamped.
    let item = lead_item(&rig, "Adopted verify", None, json!({})).await;
    let chat = "config-less-verifier";
    rig.core.workspace.create_chat(chat, Some(SPACE), None, None, None).unwrap();
    adopt_item_role(&rig, &item, chat, "verifier", "config-less-verifier-adopt").await.unwrap();
    let cwd = rig.repo.to_string_lossy().into_owned();
    queue_run(&rig, chat, "first verify", &cwd);
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("first verify")), "the first run").await;
    settle(&rig, chat).await;
    assert_eq!(follow_up_run(&rig, "first verify").sandbox, SandboxLevel::ReadOnly, "the run is capped at the parent");
    assert_eq!(sandbox_of(&rig, chat), (SandboxLevel::ReadOnly, false), "the stamped config keeps the cap");
    rig.core.shutdown().await;
}

/// A Verifier's hand-off successor keeps the Verifier's own reach, with no
/// workspace-write ceiling: under a full-access Manager not on Auto, a
/// predecessor stored full access stays full access, and one stored
/// workspace-write on Auto drops Auto without widening to full access.
#[tokio::test(flavor = "multi_thread")]
async fn a_verifier_hand_off_successor_keeps_its_reach_within_its_parent() {
    let (rig, manager) = lead_rig().await;
    let mut parent = rig.core.workspace.chat(&manager).unwrap().unwrap().config.unwrap();
    parent.sandbox = SandboxLevel::DangerFullAccess;
    parent.auto_approve = false;
    rig.core.workspace.set_chat_config(&manager, &parent).unwrap();
    for (op, stored, expected) in [
        ("full", (SandboxLevel::DangerFullAccess, false), (SandboxLevel::DangerFullAccess, false)),
        ("ww-auto", (SandboxLevel::WorkspaceWrite, true), (SandboxLevel::WorkspaceWrite, false)),
    ] {
        let item = lead_item(&rig, &format!("Handed verify {op}"), None, json!({})).await;
        let verifier = start_check_in(&rig, Verifier, &item, &format!("verifier-{op}"), Some(&manager), Some(SandboxLevel::ReadOnly)).await.unwrap();
        settle(&rig, &verifier).await;
        let mut config = rig.core.workspace.chat(&verifier).unwrap().unwrap().config.unwrap();
        (config.sandbox, config.auto_approve) = stored;
        rig.core.workspace.set_chat_config(&verifier, &config).unwrap();
        rig.client
            .call(methods::HAND_OFF_ORCHESTRATOR, json!({ "chatId": verifier, "summary": "Continue verifying", "operationId": format!("verifier-{op}-handoff") }))
            .await
            .unwrap();
        wait_for(|| rig.core.workspace.standing_role_chat(Verifier, &item).is_some_and(|chat| chat != verifier), "Verifier successor").await;
        let successor = rig.core.workspace.standing_role_chat(Verifier, &item).unwrap();
        assert_eq!(rig.core.workspace.chat(&successor).unwrap().unwrap().parent_chat_id.as_deref(), Some(manager.as_str()));
        assert_eq!(sandbox_of(&rig, &successor), expected, "the {op} Verifier's successor");
    }
    rig.core.shutdown().await;
}
