//! The coordination tier: Manager → item role (Lead or Coordinator) → sub-role → Worker.
//!
//! A Lead is a standing role scoped to one work item (its subtree). It is
//! read-only, holds a path lease over the subtree and a budget carved from the
//! project's, and runs at most [`MAX_WORKERS_PER_LEAD`] Workers. The project
//! has at most [`MAX_LEADS_PER_PROJECT`] Leads and the tree is never deeper
//! than [`MAX_LEAD_HIERARCHY_DEPTH`] (Manager 0, item role 1, sub-role 2,
//! Worker 3), counted from the nearest Manager: a Manager under another
//! Manager is depth 0 again. A Lead may hold up to [`MAX_SUB_ROLES_PER_ROLE`]
//! sub-roles inside its own scope; a Coordinator never has role children.
//!
//! Everything here is a pure policy over a small view of the chat tree, so the
//! launch path, the wake router and a paired peer's transport (stage B) apply
//! the same rules. The wake firewall is two types in `mast_proto`: a
//! [`LeadContextPacket`] goes down (at most 8k tokens) and a [`LeadDigest`]
//! comes up (at most 350 tokens). A Manager never receives a leaf Worker's
//! event: the router sends it to the Lead only.

use mast_proto::{
    WorkOutlineSnapshot, ItemBudget, LeadContextPacket, LeadDigest, MAX_LEAD_CONTEXT_TOKENS, MAX_LEAD_HIERARCHY_DEPTH,
    MAX_LEADS_PER_PROJECT, MAX_SUB_ROLES_PER_ROLE, MAX_WORKERS_PER_LEAD, StandingRoleKind, WorkItemTaskSpec, approx_tokens,
};

use crate::path_leases::{Lease, path_covered_by};
use crate::workspace_host::WorkspaceHost;

/// What the policy needs to know about one chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatNode {
    pub parent: Option<String>,
    /// The standing role the chat holds now, if any.
    pub role: Option<StandingRoleKind>,
    /// The chat's parent is a Manager on a paired device, so it is not in
    /// the chain but still counts one level of depth.
    pub remote_parent: bool,
}

/// Why a Lead-tier launch is refused. `Display` is the message the caller sees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeadRefusal {
    /// A role's parent must be the project's Manager or a Lead.
    LeadNeedsManager,
    /// A Coordinator never has role children.
    CoordinatorHasNoSubRoles,
    /// A Reviewer or Verifier is a leaf: nothing can be set under it.
    CheckRoleHasNoSubRoles,
    /// The item already has a live holder of this check role (Reviewer or Verifier).
    CheckRoleTaken { kind: StandingRoleKind },
    /// A chat with live Workers under it cannot become a Reviewer or
    /// Verifier: a check role is a leaf, and its Workers would keep running
    /// outside the role's limits.
    CheckRoleHasWorkers { kind: StandingRoleKind },
    /// A Reviewer or Verifier reports to the item's nearest live Manager,
    /// Lead or Coordinator, and `parent` is not that chat (or there is none).
    CheckRoleParent,
    /// A sub-role's item must sit strictly inside its parent role's scope.
    ParentScopeMismatch,
    /// The parent role already has [`MAX_SUB_ROLES_PER_ROLE`] sub-roles.
    TooManySubRoles,
    /// The parent role holder is gone or its item is Completed.
    RoleParentNotLive,
    /// The launch would be deeper than [`MAX_LEAD_HIERARCHY_DEPTH`].
    TooDeep { depth: usize },
    TooManyLeads,
    TooManyWorkers,
    /// A Lead's prompt (its context packet) is over [`MAX_LEAD_CONTEXT_TOKENS`].
    ContextTooLarge { tokens: u32 },
    BudgetExceeded { what: &'static str, asked: u64, left: u64 },
    /// The parent has a budget, so the child must name its own share.
    BudgetUnspecified { what: &'static str },
    /// A Worker's `ownedPaths` entry is outside its Lead's subtree lease.
    PathOutsideLease { path: String },
}

impl std::fmt::Display for LeadRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LeadNeedsManager => {
                write!(f, "A Lead or Coordinator must be started by the project's Manager or a Lead")
            }
            Self::CoordinatorHasNoSubRoles => {
                write!(f, "{LEAF_REFUSAL}. A Coordinator cannot start sub-roles")
            }
            Self::CheckRoleHasNoSubRoles => write!(f, "{LEAF_REFUSAL}"),
            Self::CheckRoleTaken { kind } => write!(f, "This item already has a {}", check_role_name(*kind)),
            Self::CheckRoleHasWorkers { kind } => write!(
                f,
                "This chat has live Workers, so it cannot be the {}. Finish or archive them first",
                check_role_name(*kind)
            ),
            Self::CheckRoleParent => write!(
                f,
                "A Reviewer or Verifier reports to the item's nearest live Manager, Lead or Coordinator"
            ),
            Self::ParentScopeMismatch => {
                write!(f, "A sub-role's item must be inside its parent role's item, not the same item or outside it")
            }
            Self::TooManySubRoles => write!(f, "This role already has {MAX_SUB_ROLES_PER_ROLE} sub-roles"),
            Self::RoleParentNotLive => write!(f, "The parent role has no live holder, or its item is complete"),
            Self::TooDeep { depth } => write!(
                f,
                "Lead hierarchy depth {depth} is over the limit of {MAX_LEAD_HIERARCHY_DEPTH} (Manager → item role → sub-role → Worker)"
            ),
            Self::TooManyLeads => write!(f, "This project already has {MAX_LEADS_PER_PROJECT} Leads"),
            Self::TooManyWorkers => write!(f, "This Lead already has {MAX_WORKERS_PER_LEAD} Workers"),
            Self::ContextTooLarge { tokens } => write!(
                f,
                "The Lead context packet is about {tokens} tokens, over the limit of {MAX_LEAD_CONTEXT_TOKENS}"
            ),
            Self::BudgetExceeded { what, asked, left } => {
                write!(f, "The Lead's {what} budget of {asked} exceeds the {left} left in its parent's")
            }
            Self::BudgetUnspecified { what } => {
                write!(f, "The parent has a {what} budget, so this item needs its own {what} budget")
            }
            Self::PathOutsideLease { path } => {
                write!(f, "ownedPaths `{path}` is outside the Lead's subtree lease")
            }
        }
    }
}

