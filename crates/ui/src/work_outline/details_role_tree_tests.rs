use mast_proto::{ChatIndicator, StandingRole, StandingRoleKind, StandingRoleState};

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
    }
}

/// Manager on the project, a Lead on its item, a Coordinator on the item's
/// child, and a reviewer the Lead started.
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
        chat("c-review", Some("c-lead"), "Review work/api", ChatIndicator::Working),
        chat("c-worker", Some("c-lead"), "Write the parser", ChatIndicator::Working),
    ];
    (snapshot, chats)
}

#[test]
fn details_role_tree_draws_connectors_to_depth_three() {
    let (snapshot, chats) = three_levels();
    let nodes = role_tree_nodes(&snapshot, API, &[], &chats, Some("c-lead"));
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
    let nodes = role_tree_nodes(&snapshot, API, &[], &chats, None);
    assert!(nodes.iter().all(|node| node.depth < MAX_DEPTH));
    assert!(!nodes.iter().any(|node| node.chat_id.as_deref() == Some("c-deep")));
}

#[test]
fn reviewer_and_verifier_come_from_the_chat_role_marker() {
    assert_eq!(chat_role_marker("Review work/mui-t6"), Some(TreeRole::Reviewer));
    assert_eq!(chat_role_marker("Reviewer: Sonnet"), Some(TreeRole::Reviewer));
    assert_eq!(chat_role_marker("Verifier for 0.3.2"), Some(TreeRole::Verifier));
    assert_eq!(chat_role_marker("Verify the release"), Some(TreeRole::Verifier));
    assert_eq!(chat_role_marker("Reviews are due"), None, "a marker is a whole word");
    assert_eq!(chat_role_marker("Fix the review bug"), None, "a marker starts the title");

    let (snapshot, mut chats) = three_levels();
    chats.iter_mut().find(|chat| chat.id == "c-review").unwrap().archived = true;
    let nodes = role_tree_nodes(&snapshot, API, &[], &chats, None);
    assert!(!nodes.iter().any(|node| node.role == TreeRole::Reviewer), "an archived reviewer leaves the tree");
}

#[test]
fn a_failing_or_reviewing_node_needs_attention() {
    let (snapshot, mut chats) = three_levels();
    let nodes = role_tree_nodes(&snapshot, API, &[], &chats, None);
    let reviewer = nodes.iter().find(|node| node.role == TreeRole::Reviewer).unwrap();
    assert!(reviewer.review_due(), "a working reviewer means a review is due");
    assert!(!nodes.iter().any(RoleTreeNode::needs_attention));

    chats.iter_mut().find(|chat| chat.id == "c-coord").unwrap().status = ChatIndicator::Errored;
    let nodes = role_tree_nodes(&snapshot, API, &[], &chats, None);
    let coordinator = nodes.iter().find(|node| node.role == TreeRole::Coordinator).unwrap();
    assert_eq!(coordinator.state, "failing");
    assert!(coordinator.needs_attention());

    let mut digest = mast_proto::LeadDigest::from_report(API, "c-lead", "Stuck on auth.");
    digest.blockers = vec!["token refresh".into()];
    let nodes = role_tree_nodes(&snapshot, API, &[digest], &chats, None);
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
    assert_eq!(TreeRole::Assistant.color_key(), None);
}
