//! Directive routing registry tests (T16): who may route where, `routedBy`
//! at capture, route proposals answered with Move (re-scope in place, R6;
//! lapse follows the new scope, R7) or Keep here, Accept all moving in one
//! batch, the R8 up-supersession refusal, and old rows decoding.

use mast_proto::directives::{
    DirectiveAcceptScope, DirectiveDecision, DirectiveDecisionAction, DirectiveExpiry, DirectiveScope,
    DirectiveStatus, ProposeDirectiveRouteParams, RouteProposal, RouteResolutionAction,
};
use mast_proto::work_outline::{AssignChatToWorkItemParams, CreateWorkItemParams, UpdateWorkItemParams, WorkItemChanges};
use mast_proto::StandingRoleKind;

use super::*;
use crate::registry::tests::{chat, space};

const SPACE: &str = "sp-1";
const NOW: i64 = 1_700_000_000_000;

fn user() -> WorkOutlineActor {
    WorkOutlineActor { kind: WorkOutlineActorKind::User, device_id: "dev-a".into(), chat_id: None, message_id: None }
}

fn agent(chat_id: &str) -> WorkOutlineActor {
    WorkOutlineActor {
        kind: WorkOutlineActorKind::Agent,
        device_id: "dev-a".into(),
        chat_id: Some(chat_id.into()),
        message_id: None,
    }
}

fn run(doc: &mut RegistryDoc, actor: &WorkOutlineActor, mutation: WorkOutlineMutation) -> Outcome<WorkOutlineMutateReply> {
    doc.apply_work_outline_mutation(&mutation, actor, NOW)
}

fn item(doc: &mut RegistryDoc, op: &str, parent: Option<&str>, is_project: bool) -> String {
    let id = run(
        doc,
        &user(),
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
    .unwrap();
    if is_project {
        run(
            doc,
            &user(),
            WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
                work_item_id: id.clone(),
                changes: WorkItemChanges { is_project: Some(true), ..Default::default() },
                operation_id: format!("{op}-mark"),
            }),
        )
        .unwrap();
    }
    id
}

fn assign(doc: &mut RegistryDoc, chat_id: &str, work_item: &str) {
    run(
        doc,
        &user(),
        WorkOutlineMutation::AssignChatToWorkItem(AssignChatToWorkItemParams {
            chat_id: chat_id.into(),
            work_item_id: work_item.into(),
            operation_id: format!("as-{chat_id}"),
        }),
    )
    .unwrap();
}

/// The root project `r` (Manager `mgr`) with sub-projects `s` (Manager
/// `sub`, task `t`, worker `w` on it) and `s2`.
struct Tree {
    doc: RegistryDoc,
    r: String,
    s: String,
    t: String,
    s2: String,
}

fn tree() -> Tree {
    let mut doc = RegistryDoc::new("dev-a");
    doc.upsert_space(&space(SPACE, "dev-a", "/tmp/one")).unwrap();
    for id in ["mgr", "sub", "w"] {
        let mut c = chat(id, "dev-a");
        c.space_id = Some(SPACE.into());
        c.parent_chat_id = None;
        doc.upsert_chat(&c).unwrap();
    }
    let r = item(&mut doc, "op-r", None, true);
    let s = item(&mut doc, "op-s", Some(&r), true);
    let t = item(&mut doc, "op-t", Some(&s), false);
    let s2 = item(&mut doc, "op-s2", Some(&r), true);
    assign(&mut doc, "mgr", &r);
    assign(&mut doc, "sub", &s);
    assign(&mut doc, "w", &t);
    doc.adopt_standing_role(StandingRoleKind::Manager, &r, "mgr", &[]).unwrap();
    doc.adopt_standing_role(StandingRoleKind::Manager, &s, "sub", &[]).unwrap();
    Tree { doc, r, s, t, s2 }
}

fn propose_at(op: &str, scope_item: &str, supersedes: &[&str]) -> WorkOutlineMutation {
    WorkOutlineMutation::ProposeDirective(Box::new(ProposeDirectiveParams {
        space_id: Some(SPACE.into()),
        scope: DirectiveScope::work_item(scope_item),
        kind: DirectiveKind::Decision,
        topic: "ui.colours".into(),
        text: format!("Directive {op}"),
        source: None,
        supersedes: supersedes.iter().map(|s| (*s).to_owned()).collect(),
        expires_when: None,
        rationale: None,
        overrides: None,
        routing_reason: None,
        operation_id: op.into(),
    }))
}

fn route(op: &str, directive: &str, target: &str) -> WorkOutlineMutation {
    WorkOutlineMutation::ProposeDirectiveRoute(Box::new(ProposeDirectiveRouteParams {
        directive_id: directive.into(),
        target_work_item_id: target.into(),
        reason: "only about the sub-project".into(),
        operation_id: op.into(),
    }))
}