/// The leaf rule, in the words the Set Role popover shows.
pub const LEAF_REFUSAL: &str = "Nothing can be set under a Reviewer, Verifier or Coordinator";

/// The display name of a check role (Reviewer or Verifier).
pub fn check_role_name(kind: StandingRoleKind) -> &'static str {
    match kind {
        StandingRoleKind::Verifier => "Verifier",
        _ => "Reviewer",
    }
}

/// Ancestors of `chat` (nearest first), stopping at a missing node or a cycle.
fn ancestors(chat: &str, node: &dyn Fn(&str) -> Option<ChatNode>) -> Vec<(String, ChatNode)> {
    let mut out: Vec<(String, ChatNode)> = Vec::new();
    let mut next = node(chat).and_then(|n| n.parent);
    while let Some(id) = next {
        if id == chat || out.iter().any(|(seen, _)| *seen == id) {
            break;
        }
        let Some(found) = node(&id) else { break };
        next = found.parent.clone();
        out.push((id, found));
    }
    out
}

/// The depth a new role would sit at under the Lead `parent`: the Lead's
/// ancestors up to and including the nearest Manager (depth 0 whatever its
/// own parent), plus one for the new role and one for a paired Manager.
fn role_depth_under(parent: &str, found: &ChatNode, node: &dyn Fn(&str) -> Option<ChatNode>) -> usize {
    let mut chain = ancestors(parent, node);
    // A Manager is depth 0 whatever its own parent: a Manager under a role
    // chat runs its own tier.
    if let Some(manager) = chain.iter().position(|(_, n)| n.role == Some(StandingRoleKind::Manager)) {
        chain.truncate(manager + 1);
    }
    let remote = found.remote_parent || chain.iter().any(|(_, n)| n.remote_parent);
    chain.len() + 1 + usize::from(remote)
}

/// A role's parent must hold the Manager role or be a Lead
/// shallow enough to take a sub-role. The caller checks scope containment
/// (needs the outline) and the sub-role count. The Set Role popover runs
/// this same check over its own chat list, so both give one verdict.
pub fn check_role_parent(
    parent: Option<&str>,
    node: &dyn Fn(&str) -> Option<ChatNode>,
) -> Result<(), LeadRefusal> {
    let Some(parent) = parent else { return Err(LeadRefusal::LeadNeedsManager) };
    match node(parent) {
        Some(ChatNode { role: Some(StandingRoleKind::Manager), .. }) => Ok(()),
        Some(found @ ChatNode { role: Some(StandingRoleKind::Lead), .. }) => {
            // The new role sits one level below its parent; Workers need one more.
            let depth = role_depth_under(parent, &found, node);
            if depth >= usize::from(MAX_LEAD_HIERARCHY_DEPTH) {
                return Err(LeadRefusal::TooDeep { depth: depth + 1 });
            }
            Ok(())
        }
        Some(ChatNode { role: Some(StandingRoleKind::Coordinator), .. }) => Err(LeadRefusal::CoordinatorHasNoSubRoles),
        Some(ChatNode { role: Some(StandingRoleKind::Reviewer | StandingRoleKind::Verifier), .. }) => {
            Err(LeadRefusal::CheckRoleHasNoSubRoles)
        }
        _ => Err(LeadRefusal::LeadNeedsManager),
    }
}

