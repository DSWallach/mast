use std::collections::HashMap;

use mast_proto::{ChatIndicator, LaunchRole, StandingRole, StandingRoleKind, StandingRoleState};

use super::*;
use crate::work_outline::store::{fixture_ids::*, fixture_snapshot};
use GuideKind::{Continue, Last, Tee};

fn role(kind: StandingRoleKind, scope: &str, chat: &str) -> StandingRole {
    StandingRole {
        id: mast_proto::standing_role_id(kind, scope),
        role: kind,
        scope_item_id: scope.into(),
        current_chat_id: Some(chat.to_owned()),
        chain: vec![chat.to_owned()],
        fallback_chain: Vec::new(),
        state: StandingRoleState::Idle,
        worker_model: None,
        read_only: None,
        disabled_at_ms: None,
    }
}

fn chat(id: &str, parent: Option<&str>, title: &str, status: ChatIndicator) -> OutlineChat {
    OutlineChat {
        id: id.into(),
        space_id: Some("s".into()),
        parent_chat_id: parent.map(str::to_owned),
        title: title.into(),
        status,
        archived: false,
        stale: false,
        branch: None,
        harness: None,
        pr_number: None,
        visible: true,
        activity: 0,
        tool_failures: None,
        launch_role: None,
    }
}

/// Manager on the project, a Lead on its item, a Coordinator on the item's
/// child, and a reviewer the Lead started (launch role "reviewer").
fn three_levels() -> (WorkOutlineSnapshot, Vec<OutlineChat>) {
    let mut snapshot = fixture_snapshot("s");
    snapshot.standing_roles = vec![
        role(StandingRoleKind::Manager, LAUNCH, "c-manager"),
        role(StandingRoleKind::Lead, API, "c-lead"),
        role(StandingRoleKind::Coordinator, API_AUTH, "c-coord"),
    ];
    let chats = vec![
        chat("c-manager", None, "Launch manager", ChatIndicator::Idle),
        chat("c-lead", Some("c-manager"), "API lead", ChatIndicator::Working),
        chat("c-coord", Some("c-lead"), "Auth coordinator", ChatIndicator::Idle),
        chat("c-review", Some("c-lead"), "Check the API", ChatIndicator::Working),
        chat("c-worker", Some("c-lead"), "Write the parser", ChatIndicator::Working),
    ];
    (snapshot, chats)
}

/// A proto chat row carrying `role` as its launch role.
fn launched(id: &str, role: Option<LaunchRole>) -> mast_proto::Chat {
    let mut chat: mast_proto::Chat = serde_json::from_value(serde_json::json!({
        "id": id, "deviceId": "d", "archived": false, "createdAt": "2026-12-03T00:00:00Z",
    }))
    .unwrap();
    chat.launch_role = role;
    chat
}

/// The tree roles of the fixture chats, built from their launch roles.
fn launch_roles(pairs: &[(&str, LaunchRole)]) -> HashMap<String, TreeRole> {
    let rows: Vec<_> = pairs.iter().map(|(id, role)| launched(id, Some(*role))).collect();
    launch_role_map(&rows)
}

fn review_roles() -> HashMap<String, TreeRole> {
    launch_roles(&[("c-review", LaunchRole::Reviewer)])
}

#[test]
fn details_role_tree_draws_connectors_to_depth_three() {
    let (snapshot, chats) = three_levels();
    let nodes = role_tree_nodes(&snapshot, API, &[], &chats, &review_roles(), Some("c-lead"));
    let shape: Vec<_> = nodes.iter().map(|node| (node.depth, node.role)).collect();
    assert_eq!(
        shape,
        [(0, TreeRole::Manager), (1, TreeRole::Lead), (2, TreeRole::Reviewer), (2, TreeRole::Coordinator)],
        "Manager > Lead > its Reviewer and Coordinator; a plain worker chat is not a role"
    );
    assert!(nodes[1].is_self, "the Lead's chat is the one the tab sits beside");
    assert_eq!(nodes[2].chat_id.as_deref(), Some("c-review"), "a node opens its chat");

    let depths: Vec<usize> = nodes.iter().map(|node| node.depth).collect();
    assert_eq!(
        connector_guides(&depths),
        vec![vec![], vec![Some(Last)], vec![None, Some(Tee)], vec![None, Some(Last)]],
        "the root has no elbow; each child elbows into its parent's column"
    );
}