fn decide(op: &str, id: &str, action: DirectiveDecisionAction) -> WorkOutlineMutation {
    WorkOutlineMutation::ReviewDirectives(Box::new(ReviewDirectivesParams {
        space_id: SPACE.into(),
        project_item_id: None,
        review_id: None,
        decisions: vec![DirectiveDecision {
            directive_id: id.into(),
            action,
            text: None,
            supersedes: None,
            reason: None,
            expires_at: None,
        }],
        accept_all: None,
        operation_id: op.into(),
    }))
}

fn id_of(reply: Outcome<WorkOutlineMutateReply>) -> String {
    reply.unwrap().directive_id.unwrap()
}

fn view(doc: &RegistryDoc, id: &str) -> DirectiveView {
    doc.directive_views(SPACE, NOW).into_iter().find(|v| v.id == id).unwrap()
}

/// A user directive in force in `r`'s set.
fn upper_row(tree: &mut Tree, op: &str) -> String {
    let r = tree.r.clone();
    id_of(run(&mut tree.doc, &user(), propose_at(op, &r, &[])))
}

#[test]
fn routing_at_capture_records_routed_by_on_the_sub_projects_row() {
    let mut tree = tree();
    let s = tree.s.clone();
    let id = id_of(run(&mut tree.doc, &agent("mgr"), propose_at("p1", &s, &[])));
    let row = view(&tree.doc, &id);
    assert_eq!(row.project_item_id.as_deref(), Some(s.as_str()));
    assert_eq!(row.routed_by.len(), 1);
    assert_eq!(row.routed_by[0].chat_id.as_deref(), Some("mgr"));
    assert_eq!(row.routed_by[0].from_project_item_id.as_deref(), Some(tree.r.as_str()));
    // The Manager's own project: no routing step.
    let r = tree.r.clone();
    let own = id_of(run(&mut tree.doc, &agent("mgr"), propose_at("p2", &r, &[])));
    assert!(view(&tree.doc, &own).routed_by.is_empty());
}

#[test]
fn routing_goes_down_only_and_only_from_a_manager_above() {
    let mut tree = tree();
    let (r, s2, t) = (tree.r.clone(), tree.s2.clone(), tree.t.clone());
    // The sub-project's Manager may not place a directive in a sibling.
    assert!(run(&mut tree.doc, &agent("sub"), propose_at("p1", &s2, &[])).is_err());
    // Proposing for an item above its own is the old rule, not routing.
    let up = id_of(run(&mut tree.doc, &agent("sub"), propose_at("p2", &r, &[])));
    assert!(view(&tree.doc, &up).routed_by.is_empty());
    // A worker without a Manager role may not route.
    let row = upper_row(&mut tree, "u1");
    assert!(run(&mut tree.doc, &agent("w"), route("rt-w", &row, &t)).is_err());
    // The sub-project's Manager may not route an upper row (not its home).
    assert!(run(&mut tree.doc, &agent("sub"), route("rt-sub", &row, &t)).is_err());
}

#[test]
fn a_route_proposal_leaves_the_row_in_force_until_move_re_scopes_it_in_place() {
    let mut tree = tree();
    let (r, s, t) = (tree.r.clone(), tree.s.clone(), tree.t.clone());
    let row = upper_row(&mut tree, "u1");
    assert_eq!(
        id_of(run(&mut tree.doc, &agent("mgr"), route("rt-1", &row, &t))),
        row,
        "the reply names the directive"
    );
    // Replay with the same operation id is a no-op.
    run(&mut tree.doc, &agent("mgr"), route("rt-1", &row, &t)).unwrap();
    let before = view(&tree.doc, &row);
    assert!(before.in_force());
    assert_eq!(before.project_item_id.as_deref(), Some(r.as_str()));
    let proposal = before.open_route_proposal().expect("open proposal");
    assert_eq!(proposal.target_project_item_id.as_deref(), Some(s.as_str()));

    run(&mut tree.doc, &user(), decide("mv-1", &row, DirectiveDecisionAction::Move)).unwrap();
    let after = view(&tree.doc, &row);
    assert_eq!(after.id, row, "moved in place: same id");
    assert_eq!(after.label, before.label);
    assert!(after.in_force());
    assert_eq!(after.scope, DirectiveScope::work_item(&t));
    assert_eq!(after.project_item_id.as_deref(), Some(s.as_str()));
    assert_eq!(after.routed_by.len(), 1);
    assert_eq!(after.routed_by[0].chat_id.as_deref(), Some("mgr"));
    assert_eq!(after.routed_by[0].from_project_item_id.as_deref(), Some(r.as_str()));
    // R7: a decision now lapses with its new scope item.
    assert_eq!(after.expires_when, Some(DirectiveExpiry::ItemCompleted { work_item_id: t.clone() }));
    assert!(after.open_route_proposal().is_none());
    let resolution = after.route_proposal.and_then(|p| p.resolution).expect("resolved");
    assert_eq!(resolution.action, RouteResolutionAction::Moved);
    // Answered once: a second Move is refused.
    assert!(run(&mut tree.doc, &user(), decide("mv-2", &row, DirectiveDecisionAction::Move)).is_err());
}