/// A Reviewer or Verifier's parent: `expected` is the chat holding the
/// item's nearest live Manager, Lead or Coordinator (see
/// [`deepest_live_role`], the item itself included), and `parent` must be
/// that chat. A check role never counts toward the sub-role, project or
/// Worker caps, so there is no depth or count check here.
pub fn check_check_role_parent(
    parent: Option<&str>,
    expected: Option<&str>,
    node: &dyn Fn(&str) -> Option<ChatNode>,
) -> Result<(), LeadRefusal> {
    if let Some(found) = parent.and_then(node)
        && found.role.is_some_and(StandingRoleKind::is_check_role)
    {
        return Err(LeadRefusal::CheckRoleHasNoSubRoles);
    }
    match (parent, expected) {
        (Some(parent), Some(expected)) if parent == expected => Ok(()),
        _ => Err(LeadRefusal::CheckRoleParent),
    }
}

/// [`check_role_parent`] under its old name.
pub fn check_lead_parent(
    parent: Option<&str>,
    node: &dyn Fn(&str) -> Option<ChatNode>,
) -> Result<(), LeadRefusal> {
    check_role_parent(parent, node)
}

/// `live_sub_roles` counts the parent role's other live sub-roles.
pub fn check_sub_role_count(live_sub_roles: usize) -> Result<(), LeadRefusal> {
    (live_sub_roles < MAX_SUB_ROLES_PER_ROLE).then_some(()).ok_or(LeadRefusal::TooManySubRoles)
}

/// Whether `kind` is an item role: it holds a scope and runs Workers.
pub fn is_item_role(kind: StandingRoleKind) -> bool {
    matches!(kind, StandingRoleKind::Lead | StandingRoleKind::Coordinator)
}

/// `live_leads` counts the project's Leads other than the one being launched.
pub fn check_lead_count(live_leads: usize) -> Result<(), LeadRefusal> {
    (live_leads < MAX_LEADS_PER_PROJECT).then_some(()).ok_or(LeadRefusal::TooManyLeads)
}

/// Admit a Worker launched under `parent`. A Reviewer or Verifier parent is
/// refused outright. Returns the Lead chat the Worker
/// belongs to, or `None` when no Lead is in its ancestry (a plain Manager's
/// Worker, which this tier does not touch). Depth counts from the nearest
/// Manager, which is depth 0 whatever its own parent: a Manager started or
/// adopted by another Manager runs its own Lead tier. A Worker's depth is
/// its parent's ancestor count up to that Manager plus two; any chain with a
/// Lead in it that would reach depth 3 (a Worker of a Worker of a Lead) is
/// refused.
pub fn check_worker_parent(
    parent: &str,
    node: &dyn Fn(&str) -> Option<ChatNode>,
    live_workers_of_parent: usize,
) -> Result<Option<String>, LeadRefusal> {
    let Some(parent_node) = node(parent) else { return Ok(None) };
    // A Reviewer or Verifier is a leaf whatever role it reports to: it
    // starts no Worker, so nothing it starts can change the status of the
    // item it checks.
    if parent_node.role.is_some_and(StandingRoleKind::is_check_role) {
        return Err(LeadRefusal::CheckRoleHasNoSubRoles);
    }
    if parent_node.role == Some(StandingRoleKind::Manager) {
        return Ok(None);
    }
    let mut chain = ancestors(parent, node);
    if let Some(manager) = chain.iter().position(|(_, n)| n.role == Some(StandingRoleKind::Manager)) {
        chain.truncate(manager + 1);
    }
    let parent_is_lead = parent_node.role.is_some_and(is_item_role);
    let lead_above = chain.iter().any(|(_, n)| n.role.is_some_and(is_item_role));
    if !parent_is_lead && !lead_above {
        return Ok(None);
    }
    let remote = parent_node.remote_parent || chain.iter().any(|(_, n)| n.remote_parent);
    let depth = chain.len() + 1 + usize::from(remote);
    // A Worker of a Worker under an item role stays refused, whatever the depth.
    if depth > usize::from(MAX_LEAD_HIERARCHY_DEPTH) || (!parent_is_lead && lead_above) {
        return Err(LeadRefusal::TooDeep { depth: depth.max(usize::from(MAX_LEAD_HIERARCHY_DEPTH) + 1) });
    }
    if live_workers_of_parent >= MAX_WORKERS_PER_LEAD {
        return Err(LeadRefusal::TooManyWorkers);
    }
    Ok(Some(parent.to_owned()))
}

/// Nesting depth of work item `id`: the number of ancestors it has.
fn item_depth(snapshot: &WorkOutlineSnapshot, id: &str) -> usize {
    let mut depth = 0;
    let mut cursor = snapshot.item(id).and_then(|item| item.parent_work_item_id.clone());
    while let Some(parent) = cursor {
        depth += 1;
        if depth > snapshot.items.len() {
            break;
        }
        cursor = snapshot.item(&parent).and_then(|item| item.parent_work_item_id.clone());
    }
    depth
}