#[test]
fn connector_lines_continue_past_a_deeper_subtree() {
    // Manager > Lead A > Coordinator, then Lead B: Lead A's column line runs
    // past the Coordinator down to Lead B.
    assert_eq!(
        connector_guides(&[0, 1, 2, 1]),
        vec![vec![], vec![Some(Tee)], vec![Some(Continue), Some(Last)], vec![Some(Last)]]
    );
    assert_eq!(connector_guides(&[0, 0]), vec![Vec::<Option<GuideKind>>::new(), vec![]], "two roots have no connectors");
}

#[test]
fn the_tree_stops_at_three_levels() {
    let (mut snapshot, mut chats) = three_levels();
    // A reviewer under the Coordinator would be a fourth level.
    chats.push(chat("c-deep", Some("c-coord"), "Reviewer for auth", ChatIndicator::Idle));
    snapshot.standing_roles.push(role(StandingRoleKind::Lead, API_AUTH, "c-auth-lead"));
    let roles = launch_roles(&[("c-review", LaunchRole::Reviewer), ("c-deep", LaunchRole::Reviewer)]);
    let nodes = role_tree_nodes(&snapshot, API, &[], &chats, &roles, None);
    assert!(nodes.iter().all(|node| node.depth < MAX_DEPTH));
    assert!(!nodes.iter().any(|node| node.chat_id.as_deref() == Some("c-deep")));
}

#[test]
fn reviewer_and_verifier_come_from_the_launch_role() {
    assert_eq!(tree_role_for_launch(LaunchRole::Reviewer), Some(TreeRole::Reviewer));
    assert_eq!(tree_role_for_launch(LaunchRole::Verifier), Some(TreeRole::Verifier));
    assert_eq!(tree_role_for_launch(LaunchRole::Worker), None, "a worker is not a tree role");
    assert_eq!(tree_role_for_launch(LaunchRole::Unknown), None, "nor is a role from a newer peer");

    let (snapshot, mut chats) = three_levels();
    let titled = chat("c-titled", Some("c-lead"), "Review work/api", ChatIndicator::Working);
    chats.push(titled);
    let roles = launch_roles(&[("c-review", LaunchRole::Reviewer), ("c-verify", LaunchRole::Verifier), ("c-worker", LaunchRole::Worker)]);
    chats.push(chat("c-verify", Some("c-lead"), "Run the release checks", ChatIndicator::Idle));
    let nodes = role_tree_nodes(&snapshot, API, &[], &chats, &roles, None);
    let found = |id: &str| nodes.iter().find(|node| node.chat_id.as_deref() == Some(id)).map(|node| node.role);
    assert_eq!(found("c-review"), Some(TreeRole::Reviewer));
    assert_eq!(found("c-verify"), Some(TreeRole::Verifier));
    assert_eq!(found("c-titled"), None, "a title alone does not make a reviewer");
    assert_eq!(roles.len(), 2, "only Reviewer and Verifier launch roles map to tree roles");
    assert!(launch_role_map(&[launched("c-old", None)]).is_empty(), "a chat launched before roles were stored has none");

    chats.iter_mut().find(|chat| chat.id == "c-review").unwrap().archived = true;
    let nodes = role_tree_nodes(&snapshot, API, &[], &chats, &roles, None);
    assert!(!nodes.iter().any(|node| node.role == TreeRole::Reviewer), "an archived reviewer leaves the tree");
}

