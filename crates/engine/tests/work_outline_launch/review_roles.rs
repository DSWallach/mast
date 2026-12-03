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
    let mut p = params(rig, op, &format!("Check this slice {op}"));
    p.work_item_id = item.into();
    p.parent_chat_id = parent.map(str::to_owned);
    p.standing_role = Some(kind);
    // A Reviewer asked for read-only is narrowed to workspace-write.
    if let Some(config) = p.config.as_mut() {
        config.sandbox = SandboxLevel::ReadOnly;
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
    // Rule 6: workspace-write, with the no-commit role text.
    assert_eq!(rig.core.workspace.chat(&reviewer).unwrap().unwrap().config.unwrap().sandbox, SandboxLevel::WorkspaceWrite);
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