#[test]
fn keep_here_closes_the_proposal_and_leaves_the_row() {
    let mut tree = tree();
    let (r, t) = (tree.r.clone(), tree.t.clone());
    let row = upper_row(&mut tree, "u1");
    run(&mut tree.doc, &agent("mgr"), route("rt-1", &row, &t)).unwrap();
    // Only the user answers.
    assert!(run(&mut tree.doc, &agent("mgr"), decide("kh-a", &row, DirectiveDecisionAction::KeepHere)).is_err());
    run(&mut tree.doc, &user(), decide("kh-1", &row, DirectiveDecisionAction::KeepHere)).unwrap();
    let after = view(&tree.doc, &row);
    assert_eq!(after.project_item_id.as_deref(), Some(r.as_str()));
    assert!(after.routed_by.is_empty());
    assert!(after.open_route_proposal().is_none());
    assert_eq!(after.route_proposal.and_then(|p| p.resolution).map(|r| r.action), Some(RouteResolutionAction::KeptHere));
}

#[test]
fn accept_all_applies_every_open_move() {
    let mut tree = tree();
    let (s, s2) = (tree.s.clone(), tree.s2.clone());
    let a = upper_row(&mut tree, "u1");
    let b = upper_row(&mut tree, "u2");
    run(&mut tree.doc, &agent("mgr"), route("rt-a", &a, &s)).unwrap();
    run(&mut tree.doc, &agent("mgr"), route("rt-b", &b, &s2)).unwrap();
    run(
        &mut tree.doc,
        &user(),
        WorkOutlineMutation::ReviewDirectives(Box::new(ReviewDirectivesParams {
            space_id: SPACE.into(),
            project_item_id: Some(tree.r.clone()),
            review_id: None,
            decisions: vec![],
            accept_all: Some(DirectiveAcceptScope::All),
            operation_id: "all-1".into(),
        })),
    )
    .unwrap();
    assert_eq!(view(&tree.doc, &a).project_item_id.as_deref(), Some(s.as_str()));
    assert_eq!(view(&tree.doc, &b).project_item_id.as_deref(), Some(s2.as_str()));
}

#[test]
fn a_sub_project_may_not_supersede_an_upper_directive_unless_it_is_routed_there() {
    let mut tree = tree();
    let (s, t) = (tree.s.clone(), tree.t.clone());
    let row = upper_row(&mut tree, "u1");
    let refused = run(&mut tree.doc, &agent("sub"), propose_at("p1", &s, &[&row])).unwrap_err();
    assert!(refused.message.contains("upper project"), "{}", refused.message);
    // A route proposal to the sub-project makes it the sub-project's call.
    run(&mut tree.doc, &agent("mgr"), route("rt-1", &row, &t)).unwrap();
    run(&mut tree.doc, &agent("sub"), propose_at("p2", &s, &[&row])).unwrap();
    // The upper Manager routing a replacement down may supersede it too.
    let other = upper_row(&mut tree, "u2");
    run(&mut tree.doc, &agent("mgr"), propose_at("p3", &s, &[&other])).unwrap();
    assert_eq!(view(&tree.doc, &other).status, DirectiveStatus::Active, "agent proposals wait for review");
}

#[test]
fn a_route_to_an_archived_or_unknown_item_or_the_same_scope_is_refused() {
    let mut tree = tree();
    let r = tree.r.clone();
    let row = upper_row(&mut tree, "u1");
    assert!(run(&mut tree.doc, &agent("mgr"), route("rt-1", &row, "no-such-item")).is_err());
    assert!(run(&mut tree.doc, &user(), route("rt-2", &row, &r)).is_err());
    assert!(run(&mut tree.doc, &agent("mgr"), route("rt-3", &row, "")).is_err());
}

#[test]
fn old_rows_and_unknown_resolutions_decode() {
    // A peer without T16 writes no routing fields: the defaults hold.
    let mut tree = tree();
    let row = upper_row(&mut tree, "u1");
    let plain = view(&tree.doc, &row);
    assert!(plain.routed_by.is_empty() && plain.routing_reason.is_none() && plain.route_proposal.is_none());
    // A newer peer's resolution this build does not know reads as Unknown.
    let proposal: RouteProposal = serde_json::from_value(json!({
        "targetWorkItemId": "x",
        "reason": "r",
        "proposedAt": 1,
        "operationId": "op",
        "resolution": { "action": "split", "at": 2 },
    }))
    .unwrap();
    assert_eq!(proposal.resolution.map(|r| r.action), Some(RouteResolutionAction::Unknown));
}
