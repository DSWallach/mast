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

/// A Manager `m`, then a chain of Leads `l1`.. `l{levels}` under it, each
/// with a Coordinator `c{k}`. With `above`, the Manager's own parent is a
/// Lead chat under another Manager.
fn manager_chain(above: bool, levels: usize) -> HashMap<String, ChatNode> {
    let node = |parent: Option<&str>, role| ChatNode { parent: parent.map(str::to_owned), role, remote_parent: false };
    let mut t = HashMap::new();
    if above {
        t.insert("root".to_owned(), node(None, Some(Manager)));
        t.insert("x".to_owned(), node(Some("root"), Some(Lead)));
        t.insert("m".to_owned(), node(Some("x"), Some(Manager)));
    } else {
        t.insert("m".to_owned(), node(None, Some(Manager)));
    }
    for k in 1..=levels {
        let parent = if k == 1 { "m".to_owned() } else { format!("l{}", k - 1) };
        t.insert(format!("l{k}"), node(Some(&parent), Some(Lead)));
        t.insert(format!("c{k}"), node(Some(&format!("l{k}")), Some(Coordinator)));
    }
    t
}

/// FIX A, parity: a Manager whose own parent is a role chat allows exactly
/// the nesting a parentless Manager does, level by level, whatever
/// `MAX_LEAD_HIERARCHY_DEPTH` is. Before the fix the chain ran on past the
/// Manager, so the nested one refused a level the parentless one allowed.
#[test]
fn a_manager_under_a_role_chat_nests_roles_exactly_like_a_parentless_one() {
    let max = usize::from(MAX_LEAD_HIERARCHY_DEPTH);
    let levels = max + 1;
    let (flat, nested) = (manager_chain(false, levels), manager_chain(true, levels));
    let verdicts = |t: &HashMap<String, ChatNode>| {
        let node = |id: &str| t.get(id).cloned();
        let mut out = vec![check_role_parent(Some("m"), &node).is_ok()];
        for k in 1..=levels {
            out.push(check_role_parent(Some(&format!("l{k}")), &node).is_ok());
            out.push(check_role_parent(Some(&format!("c{k}")), &node).is_ok());
            out.push(check_worker_parent(&format!("l{k}"), &node, 0).is_ok());
            out.push(check_worker_parent(&format!("c{k}"), &node, 0).is_ok());
        }
        out
    };
    assert_eq!(verdicts(&flat), verdicts(&nested), "both shapes allow and refuse at the same levels");
    // And those levels follow the constant: a role under the Lead at level k
    // sits at k + 1, its Workers at k + 2, within `max`.
    // A Coordinator takes Workers but never a role.
    let node = |id: &str| nested.get(id).cloned();
    let mut allowed = 0;
    for k in 1..=levels {
        let fits = k + 2 <= max;
        allowed += usize::from(fits);
        assert_eq!(check_role_parent(Some(&format!("l{k}")), &node).is_ok(), fits, "role under l{k}");
        assert_eq!(check_worker_parent(&format!("l{k}"), &node, 0).is_ok(), k < max, "worker under l{k}");
        assert_eq!(check_worker_parent(&format!("c{k}"), &node, 0).is_ok(), fits, "worker under c{k}");
        assert_eq!(check_role_parent(Some(&format!("c{k}")), &node), Err(LeadRefusal::CoordinatorHasNoSubRoles));
    }
    assert!(allowed > 0 && allowed < levels, "the chain crosses the limit");
}

#[test]
fn nothing_can_be_set_under_a_reviewer_verifier_or_coordinator() {
    let t = tree(&[
        ("m", None, Some(Manager)),
        ("l", Some("m"), Some(Lead)),
        ("r", Some("l"), Some(Reviewer)),
        ("v", Some("l"), Some(Verifier)),
        ("mr", Some("m"), Some(Reviewer)),
        ("mv", Some("m"), Some(Verifier)),
        ("c", Some("m"), Some(Coordinator)),
    ]);
    let node = lookup(&t);
    for leaf in ["r", "v", "mr", "mv"] {
        assert_eq!(check_role_parent(Some(leaf), &node), Err(LeadRefusal::CheckRoleHasNoSubRoles));
        // No Worker either, under a Lead or straight under a Manager.
        assert_eq!(check_worker_parent(leaf, &node, 0), Err(LeadRefusal::CheckRoleHasNoSubRoles), "{leaf}");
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

/// Two Manager, Lead or Coordinator roles on one item: the pick is the
/// greater role id, never the registry order.
#[test]
fn a_tie_at_one_depth_never_depends_on_registry_order() {
    let s = snap(&[("p", None), ("x", Some("p"))]);
    let mut roles = vec![role(Manager, "p", "cm"), role(Lead, "x", "cl"), role(Coordinator, "x", "cc")];
    let live = |_: &str| true;
    let pick = |roles: &[mast_proto::StandingRole]| deepest_live_role(roles, &s, &live, "x", None).and_then(|r| r.current_chat_id);
    assert_eq!(pick(&roles), Some("cl".into()));
    roles.reverse();
    assert_eq!(pick(&roles), Some("cl".into()));
}
