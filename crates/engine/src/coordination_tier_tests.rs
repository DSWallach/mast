//! Reviewer and Verifier policy, and the nearest-Manager depth rule (FIX A).

use std::collections::HashMap;

use super::*;
use StandingRoleKind::{Coordinator, Lead, Manager, Reviewer, Verifier};

type Tree = HashMap<&'static str, ChatNode>;

fn tree(rows: &[(&'static str, Option<&str>, Option<StandingRoleKind>)]) -> Tree {
    rows.iter()
        .map(|(id, parent, role)| (*id, ChatNode { parent: parent.map(str::to_owned), role: *role, remote_parent: false }))
        .collect()
}

fn lookup(tree: &Tree) -> impl Fn(&str) -> Option<ChatNode> + '_ {
    |id| tree.get(id).cloned()
}

/// FIX A: a Manager whose own parent is a role chat is depth 0 again, so it
/// still runs a full tier: Lead (1) → sub-role Lead or Coordinator (2) →
/// Worker (3), and nothing deeper.
#[test]
fn a_manager_under_a_role_chat_still_gets_a_full_tier() {
    let t = tree(&[
        ("root", None, Some(Manager)),
        ("x", Some("root"), Some(Lead)),
        ("m2", Some("x"), Some(Manager)),
        ("l1", Some("m2"), Some(Lead)),
        ("l2", Some("l1"), Some(Lead)),
        ("c", Some("l1"), Some(Coordinator)),
        ("w", Some("c"), None),
    ]);
    let node = lookup(&t);
    assert_eq!(check_role_parent(Some("m2"), &node), Ok(()));
    // Before the fix the chain ran on through `x` and `root`, so this sub-role
    // counted depth 4 and was refused.
    assert_eq!(check_role_parent(Some("l1"), &node), Ok(()));
    assert_eq!(check_worker_parent("c", &node, 0), Ok(Some("c".into())));
    assert_eq!(check_worker_parent("l2", &node, 0), Ok(Some("l2".into())));
    // The third role level is still over the limit.
    assert_eq!(check_role_parent(Some("l2"), &node), Err(LeadRefusal::TooDeep { depth: 4 }));
    assert_eq!(check_worker_parent("w", &node, 0), Err(LeadRefusal::TooDeep { depth: 4 }));
}

#[test]
fn nothing_can_be_set_under_a_reviewer_verifier_or_coordinator() {
    let t = tree(&[
        ("m", None, Some(Manager)),
        ("l", Some("m"), Some(Lead)),
        ("r", Some("l"), Some(Reviewer)),
        ("v", Some("l"), Some(Verifier)),
        ("c", Some("m"), Some(Coordinator)),
    ]);
    let node = lookup(&t);
    for leaf in ["r", "v"] {
        assert_eq!(check_role_parent(Some(leaf), &node), Err(LeadRefusal::CheckRoleHasNoSubRoles));
        assert_eq!(check_check_role_parent(Some(leaf), Some(leaf), &node), Err(LeadRefusal::CheckRoleHasNoSubRoles));
    }
    assert_eq!(check_role_parent(Some("c"), &node), Err(LeadRefusal::CoordinatorHasNoSubRoles));
    for refusal in [LeadRefusal::CheckRoleHasNoSubRoles, LeadRefusal::CoordinatorHasNoSubRoles] {
        assert!(refusal.to_string().starts_with(LEAF_REFUSAL), "{refusal}");
    }
    assert!(LeadRefusal::CoordinatorHasNoSubRoles.to_string().contains("A Coordinator cannot start sub-roles"));
}

#[test]
fn a_check_role_reports_to_the_nearest_live_role_only() {
    let t = tree(&[("m", None, Some(Manager)), ("l", Some("m"), Some(Lead)), ("c", Some("m"), Some(Coordinator))]);
    let node = lookup(&t);
    // Any of the three role kinds can be the parent, and only the nearest one.
    for parent in ["m", "l", "c"] {
        assert_eq!(check_check_role_parent(Some(parent), Some(parent), &node), Ok(()));
    }
    assert_eq!(check_check_role_parent(Some("m"), Some("l"), &node), Err(LeadRefusal::CheckRoleParent));
    assert_eq!(check_check_role_parent(None, Some("l"), &node), Err(LeadRefusal::CheckRoleParent));
    assert_eq!(check_check_role_parent(Some("m"), None, &node), Err(LeadRefusal::CheckRoleParent));
}

#[test]
fn a_second_reviewer_or_verifier_is_refused_by_name() {
    assert_eq!(LeadRefusal::CheckRoleTaken { kind: Reviewer }.to_string(), "This item already has a Reviewer");
    assert_eq!(LeadRefusal::CheckRoleTaken { kind: Verifier }.to_string(), "This item already has a Verifier");
}

fn snap(items: &[(&str, Option<&str>)]) -> WorkOutlineSnapshot {
    let mut snapshot = WorkOutlineSnapshot::default();
    for (id, parent) in items {
        snapshot.items.push(
            serde_json::from_value(serde_json::json!({
                "id": id, "spaceId": "s", "parentWorkItemId": parent, "status": "active",
            }))
            .unwrap(),
        );
    }
    snapshot
}

fn role(kind: StandingRoleKind, scope: &str, chat: &str) -> mast_proto::StandingRole {
    mast_proto::StandingRole {
        id: mast_proto::standing_role_id(kind, scope),
        role: kind,
        scope_item_id: scope.into(),
        current_chat_id: Some(chat.into()),
        chain: vec![chat.into()],
        fallback_chain: Vec::new(),
        state: Default::default(),
        worker_model: None,
        read_only: None,
        disabled_at_ms: None,
    }
}

/// A check role is never a routing target: a report or wake about its item
/// goes to the nearest Manager, Lead or Coordinator, never to the Reviewer
/// or Verifier itself. And the check role's own parent is that same role.
#[test]
fn check_roles_are_never_routing_targets() {
    let s = snap(&[("p", None), ("a", Some("p")), ("x", Some("a"))]);
    let roles = [role(Manager, "p", "cm"), role(Lead, "a", "cl"), role(Reviewer, "x", "cr"), role(Verifier, "x", "cv")];
    let live = |_: &str| true;
    let pick = |item| deepest_live_role(&roles, &s, &live, item, None).and_then(|r| r.current_chat_id);
    assert_eq!(pick("x"), Some("cl".into()));
    // The Lead's own item: the Lead is the nearest role, itself included.
    assert_eq!(pick("a"), Some("cl".into()));
    assert!(!is_item_role(Reviewer) && !is_item_role(Verifier));
}