/// Whether `role`'s holder can take reports for its scope now: the holder
/// chat exists and is not archived, its item exists, and (for an item role)
/// the item is not Completed. A role whose item is unknown is not live.
pub fn role_is_live(
    role: &mast_proto::StandingRole,
    snapshot: &WorkOutlineSnapshot,
    chat_live: &dyn Fn(&str) -> bool,
) -> bool {
    let Some(item) = snapshot.item(&role.scope_item_id) else { return false };
    if item.archived_at.is_some() {
        return false;
    }
    if is_item_role(role.role) && item.status == mast_proto::WorkItemStatus::Completed {
        return false;
    }
    role.current_chat_id.as_deref().is_some_and(chat_live)
}

/// The role holder a report about `item` goes to: the live Manager, Lead or
/// Coordinator whose scope contains `item` and is deepest. `skip_scope` leaves
/// out the role scoped to that very item (a role's own runs report above it).
pub fn deepest_live_role(
    roles: &[mast_proto::StandingRole],
    snapshot: &WorkOutlineSnapshot,
    chat_live: &dyn Fn(&str) -> bool,
    item: &str,
    skip_scope: Option<&str>,
) -> Option<mast_proto::StandingRole> {
    roles
        .iter()
        .filter(|role| matches!(role.role, StandingRoleKind::Manager | StandingRoleKind::Lead | StandingRoleKind::Coordinator))
        .filter(|role| skip_scope != Some(role.scope_item_id.as_str()))
        .filter(|role| snapshot.is_within(&role.scope_item_id, item))
        .filter(|role| role_is_live(role, snapshot, chat_live))
        // Deepest scope wins. Should one item hold two such roles, the
        // greater role id wins, so the pick never depends on registry order
        // (the Set Role popover's `nearest_check_parent` mirrors this).
        .max_by(|a, b| {
            item_depth(snapshot, &a.scope_item_id)
                .cmp(&item_depth(snapshot, &b.scope_item_id))
                .then_with(|| a.id.cmp(&b.id))
        })
        .cloned()
}

/// The policy's view of a chat in the registry.
pub fn chat_node(workspace: &WorkspaceHost, chat: &str) -> Option<ChatNode> {
    let row = workspace.chat(chat).ok().flatten()?;
    let peer_lead = workspace.peer_lead_item(chat).is_some();
    Some(ChatNode {
        parent: workspace.live_parent(chat).or(row.parent_chat_id),
        role: workspace
            .standing_role_of_chat(chat)
            .map(|role| role.role)
            .or(peer_lead.then_some(StandingRoleKind::Lead)),
        remote_parent: peer_lead,
    })
}

/// Admit a new plain chat (`new_chat`) under `parent`: the one check every
/// way of starting a child chat goes through. Returns the Lead chat it will
/// belong to, or `None` when no Lead is above it.
pub fn admit_child(workspace: &WorkspaceHost, parent: &str, new_chat: &str) -> Result<Option<String>, LeadRefusal> {
    let live_workers = workspace
        .read_chats()
        .unwrap_or_default()
        .iter()
        .filter(|chat| chat.parent_chat_id.as_deref() == Some(parent) && !chat.archived && chat.id != new_chat)
        // A sub-role counts as one of its parent's Workers; a Reviewer or
        // Verifier does not.
        .filter(|chat| !is_check_role_chat(workspace, chat))
        .count();
    check_worker_parent(parent, &|id| chat_node(workspace, id), live_workers)
}

/// Whether `chat` holds a Reviewer or Verifier role, is the provisional
/// first start of one, or was launched as a Reviewer (an automatic review
/// dispatch, which holds no standing role): such a chat takes none of its
/// parent's Worker slots, as its launch was not admitted against them.
pub fn is_check_role_chat(workspace: &WorkspaceHost, chat: &mast_proto::Chat) -> bool {
    chat.launch_role == Some(mast_proto::LaunchRole::Reviewer)
        || workspace.standing_role_of_chat(&chat.id).is_some_and(|role| role.role.is_check_role())
        || chat.standing_role_provisional().is_some_and(|tag| {
            [StandingRoleKind::Reviewer, StandingRoleKind::Verifier]
                .iter()
                .any(|kind| tag.starts_with(&mast_proto::standing_role_provisional_tag(*kind, "")))
        })
}

/// A Lead's prompt is its context packet: refuse one over the cap.
pub fn check_context_size(prompt: &str) -> Result<(), LeadRefusal> {
    let tokens = approx_tokens(prompt);
    (tokens <= MAX_LEAD_CONTEXT_TOKENS).then_some(()).ok_or(LeadRefusal::ContextTooLarge { tokens })
}

