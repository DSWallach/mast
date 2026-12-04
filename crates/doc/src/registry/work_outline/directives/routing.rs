//! Directive routing (T16; plan `docs/plans/t16-directive-routing.md`).
//!
//! An upper Manager (the Manager of a project with sub-projects) records a
//! directive about one sub-project's work in that sub-project's set:
//!
//! - at capture, by proposing it with a scope below its own project (R3).
//!   The row records `routedBy {chatId, fromProjectItemId, at}`;
//! - later, by a route proposal on an existing directive
//!   ([`RegistryDoc::propose_directive_route`], R5). The directive stays in
//!   force where it is until the user answers on the card: `move` re-scopes
//!   it in place (R6) and its lapse follows the new scope (R7); `keepHere`
//!   leaves it.
//!
//! A sub-project's agent may not supersede an upper project's directive
//! unless that directive is wholly about the sub-project (R8):
//! [`RegistryDoc::upper_supersession`] names the ones it may not.

use mast_proto::directives::{
    DirectiveRecord, ProposeDirectiveRouteParams, RouteProposal, RouteResolution, RouteResolutionAction, RoutedBy,
};
use mast_proto::standing_role::StandingRoleKind;

use super::*;

impl RegistryDoc {
    /// The project `chat_id` manages when that project is a strict ancestor
    /// of `target` in `space_id`: the Manager may route a directive there
    /// (R3, down only).
    pub fn routing_manager_scope(&self, chat_id: &str, space_id: &str, target: &str) -> Option<String> {
        let role = self
            .standing_role_of_chat(chat_id)
            .filter(|role| role.role == StandingRoleKind::Manager)?;
        self.item_ancestry(space_id, target)
            .iter()
            .skip(1)
            .any(|id| *id == role.scope_item_id)
            .then_some(role.scope_item_id)
    }

    /// The `routedBy` entry an agent's proposal for `scope_item` writes: set
    /// when the scope is not the agent's own item or above it, and the agent
    /// manages a project above the scope.
    pub(super) fn capture_routing(
        &self,
        actor: &WorkOutlineActor,
        space_id: &str,
        scope_item: Option<&str>,
        now_ms: i64,
    ) -> Option<RoutedBy> {
        let chat = actor.chat_id.as_deref().filter(|_| actor.kind == WorkOutlineActorKind::Agent)?;
        let target = scope_item?;
        let own = self.chat_assigned_work_item(chat, space_id);
        if own.as_deref().is_some_and(|own| self.item_or_ancestor(space_id, own, target)) {
            return None;
        }
        let scope = self.routing_manager_scope(chat, space_id, target)?;
        Some(RoutedBy {
            chat_id: Some(chat.to_owned()),
            from_project_item_id: self.project_of_item(space_id, &scope).or(Some(scope)),
            at: now_ms,
        })
    }

    /// R8: the directives among `targets` that an agent's directive for
    /// `project` may not supersede: each sits in a strict ancestor
    /// project's set and is not wholly about `project` (no open route
    /// proposal to it). A routed proposal (`routed`) may supersede them.
    pub fn upper_supersession(
        &self,
        records: &[DirectiveRecord],
        space_id: &str,
        project: Option<&str>,
        targets: &[String],
        routed: bool,
    ) -> Vec<String> {
        let Some(project) = project.filter(|_| !routed) else { return Vec::new() };
        let ancestry = self.item_ancestry(space_id, project);
        targets
            .iter()
            .filter(|target| {
                let Some(record) = records.iter().find(|r| r.id == **target) else { return false };
                let Some(upper) = record.project_item_id.as_deref() else { return false };
                let is_upper = upper != project && ancestry.iter().skip(1).any(|id| id == upper);
                let about_project = record.route_proposal.as_ref().is_some_and(|proposal| {
                    proposal.is_open() && proposal.target_project_item_id.as_deref() == Some(project)
                });
                is_upper && !about_project
            })
            .cloned()
            .collect()
    }