#[test]
fn a_standing_reviewer_or_verifier_is_a_leaf_under_its_nearest_role() {
    let (mut snapshot, mut chats) = three_levels();
    // A Reviewer on the Lead's own item sits one level under the Lead.
    snapshot.standing_roles.push(role(StandingRoleKind::Reviewer, API, "c-rev-standing"));
    chats.push(chat("c-rev-standing", Some("c-lead"), "Review the API", ChatIndicator::Idle));
    // A Verifier on an item with no Manager, Lead or Coordinator sits level
    // with where that role would be: under the Lead above.
    snapshot.standing_roles.retain(|role| role.role != StandingRoleKind::Coordinator);
    snapshot.standing_roles.push(role(StandingRoleKind::Verifier, API_AUTH, "c-ver-standing"));
    chats.push(chat("c-ver-standing", Some("c-lead"), "Verify auth", ChatIndicator::Idle));
    let nodes = role_tree_nodes(&snapshot, API, &[], &chats, &HashMap::new(), None);
    let found = |id: &str| {
        nodes.iter().filter(|node| node.chat_id.as_deref() == Some(id)).map(|node| (node.depth, node.role)).collect::<Vec<_>>()
    };
    assert_eq!(found("c-lead"), [(1, TreeRole::Lead)]);
    assert_eq!(found("c-rev-standing"), [(2, TreeRole::Reviewer)], "under the item's Lead, shown once");
    assert_eq!(found("c-ver-standing"), [(2, TreeRole::Verifier)], "under the Lead above, never a level of its own");

    chats.iter_mut().find(|chat| chat.id == "c-rev-standing").unwrap().archived = true;
    let nodes = role_tree_nodes(&snapshot, API, &[], &chats, &HashMap::new(), None);
    assert!(
        !nodes.iter().any(|node| node.chat_id.as_deref() == Some("c-rev-standing")),
        "an archived holder has left its item, though the registry still names it"
    );
    assert!(nodes.iter().any(|node| node.role == TreeRole::Verifier), "the live Verifier stays");
}

#[test]
fn a_failing_or_reviewing_node_needs_attention() {
    let (snapshot, mut chats) = three_levels();
    let nodes = role_tree_nodes(&snapshot, API, &[], &chats, &review_roles(), None);
    let reviewer = nodes.iter().find(|node| node.role == TreeRole::Reviewer).unwrap();
    assert!(reviewer.review_due(), "a working reviewer means a review is due");
    assert!(!nodes.iter().any(RoleTreeNode::needs_attention));

    chats.iter_mut().find(|chat| chat.id == "c-coord").unwrap().status = ChatIndicator::Errored;
    let nodes = role_tree_nodes(&snapshot, API, &[], &chats, &review_roles(), None);
    let coordinator = nodes.iter().find(|node| node.role == TreeRole::Coordinator).unwrap();
    assert_eq!(coordinator.state, "failing");
    assert!(coordinator.needs_attention());

    let mut digest = mast_proto::LeadDigest::from_report(API, "c-lead", "Stuck on auth.");
    digest.blockers = vec!["token refresh".into()];
    let nodes = role_tree_nodes(&snapshot, API, &[digest], &chats, &review_roles(), None);
    assert_eq!(nodes.iter().find(|node| node.role == TreeRole::Lead).unwrap().blockers, 1);
}

#[test]
fn each_role_takes_its_role_colours_entry() {
    use mast_theme::RoleColorKey;
    assert_eq!(TreeRole::Manager.color_key(), Some(RoleColorKey::ProjectManager));
    assert_eq!(TreeRole::Lead.color_key(), Some(RoleColorKey::Lead));
    assert_eq!(TreeRole::Coordinator.color_key(), Some(RoleColorKey::Coordinator));
    assert_eq!(TreeRole::Reviewer.color_key(), Some(RoleColorKey::Reviewer));
    assert_eq!(TreeRole::Verifier.color_key(), Some(RoleColorKey::Verifier));
    assert_eq!(TreeRole::Worker.color_key(), Some(RoleColorKey::Worker));
    assert_eq!(TreeRole::SpaceManager.color_key(), Some(RoleColorKey::SpaceManager));
    assert_eq!(TreeRole::Assistant.color_key(), None);
}