/// Check a requested budget fits what is left of `parent` after `siblings`.
/// An unspecified limit on the parent is unlimited. A child that names no
/// limit where its parent has one is refused: the budget is a share the child
/// declares, and Mast does not guess it. Returns the budget the child holds.
pub fn carve_budget(
    parent: &ItemBudget,
    siblings: &[ItemBudget],
    request: &ItemBudget,
) -> Result<ItemBudget, LeadRefusal> {
    fn carve(
        what: &'static str,
        parent: Option<u64>,
        siblings: u64,
        request: Option<u64>,
    ) -> Result<Option<u64>, LeadRefusal> {
        let Some(total) = parent else { return Ok(request) };
        let left = total.saturating_sub(siblings);
        match request {
            Some(asked) if asked > left => Err(LeadRefusal::BudgetExceeded { what, asked, left }),
            Some(asked) => Ok(Some(asked)),
            None => Err(LeadRefusal::BudgetUnspecified { what }),
        }
    }
    let spent = |f: fn(&ItemBudget) -> Option<u64>| siblings.iter().filter_map(f).sum::<u64>();
    Ok(ItemBudget {
        max_tokens: carve("token", parent.max_tokens, spent(|b| b.max_tokens), request.max_tokens)?,
        max_turns: carve(
            "turn",
            parent.max_turns.map(u64::from),
            spent(|b| b.max_turns.map(u64::from)),
            request.max_turns.map(u64::from),
        )?
        .map(|n| u32::try_from(n).unwrap_or(u32::MAX)),
    })
}

/// A Lead holds one lease over its subtree, named by its `ownedPaths`.
pub fn subtree_lease(lead_item_id: &str, spec: &WorkItemTaskSpec) -> Lease {
    Lease::from_spec(lead_item_id, spec)
}

/// Every `ownedPaths` entry of a Worker must sit under the Lead's lease. A Lead
/// with no `ownedPaths` leases nothing, so it does not constrain its Workers
/// (their own leases still apply).
pub fn check_worker_paths(lead: &Lease, worker: &WorkItemTaskSpec) -> Result<(), LeadRefusal> {
    if lead.owned_paths.is_empty() {
        return Ok(());
    }
    match worker
        .owned_paths
        .iter()
        .find(|path| !lead.owned_paths.iter().any(|outer| path_covered_by(path, outer)))
    {
        Some(path) => Err(LeadRefusal::PathOutsideLease { path: path.clone() }),
        None => Ok(()),
    }
}

/// The packet a Lead is started with, from its item's task spec.
pub fn context_packet(lead_item_id: &str, spec: &WorkItemTaskSpec, brief: &str) -> LeadContextPacket {
    LeadContextPacket {
        lead_item_id: lead_item_id.to_owned(),
        goal: spec.goal.clone(),
        owned_paths: spec.owned_paths.clone(),
        req_ids: spec.req_ids.clone(),
        budget: spec.item_budget.clone(),
        brief: brief.to_owned(),
        directive_revision_id: None,
    }
}

/// What a Manager receives for a Lead's report: the digest, never the report.
pub fn digest_for_manager(lead_item_id: &str, lead_chat_id: &str, report: &str) -> String {
    digest_for_manager_status(lead_item_id, lead_chat_id, report, false)
}

/// [`digest_for_manager`] with the status: `done` for a report that carries a
/// completion, `InProgress` otherwise. A report that already is this Lead's
/// digest within the cap comes back as it was, so a digest made on the
/// Lead's device is not wrapped again on the Manager's.
pub fn digest_for_manager_status(lead_item_id: &str, lead_chat_id: &str, report: &str, done: bool) -> String {
    let header = format!("[Lead digest, item {lead_item_id}, chat {lead_chat_id}]");
    if report.starts_with(&header) && approx_tokens(report) <= mast_proto::MAX_LEAD_DIGEST_TOKENS {
        return report.to_owned();
    }
    let mut digest = LeadDigest::from_report(lead_item_id, lead_chat_id, report);
    if done {
        digest.status = mast_proto::LeadDigestStatus::Done;
    }
    digest.bounded().render()
}

/// `notice` above a Lead's `digest`, the whole kept within the digest cap: the
/// warning is kept and the digest is cut to make room.
pub fn digest_with_notice(notice: &str, digest: &str) -> String {
    let cap = mast_proto::MAX_LEAD_DIGEST_TOKENS as usize * 4;
    let whole = format!("{notice}\n{digest}");
    if whole.len() <= cap {
        return whole;
    }
    let room = cap.saturating_sub(notice.len() + 1);
    let mut end = room.saturating_sub('…'.len_utf8());
    while !digest.is_char_boundary(end) {
        end -= 1;
    }
    format!("{notice}\n{}…", &digest[..end])
}