    /// `proposeDirectiveRoute`: record (or replace) the directive's route
    /// proposal. A replay with the same operation id is a no-op.
    pub fn propose_directive_route(
        &mut self,
        p: &ProposeDirectiveRouteParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<String> {
        check_operation_id(&p.operation_id)?;
        check_text("The routing reason", &p.reason, dlimits::MAX_REASON_CHARS, true)?;
        let record = self.live_directive(&p.directive_id)?;
        if record.route_proposal.as_ref().is_some_and(|r| r.operation_id == p.operation_id) {
            return Ok(record.id);
        }
        let target = self.live_item(&p.target_work_item_id)?;
        if target.space_id != record.space_id {
            return Err(err(WorkOutlineErrorCode::CrossSpace, "The target belongs to another Space"));
        }
        if target.archived() {
            return Err(err(WorkOutlineErrorCode::Archived, "The target work item is archived"));
        }
        let views = self.directive_views_shared(&record.space_id, now_ms);
        let view = views
            .iter()
            .find(|v| v.id == record.id)
            .ok_or_else(|| not_found("Directive not found"))?;
        if !view.in_force() {
            return Err(invalid(format!("{} is {}, not in force", view.label, view.status.as_str())));
        }
        if record.scope.scope == DirectiveScopeKind::WorkItem
            && record.scope.work_item_id.as_deref() == Some(p.target_work_item_id.as_str())
        {
            return Err(invalid(format!("{} is already scoped to that work item", view.label)));
        }
        let proposal = RouteProposal {
            target_work_item_id: p.target_work_item_id.clone(),
            target_project_item_id: self.project_of_item(&record.space_id, &p.target_work_item_id),
            reason: p.reason.trim().to_owned(),
            proposed_by: Some(actor.clone()),
            proposed_at: now_ms,
            operation_id: p.operation_id.clone(),
            resolution: None,
        };
        let fields = BTreeMap::from([
            ("routeProposal".to_owned(), route_proposal_value(&proposal)),
            ("updatedAt".to_owned(), json!(now_ms)),
        ]);
        self.commit(vec![Planned::update(KIND_DIRECTIVES, &record.id, fields)], &[])?;
        Ok(record.id)
    }

    /// The fields a user's Move writes (R6, R7): the new `scope` and
    /// `projectItemId`, one more `routedBy` step, the lapse for the new
    /// scope, and the route proposal marked moved.
    pub(super) fn route_move_fields(
        &self,
        record: &DirectiveRecord,
        view: &DirectiveView,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<BTreeMap<String, Value>> {
        let proposal = record
            .route_proposal
            .as_ref()
            .filter(|p| p.is_open())
            .ok_or_else(|| invalid(format!("{} has no route proposal to answer", view.label)))?;
        if view.status.is_retired() || !view.in_force() {
            return Err(invalid(format!("{} is {}, not in force", view.label, view.status.as_str())));
        }
        let target = self.live_item(&proposal.target_work_item_id)?;
        if target.space_id != record.space_id {
            return Err(err(WorkOutlineErrorCode::CrossSpace, "The target belongs to another Space"));
        }
        if target.archived() {
            return Err(err(WorkOutlineErrorCode::Archived, "The target work item is archived"));
        }
        let scope = DirectiveScope::work_item(&proposal.target_work_item_id);
        let mut fields = BTreeMap::from([
            ("scope".to_owned(), serde_json::to_value(&scope).unwrap_or(Value::Null)),
            (
                "projectItemId".to_owned(),
                self.project_of_item(&record.space_id, &proposal.target_work_item_id)
                    .map_or(Value::Null, |p| json!(p)),
            ),
            ("updatedAt".to_owned(), json!(now_ms)),
        ]);
        let mut routed = record.routed_by.clone();
        routed.push(RoutedBy {
            chat_id: proposal.proposed_by.as_ref().and_then(|a| a.chat_id.clone()),
            from_project_item_id: record.project_item_id.clone(),
            at: now_ms,
        });
        fields.insert("routedBy".to_owned(), serde_json::to_value(&routed).unwrap_or(Value::Null));
        let resolved = RouteProposal {
            resolution: Some(RouteResolution {
                action: RouteResolutionAction::Moved,
                by: Some(actor.clone()),
                at: now_ms,
            }),
            ..proposal.clone()
        };
        fields.insert("routeProposal".to_owned(), route_proposal_value(&resolved));
        if let Some(lapse) = moved_lapse(record, &proposal.target_work_item_id) {
            fields.insert("expiresWhen".to_owned(), serde_json::to_value(&lapse).unwrap_or(Value::Null));
            // An item-tied lapse has no basis.
            fields.insert("lapseBasis".to_owned(), Value::Null);
        }
        Ok(fields)
    }

    /// The fields a user's Keep here writes: the route proposal marked kept.
    pub(super) fn route_keep_fields(
        &self,
        record: &DirectiveRecord,
        view: &DirectiveView,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<BTreeMap<String, Value>> {
        let proposal = record
            .route_proposal
            .as_ref()
            .filter(|p| p.is_open())
            .ok_or_else(|| invalid(format!("{} has no route proposal to answer", view.label)))?;
        let resolved = RouteProposal {
            resolution: Some(RouteResolution {
                action: RouteResolutionAction::KeptHere,
                by: Some(actor.clone()),
                at: now_ms,
            }),
            ..proposal.clone()
        };
        Ok(BTreeMap::from([
            ("routeProposal".to_owned(), route_proposal_value(&resolved)),
            ("updatedAt".to_owned(), json!(now_ms)),
        ]))
    }
}

/// The lapse a row moved to `item` gets (R7), or `None` to keep its own:
/// an override keeps its `at` (D-106), an explicit date stays, a commit
/// lapse stays; any other row lapses when the new scope item completes.
pub(super) fn moved_lapse(record: &DirectiveRecord, item: &str) -> Option<DirectiveExpiry> {
    if record.kind == DirectiveKind::Override || matches!(record.lapse_basis, Some(LapseBasis::Explicit)) {
        return None;
    }
    match &record.expires_when {
        Some(DirectiveExpiry::CommitLanded { .. }) => None,
        _ => Some(DirectiveExpiry::ItemCompleted { work_item_id: item.to_owned() }),
    }
}

/// A route proposal as stored: the actor in its row form.
fn route_proposal_value(proposal: &RouteProposal) -> Value {
    let mut value = serde_json::to_value(proposal).unwrap_or(Value::Null);
    if let Some(by) = &proposal.proposed_by {
        value["proposedBy"] = actor_row_value(by);
    }
    if let Some(resolution) = &proposal.resolution
        && let Some(by) = &resolution.by
    {
        value["resolution"]["by"] = actor_row_value(by);
    }
    value
}

/// One live, unarchived item strictly below a Manager's project (T16): what
/// the routing hint and the hand-off packet read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtreeItem {
    pub id: String,
    pub title: String,
    pub is_project: bool,
    /// The nearest project at or above the item.
    pub project_item_id: Option<String>,
    pub completed: bool,
}

impl RegistryDoc {
    /// The live, unarchived items strictly below `root`, depth first.
    pub fn subtree_items(&self, space_id: &str, root: &str) -> Vec<SubtreeItem> {
        let tree = self.outline_tree(space_id);
        let mut out = Vec::new();
        let mut stack: Vec<String> = tree
            .children
            .get(&Some(root.to_owned()))
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .rev()
            .collect();
        let mut seen = BTreeSet::new();
        while let Some(id) = stack.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            let Some(item) = tree.items.get(&id) else { continue };
            if item.archived() {
                continue;
            }
            out.push(SubtreeItem {
                id: id.clone(),
                title: item.title.clone().unwrap_or_default(),
                is_project: item.is_project,
                project_item_id: self.project_of_item(space_id, &id),
                completed: item.status == WorkItemStatus::Completed,
            });
            if let Some(children) = tree.children.get(&Some(id)) {
                stack.extend(children.iter().rev().cloned());
            }
        }
        out
    }
}