#[cfg(test)]
#[path = "coordination_tier_tests.rs"]
mod check_role_tests;

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    type Tree = HashMap<&'static str, ChatNode>;

    fn tree(rows: &[(&'static str, Option<&str>, Option<StandingRoleKind>)]) -> Tree {
        rows.iter()
            .map(|(id, parent, role)| {
                (*id, ChatNode { parent: parent.map(str::to_owned), role: *role, remote_parent: false })
            })
            .collect()
    }

    fn lookup(tree: &Tree) -> impl Fn(&str) -> Option<ChatNode> + '_ {
        |id| tree.get(id).cloned()
    }

    fn spec(paths: &[&str]) -> WorkItemTaskSpec {
        WorkItemTaskSpec { owned_paths: paths.iter().map(|p| (*p).to_owned()).collect(), ..Default::default() }
    }

    use StandingRoleKind::{Lead, Manager};

    use StandingRoleKind::Coordinator;

    #[test]
    fn lead_parent_allowed_in_scope_and_coordinator_parent_refused() {
        let t = tree(&[("m", None, Some(Manager)), ("l", Some("m"), Some(Lead)), ("c", Some("m"), Some(Coordinator))]);
        assert_eq!(check_role_parent(Some("m"), &lookup(&t)), Ok(()));
        assert_eq!(check_role_parent(Some("l"), &lookup(&t)), Ok(()));
        assert_eq!(check_role_parent(Some("c"), &lookup(&t)), Err(LeadRefusal::CoordinatorHasNoSubRoles));
    }

    #[test]
    fn coordinator_parent_refused() {
        let t = tree(&[("m", None, Some(Manager)), ("c", Some("m"), Some(Coordinator))]);
        assert_eq!(check_role_parent(Some("c"), &lookup(&t)), Err(LeadRefusal::CoordinatorHasNoSubRoles));
    }

    #[test]
    fn depth_four_is_refused() {
        let t = tree(&[
            ("m", None, Some(Manager)),
            ("l1", Some("m"), Some(Lead)),
            ("l2", Some("l1"), Some(Lead)),
            ("l3", Some("l2"), Some(Lead)),
        ]);
        assert_eq!(check_role_parent(Some("l1"), &lookup(&t)), Ok(()));
        assert_eq!(check_role_parent(Some("l2"), &lookup(&t)), Err(LeadRefusal::TooDeep { depth: 4 }));
    }

    #[test]
    fn third_sub_role_is_refused() {
        assert_eq!(check_sub_role_count(MAX_SUB_ROLES_PER_ROLE - 1), Ok(()));
        assert_eq!(check_sub_role_count(MAX_SUB_ROLES_PER_ROLE), Err(LeadRefusal::TooManySubRoles));
    }

    #[test]
    fn fifth_project_role_is_refused() {
        assert_eq!(check_lead_count(MAX_LEADS_PER_PROJECT), Err(LeadRefusal::TooManyLeads));
    }

    #[test]
    fn worker_of_worker_under_a_role_stays_refused() {
        let t = tree(&[("m", None, Some(Manager)), ("l", Some("m"), Some(Lead)), ("w", Some("l"), None)]);
        assert_eq!(check_worker_parent("w", &lookup(&t), 0), Err(LeadRefusal::TooDeep { depth: 4 }));
    }

    fn snap(items: &[(&str, Option<&str>, mast_proto::WorkItemStatus)]) -> WorkOutlineSnapshot {
        let mut snapshot = WorkOutlineSnapshot::default();
        for (id, parent, status) in items {
            snapshot.items.push(
                serde_json::from_value(serde_json::json!({
                    "id": id, "spaceId": "s", "parentWorkItemId": parent, "status": status,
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

    #[test]
    fn deepest_role_routing_picks_the_innermost_live_role() {
        use mast_proto::WorkItemStatus::{Active, Completed};
        let s = snap(&[("p", None, Active), ("a", Some("p"), Active), ("b", Some("a"), Active), ("x", Some("b"), Active)]);
        let roles = [role(Manager, "p", "cm"), role(Lead, "a", "cl"), role(Coordinator, "b", "cc")];
        let all_live = |_: &str| true;
        let pick = |live: &dyn Fn(&str) -> bool, skip| deepest_live_role(&roles, &s, live, "x", skip).map(|r| r.scope_item_id);
        assert_eq!(pick(&all_live, None), Some("b".into()));
        // A role's own item reports above it.
        assert_eq!(pick(&all_live, Some("b")), Some("a".into()));
        // Routing skips a dead role.
        assert_eq!(pick(&|id| id != "cc", None), Some("a".into()));
        assert_eq!(pick(&|id| id == "cm", None), Some("p".into()));
        // A completed item's role is not live; an unknown scope is not live.
        let done = snap(&[("p", None, Active), ("a", Some("p"), Completed), ("x", Some("a"), Active)]);
        let two = [role(Manager, "p", "cm"), role(Lead, "a", "cl")];
        assert_eq!(deepest_live_role(&two, &done, &all_live, "x", None).map(|r| r.scope_item_id), Some("p".into()));
        let ghost = [role(Lead, "nope", "cl")];
        assert!(deepest_live_role(&ghost, &s, &all_live, "x", None).is_none());
    }

    #[test]
    fn handoff_at_depth_three_keeps_role_parent_and_lease_shape() {
        // A hand-off successor takes the holder's place in the tree; the depth
        // check sees the same chain, so a depth-3 holder's successor is not
        // refused as a fourth level.
        let t = tree(&[("m", None, Some(Manager)), ("l1", Some("m"), Some(Lead)), ("l2", Some("l1"), Some(Lead))]);
        assert_eq!(check_worker_parent("l2", &lookup(&t), 0), Ok(Some("l2".into())));
        let successor = tree(&[("m", None, Some(Manager)), ("l1", Some("m"), Some(Lead)), ("l2b", Some("l1"), Some(Lead))]);
        assert_eq!(check_worker_parent("l2b", &lookup(&successor), 0), Ok(Some("l2b".into())));
    }

    #[test]
    fn a_warning_above_a_digest_stays_within_the_digest_cap() {
        let notice = "[Lead tier warning: this project already has 4 Leads.]";
        let digest = digest_for_manager("item", "chat", &"very long report ".repeat(2_000));
        let whole = digest_with_notice(notice, &digest);
        assert!(whole.starts_with(notice));
        assert!(mast_proto::approx_tokens(&whole) <= mast_proto::MAX_LEAD_DIGEST_TOKENS, "{} tokens", mast_proto::approx_tokens(&whole));
        assert_eq!(digest_with_notice(notice, "short"), format!("{notice}\nshort"));
    }

    #[test]
    fn a_lead_must_hang_off_the_manager() {
        let t = tree(&[("m", None, Some(Manager)), ("l", Some("m"), Some(Lead)), ("w", Some("l"), None)]);
        assert_eq!(check_lead_parent(Some("m"), &lookup(&t)), Ok(()));
        // A Lead may now also hang off another Lead (a sub-role); a Worker or a gap may not.
        assert_eq!(check_lead_parent(Some("l"), &lookup(&t)), Ok(()));
        for bad in [Some("w"), Some("gone"), None] {
            assert_eq!(check_lead_parent(bad, &lookup(&t)), Err(LeadRefusal::LeadNeedsManager));
        }
    }

    #[test]
    fn depth_three_is_refused_and_depth_two_is_not() {
        let t = tree(&[
            ("m", None, Some(Manager)),
            ("l", Some("m"), Some(Lead)),
            ("w", Some("l"), None),
            ("plain", Some("m"), None),
            ("sub", Some("plain"), None),
        ]);
        assert_eq!(check_worker_parent("l", &lookup(&t), 0), Ok(Some("l".into())));
        assert_eq!(check_worker_parent("w", &lookup(&t), 0), Err(LeadRefusal::TooDeep { depth: 4 }));
        // A Manager's own Workers, with no Lead above, are not this tier's business.
        assert_eq!(check_worker_parent("m", &lookup(&t), 0), Ok(None));
        assert_eq!(check_worker_parent("plain", &lookup(&t), 0), Ok(None));
        assert_eq!(check_worker_parent("sub", &lookup(&t), 0), Ok(None));
    }

    #[test]
    fn depth_counts_from_the_nearest_manager() {
        // A sub-Manager started by a Manager (or moved under one by the user)
        // is depth 0 for its own Lead tier.
        let t = tree(&[
            ("root", None, Some(Manager)),
            ("sub", Some("root"), Some(Manager)),
            ("l", Some("sub"), Some(Lead)),
            ("w", Some("l"), None),
            ("deep", Some("sub"), Some(Manager)),
            ("deeper", Some("deep"), Some(Manager)),
            ("l2", Some("deeper"), Some(Lead)),
            ("w2", Some("l2"), None),
        ]);
        assert_eq!(check_worker_parent("l", &lookup(&t), 0), Ok(Some("l".into())));
        assert_eq!(check_worker_parent("w", &lookup(&t), 0), Err(LeadRefusal::TooDeep { depth: 4 }));
        assert_eq!(check_worker_parent("l2", &lookup(&t), 0), Ok(Some("l2".into())));
        assert_eq!(check_worker_parent("w2", &lookup(&t), 0), Err(LeadRefusal::TooDeep { depth: 4 }));
        // A Manager's own children are not this tier's business, at any nesting.
        assert_eq!(check_worker_parent("sub", &lookup(&t), 0), Ok(None));
        assert_eq!(check_worker_parent("deeper", &lookup(&t), 0), Ok(None));
        assert_eq!(check_lead_parent(Some("sub"), &lookup(&t)), Ok(()));
    }

    #[test]
    fn the_four_lead_and_six_worker_limits_are_exact() {
        assert_eq!(check_lead_count(MAX_LEADS_PER_PROJECT - 1), Ok(()));
        assert_eq!(check_lead_count(MAX_LEADS_PER_PROJECT), Err(LeadRefusal::TooManyLeads));
        let t = tree(&[("m", None, Some(Manager)), ("l", Some("m"), Some(Lead))]);
        assert_eq!(check_worker_parent("l", &lookup(&t), MAX_WORKERS_PER_LEAD - 1), Ok(Some("l".into())));
        assert_eq!(check_worker_parent("l", &lookup(&t), MAX_WORKERS_PER_LEAD), Err(LeadRefusal::TooManyWorkers));
    }

    #[test]
    fn a_cyclic_tree_does_not_loop() {
        let t = tree(&[("a", Some("b"), Some(Lead)), ("b", Some("a"), None)]);
        assert!(check_worker_parent("a", &lookup(&t), 0).is_ok());
    }

    #[test]
    fn budgets_are_carved_from_the_parent() {
        let parent = ItemBudget { max_tokens: Some(1000), max_turns: Some(50) };
        let used = [ItemBudget { max_tokens: Some(600), max_turns: Some(10) }];
        let ask = |t, n| ItemBudget { max_tokens: t, max_turns: n };
        assert_eq!(carve_budget(&parent, &used, &ask(Some(400), Some(40))).unwrap(), ask(Some(400), Some(40)));
        assert_eq!(
            carve_budget(&parent, &used, &ask(Some(401), None)),
            Err(LeadRefusal::BudgetExceeded { what: "token", asked: 401, left: 400 })
        );
        assert_eq!(
            carve_budget(&parent, &used, &ask(None, Some(1))),
            Err(LeadRefusal::BudgetUnspecified { what: "token" })
        );
        // An unspecified parent limit is unlimited.
        assert_eq!(carve_budget(&ItemBudget::default(), &used, &ask(Some(9_999), None)).unwrap(), ask(Some(9_999), None));
    }

    #[test]
    fn worker_paths_must_sit_inside_the_lead_lease() {
        let lead = subtree_lease("lead", &spec(&["crates/engine/**"]));
        assert_eq!(check_worker_paths(&lead, &spec(&["crates/engine/src/a.rs", "crates/engine/tests"])), Ok(()));
        assert_eq!(
            check_worker_paths(&lead, &spec(&["crates/ui/src/a.rs"])),
            Err(LeadRefusal::PathOutsideLease { path: "crates/ui/src/a.rs".into() })
        );
        assert_eq!(
            check_worker_paths(&lead, &spec(&["crates/*/src/a.rs"])),
            Err(LeadRefusal::PathOutsideLease { path: "crates/*/src/a.rs".into() })
        );
        assert_eq!(check_worker_paths(&subtree_lease("l", &spec(&[])), &spec(&["anything"])), Ok(()));
    }

    #[test]
    fn two_leads_cannot_lease_overlapping_subtrees() {
        let registry = crate::path_leases::PathLeaseRegistry::new([subtree_lease("a", &spec(&["crates/engine/**"]))]);
        assert!(registry.check(&subtree_lease("b", &spec(&["crates/ui/**"]))).is_ok());
        assert!(registry.check(&subtree_lease("b", &spec(&["crates/engine/src"]))).is_err());
    }

    #[test]
    fn the_manager_gets_a_bounded_digest_and_none_of_the_report() {
        let report = format!("merged the slice\n{}", "leaf noise ".repeat(2_000));
        let text = digest_for_manager("item", "chat", &report);
        assert!(approx_tokens(&text) <= mast_proto::MAX_LEAD_DIGEST_TOKENS);
        assert!(text.starts_with("[Lead digest, item item, chat chat]"));
        assert!(text.contains("merged the slice"));
        assert_eq!(check_context_size(&"x".repeat(32_000)), Ok(()));
        assert!(check_context_size(&"x".repeat(32_004)).is_err());
    }

    #[test]
    fn the_packet_carries_the_leads_slice() {
        let mut s = spec(&["crates/engine/**"]);
        s.goal = "ship it".into();
        s.item_budget.max_tokens = Some(5);
        let packet = context_packet("lead", &s, "see the contract");
        assert!(packet.render().contains("ship it") && packet.render().contains("crates/engine/**"));
        assert_eq!(packet.budget.max_tokens, Some(5));
    }

    #[test]
    fn a_report_with_scope_and_token_lines_still_digests_within_the_cap() {
        let digest_lines = format!(
            "Scope: edited outside the task's ownedPaths (flagged, not reverted): {}\nTokens: {{\"inputTokens\":123456,\"turns\":40}}",
            (0..80).map(|n| format!("crates/engine/src/some/long/path_{n}.rs")).collect::<Vec<_>>().join(", ")
        );
        let report = format!("Slice merged, 2 PRs open.\n{}\n{digest_lines}", "detail ".repeat(2_000));
        let out = digest_for_manager("item", "chat", &report);
        assert!(out.starts_with("[Lead digest"), "{out}");
        assert!(mast_proto::approx_tokens(&out) <= mast_proto::MAX_LEAD_DIGEST_TOKENS, "{} bytes", out.len());
        assert!(out.contains("Slice merged, 2 PRs open."));
        // Lines past the cap are cut, not the headline.
        let short = format!("Done.\n{digest_lines}");
        let out = digest_for_manager("item", "chat", &short);
        assert!(out.starts_with("[Lead digest"), "{out}");
        assert!(mast_proto::approx_tokens(&out) <= mast_proto::MAX_LEAD_DIGEST_TOKENS, "{} bytes", out.len());
    }
}
