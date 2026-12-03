//! "Set Role…": the rules behind the entry and its popover. Pure functions
//! over the Work Outline snapshot, so the context menu, the Details button
//! and the popover all refuse for the same reason,
//! and the popover shows the engine's tier limits (depth, sub-roles per role,
//! roles per project, no roles under a Coordinator) before a launch is tried.
//!
//! The popover is a front end to the engine's role launch (Start Chat with a
//! standing role and the parent role's chat); nothing here creates, adopts or
//! reparents a role itself. An item takes a Lead or a Coordinator: only a
//! project has a `StandingRoleKind::Manager`. Beside its item role, an item
//! may also take one Reviewer and one Verifier: leaf check roles that report
//! to the item's nearest live Manager, Lead or Coordinator and take no slot.
//!
//! With the Space's chats (the popover), the depth rule is the engine's own
//! [`mast_engine::coordination_tier::check_role_parent`] over the chat tree,
//! and a role whose holder chat is archived is not live, so the popover never
//! offers a launch the engine would refuse.

use mast_proto::{StandingRoleKind, WorkOutlineSnapshot};

use super::model;

/// Largest context packet a role's first prompt may carry, in characters.
pub(crate) const PACKET_LIMIT: usize = 8_000;

/// Whether this host can run Coordinators.
pub(crate) const COORDINATORS_SUPPORTED: bool = true;

/// Whether this host can start a role on a non-project item.
pub(crate) const ITEM_ROLES_SUPPORTED: bool = true;

/// "Use an existing chat" with nothing to pick.
pub(crate) const ITEM_ROLE_NO_CANDIDATES: &str = "No ordinary chat in this Space can take this role";

/// At most this many chats are offered for "Use an existing chat".
const MAX_ADOPT_CANDIDATES: usize = 8;

/// Chats that may fill an item role: live, in this Space, top-level, not a
/// side chat or scheduled run, and never in a role. Most recent first. The
/// host checks the rest (and the launch rules) when it adopts.
pub(crate) fn adoptable_role_chats(
    snapshot: &mast_proto::WorkOutlineSnapshot,
    chats: &[mast_proto::Chat],
    space_id: &str,
) -> Vec<(String, String)> {
    let in_a_role = |id: &str| snapshot.standing_roles.iter().any(|role| role.chain.iter().any(|chat| chat == id));
    let mut rows: Vec<&mast_proto::Chat> = chats
        .iter()
        .filter(|chat| {
            chat.space_id.as_deref() == Some(space_id)
                && !chat.archived
                && chat.parent_chat_id.is_none()
                && chat.side_of.is_none()
                && chat.scheduled_task.is_none()
                && chat.standing_role_successor.is_none()
                && !in_a_role(&chat.id)
        })
        .collect();
    let recent = |chat: &mast_proto::Chat| chat.last_message_at.unwrap_or(chat.created_at);
    rows.sort_by(|a, b| recent(b).cmp(&recent(a)).then_with(|| a.id.cmp(&b.id)));
    rows.into_iter()
        .take(MAX_ADOPT_CANDIDATES)
        .map(|chat| (chat.id.clone(), chat.title.clone().unwrap_or_else(|| "Untitled chat".into())))
        .collect()
}

/// Whether `chat_id` has a live child that is not a Reviewer or Verifier:
/// such a chat runs Workers, so it cannot take a check role (the host refuses
/// it too). "Use an existing chat" hides it under Reviewer and Verifier.
pub(crate) fn runs_live_workers(
    snapshot: &mast_proto::WorkOutlineSnapshot,
    chats: &[mast_proto::Chat],
    chat_id: &str,
) -> bool {
    chats.iter().any(|child| {
        !child.archived && child.parent_chat_id.as_deref() == Some(chat_id) && !is_check_role_chat(snapshot, child)
    })
}

/// The Verifier card's hint when the item's Verifier would run read-only:
/// its parent (the nearest live Manager, Lead or Coordinator) is stored
/// read-only and is not a Lead (whose cap is workspace-write), so the
/// Verifier cannot build.
pub(crate) const VERIFIER_BUILDS_UNAVAILABLE: &str = "Parent is read-only; builds unavailable";

/// Whether a Verifier on `item_id` would run read-only under its parent.
pub(crate) fn verifier_runs_read_only(
    snapshot: &WorkOutlineSnapshot,
    chats: &[mast_proto::Chat],
    item_id: &str,
) -> bool {
    nearest_check_parent(snapshot, Some(chats), item_id).is_some_and(|parent| {
        parent.kind != StandingRoleKind::Lead
            && chats.iter().find(|chat| chat.id == parent.chat_id).and_then(|chat| chat.config.as_ref()).is_some_and(
                |config| config.sandbox == mast_proto::SandboxLevel::ReadOnly,
            )
    })
}

/// The reason the entries show while [`ITEM_ROLES_SUPPORTED`] is off.
pub(crate) const ITEM_ROLES_PENDING: &str = "Available once item roles are enabled";

/// The role the user is setting on an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RoleChoice {
    Lead,
    Coordinator,
    Reviewer,
    Verifier,
}

impl RoleChoice {
    /// Every choice, in card order.
    pub(crate) const ALL: [RoleChoice; 4] = [Self::Lead, Self::Coordinator, Self::Reviewer, Self::Verifier];

    pub(crate) fn index(self) -> usize {
        match self {
            Self::Lead => 0,
            Self::Coordinator => 1,
            Self::Reviewer => 2,
            Self::Verifier => 3,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Lead => "Lead",
            Self::Coordinator => "Coordinator",
            Self::Reviewer => "Reviewer",
            Self::Verifier => "Verifier",
        }
    }

    /// The engine role this choice starts on a non-project item.
    pub(crate) fn standing_kind(self) -> StandingRoleKind {
        match self {
            Self::Lead => StandingRoleKind::Lead,
            Self::Coordinator => StandingRoleKind::Coordinator,
            Self::Reviewer => StandingRoleKind::Reviewer,
            Self::Verifier => StandingRoleKind::Verifier,
        }
    }

    /// A Reviewer or Verifier: a leaf check role outside the tier's caps.
    pub(crate) fn is_check(self) -> bool {
        self.standing_kind().is_check_role()
    }

    /// What the role does, for its card.
    pub(crate) fn blurb(self) -> &'static str {
        match self {
            Self::Lead => "Reads, plans and delegates. Read-only: its workers do the writing.",
            Self::Coordinator => "Writes and lands the item's work itself, reporting to the role above.",
            Self::Reviewer => "Reviews the item's work and reports findings. Never commits or sets status.",
            Self::Verifier => "Runs the item's builds and tests through the slot gate and reports.",
        }
    }
}

/// The context packet the role's first prompt would carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RolePacket {
    pub chars: usize,
    pub limit: usize,
}

impl RolePacket {
    pub(crate) fn over(&self) -> bool {
        self.chars > self.limit
    }
}

/// Title, description, effective instructions and children of `item_id`.
pub(crate) fn role_packet(snapshot: &WorkOutlineSnapshot, item_id: &str) -> RolePacket {
    let chars = |text: &str| text.chars().count();
    let Some(item) = snapshot.item(item_id) else {
        return RolePacket { chars: 0, limit: PACKET_LIMIT };
    };
    let children: usize = item
        .child_ids
        .iter()
        .filter_map(|id| snapshot.item(id))
        .map(|child| chars(&child.title) + 2)
        .sum();
    let total = chars(&item.title)
        + item.description.as_deref().map_or(0, chars)
        + snapshot.effective_instructions(item_id).rendered_chars as usize
        + children;
    RolePacket { chars: total, limit: PACKET_LIMIT }
}

/// The nearest live role above `item_id` that can take a sub-role (a Manager
/// or a Lead): the role the new one reports to. A Coordinator has no
/// role children, so it is passed over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParentRole {
    pub kind: StandingRoleKind,
    pub scope_item_id: String,
    pub scope_title: String,
    pub chat_id: String,
}

/// The role a new item role on `item_id` reports to: the nearest live
/// Manager or Lead above it, as [`roles_above`] sees liveness (a Lead on a
/// Completed or archived item has handed its subtree back). The launch, the
/// reports-to chain and [`tier_refusal`] all use this one pick.
///
/// `chats` are the Space's chats when known: a role whose holder chat is
/// archived is then not live, as the engine sees it.
pub(crate) fn nearest_live_role(
    snapshot: &WorkOutlineSnapshot,
    chats: Option<&[mast_proto::Chat]>,
    item_id: &str,
) -> Option<ParentRole> {
    roles_above(snapshot, chats, item_id).into_iter().filter(|role| can_parent(role.role)).find_map(|role| parent_role(snapshot, role))
}

fn parent_role(snapshot: &WorkOutlineSnapshot, role: &mast_proto::StandingRole) -> Option<ParentRole> {
    let scope = snapshot.item(&role.scope_item_id)?;
    Some(ParentRole {
        kind: role.role,
        scope_item_id: scope.id.clone(),
        scope_title: scope.title.clone(),
        chat_id: role.current_chat_id.clone()?,
    })
}

/// The role a Reviewer or Verifier on `item_id` reports to: the deepest live
/// Manager, Lead or Coordinator whose item is `item_id` or encloses it, as
/// the engine's `deepest_live_role` picks it.
///
/// The engine takes the role with the greatest item depth
/// (`max_by_key(item_depth)`) among those whose scope contains the item.
/// Walking the item's path from the item itself upward and stopping at the
/// first item with a live role finds that same depth. Should one item hold
/// two such roles, both take the one with the greater role id, so the pick
/// never depends on registry order.
pub(crate) fn nearest_check_parent(
    snapshot: &WorkOutlineSnapshot,
    chats: Option<&[mast_proto::Chat]>,
    item_id: &str,
) -> Option<ParentRole> {
    let path = model::item_path(snapshot, item_id);
    path.iter().rev().find_map(|item| {
        snapshot
            .standing_roles
            .iter()
            .filter(|role| role.scope_item_id == item.id && is_check_parent(role.role) && role_live(snapshot, chats, role))
            .max_by(|a, b| a.id.cmp(&b.id))
            .and_then(|role| parent_role(snapshot, role))
    })
}

fn is_check_parent(kind: StandingRoleKind) -> bool {
    matches!(kind, StandingRoleKind::Manager | StandingRoleKind::Lead | StandingRoleKind::Coordinator)
}

/// The chat a new `choice` on `item_id` launches under, if any.
pub(crate) fn launch_parent(
    snapshot: &WorkOutlineSnapshot,
    chats: Option<&[mast_proto::Chat]>,
    item_id: &str,
    choice: RoleChoice,
) -> Option<ParentRole> {
    if choice.is_check() { nearest_check_parent(snapshot, chats, item_id) } else { nearest_live_role(snapshot, chats, item_id) }
}

fn can_parent(kind: StandingRoleKind) -> bool {
    matches!(kind, StandingRoleKind::Manager | StandingRoleKind::Lead)
}

/// One step of the reports-to chain: a role above the item, or the new role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChainLink {
    pub kind: StandingRoleKind,
    pub title: String,
    /// The role being set (the last link).
    pub new: bool,
}

impl ChainLink {
    pub(crate) fn role_name(&self) -> &'static str {
        role_name(self.kind)
    }

    pub(crate) fn label(&self) -> String {
        let label = format!("{} \u{b7} {}", self.role_name(), self.title);
        if self.new { format!("{label} (new)") } else { label }
    }
}

fn role_name(kind: StandingRoleKind) -> &'static str {
    match kind {
        StandingRoleKind::Manager => "Manager",
        StandingRoleKind::Lead => "Lead",
        StandingRoleKind::Coordinator => "Coordinator",
        StandingRoleKind::Assistant => "Assistant",
        StandingRoleKind::SpaceManager => "Space Manager",
        StandingRoleKind::Reviewer => "Reviewer",
        StandingRoleKind::Verifier => "Verifier",
    }
}

/// The reports-to chain, outermost first: the Managers and Leads above the
/// item, then the item and its new role.
/// A Reviewer or Verifier's chain also shows a Coordinator, and the role on
/// the item itself, since either can be the role it reports to.
pub(crate) fn reports_to_links(
    snapshot: &WorkOutlineSnapshot,
    chats: Option<&[mast_proto::Chat]>,
    item_id: &str,
    choice: RoleChoice,
) -> Vec<ChainLink> {
    let path = model::item_path(snapshot, item_id);
    let mut chain = Vec::new();
    let shown = |kind: StandingRoleKind| if choice.is_check() { is_check_parent(kind) } else { can_parent(kind) };
    for (ix, item) in path.iter().enumerate() {
        let title = item.title.trim().to_owned();
        let last = ix + 1 == path.len();
        if !last || choice.is_check() {
            // A Coordinator above takes no sub-roles: it is not in an item role's chain.
            for role in snapshot
                .standing_roles
                .iter()
                .filter(|role| role.scope_item_id == item.id && shown(role.role) && role_live(snapshot, chats, role))
            {
                chain.push(ChainLink { kind: role.role, title: title.clone(), new: false });
            }
        }
        if last {
            chain.push(ChainLink { kind: choice.standing_kind(), title, new: true });
        }
    }
    chain
}

/// [`reports_to_links`] as labels.
pub(crate) fn reports_to_chain(
    snapshot: &WorkOutlineSnapshot,
    item_id: &str,
    choice: RoleChoice,
) -> Vec<String> {
    reports_to_links(snapshot, None, item_id, choice).iter().map(ChainLink::label).collect()
}

/// Whether `role` can take reports now, as the engine's launch sees it: its
/// holder is set, its item is not archived, and an item role's item is not
/// Completed (a Completed item has handed its subtree back). With `chats`,
/// the holder chat must also exist and not be archived (the engine's
/// `RoleParentNotLive`); without them that part is left to the popover.
fn role_live(snapshot: &WorkOutlineSnapshot, chats: Option<&[mast_proto::Chat]>, role: &mast_proto::StandingRole) -> bool {
    let Some(item) = snapshot.item(&role.scope_item_id) else {
        return false;
    };
    let Some(holder) = role.current_chat_id.as_deref() else {
        return false;
    };
    item.archived_at.is_none()
        && !(is_item_role(role.role) && item.status == mast_proto::WorkItemStatus::Completed)
        && chats.is_none_or(|chats| chats.iter().any(|chat| chat.id == holder && !chat.archived))
}

/// Whether `chat` holds a Reviewer or Verifier, or is the first start of
/// one: like the engine, such a chat takes none of its parent's slots.
fn is_check_role_chat(snapshot: &WorkOutlineSnapshot, chat: &mast_proto::Chat) -> bool {
    snapshot
        .standing_roles
        .iter()
        .any(|role| role.role.is_check_role() && role.current_chat_id.as_deref() == Some(chat.id.as_str()))
        || chat.standing_role_provisional().is_some_and(|tag| {
            [StandingRoleKind::Reviewer, StandingRoleKind::Verifier]
                .iter()
                .any(|kind| tag.starts_with(&mast_proto::standing_role_provisional_tag(*kind, "")))
        })
}

/// The engine's view of one chat, built from the Space's chats and the
/// outline's roles: the same input its `check_role_parent` reads.
fn chat_node(snapshot: &WorkOutlineSnapshot, chats: &[mast_proto::Chat], id: &str) -> Option<mast_engine::coordination_tier::ChatNode> {
    let chat = chats.iter().find(|chat| chat.id == id)?;
    Some(mast_engine::coordination_tier::ChatNode {
        parent: chat.parent_chat_id.clone(),
        role: snapshot.standing_roles.iter().find(|role| role.current_chat_id.as_deref() == Some(id)).map(|role| role.role),
        remote_parent: false,
    })
}

fn is_item_role(kind: StandingRoleKind) -> bool {
    matches!(kind, StandingRoleKind::Lead | StandingRoleKind::Coordinator)
}

/// The live Managers, Leads and Coordinators above `item_id` (not on it),
/// nearest first, up to and including the nearest Manager.
fn roles_above<'a>(
    snapshot: &'a WorkOutlineSnapshot,
    chats: Option<&[mast_proto::Chat]>,
    item_id: &str,
) -> Vec<&'a mast_proto::StandingRole> {
    let path = model::item_path(snapshot, item_id);
    let mut out = Vec::new();
    for ancestor in path.iter().rev().skip(1) {
        let mut here: Vec<&mast_proto::StandingRole> = snapshot
            .standing_roles
            .iter()
            .filter(|role| {
                role.scope_item_id == ancestor.id
                    && matches!(role.role, StandingRoleKind::Manager | StandingRoleKind::Lead | StandingRoleKind::Coordinator)
                    && role_live(snapshot, chats, role)
            })
            .collect();
        here.sort_by_key(|role| role.role != StandingRoleKind::Manager);
        if let Some(role) = here.first() {
            out.push(*role);
            if role.role == StandingRoleKind::Manager {
                break;
            }
        }
    }
    out
}

/// Why the engine's role launch would refuse a new role on `item_id` because
/// of where it sits in the role tree: under a Coordinator, too deep, its
/// parent full, or the project full, with the limits from `mast_proto`.
/// Stricter than the engine on one point: any live Coordinator above the
/// item refuses here (the nearest role in [`roles_above`]), where the engine
/// only checks the parent chat's role.
///
/// The parent's sub-roles and Workers are counted as the engine counts them:
/// the parent role chat's unarchived child chats, a sub-role being one whose
/// chat holds a Lead or Coordinator on another item, Completed or not. Those
/// counts need `chats`; without them (the Details buttons) they are left to
/// the popover, which has them.
fn tier_refusal(snapshot: &WorkOutlineSnapshot, counted: Option<Counted<'_>>, item_id: &str) -> Option<String> {
    let chats = counted.map(|counted| counted.chats);
    let adopting = counted.and_then(|counted| counted.adopting);
    let above = roles_above(snapshot, chats, item_id);
    let title = |id: &str| snapshot.item(id).map_or_else(String::new, |item| item.title.trim().to_owned());
    let parent = *above.first()?;
    if parent.role == StandingRoleKind::Coordinator {
        return Some(format!(
            "{}: \u{201c}{}\u{201d} has a Coordinator",
            mast_engine::coordination_tier::LEAF_REFUSAL,
            title(&parent.scope_item_id)
        ));
    }
    if parent.role == StandingRoleKind::Lead {
        let too_deep = |worker_depth: usize| {
            format!(
                "Too deep: its Workers would be at depth {worker_depth}, over the limit of {} (Manager \u{2192} item role \u{2192} sub-role \u{2192} Worker)",
                mast_proto::MAX_LEAD_HIERARCHY_DEPTH
            )
        };
        match (chats, parent.current_chat_id.as_deref()) {
            // The engine's own check over the chat tree: depth counts the
            // parent chat's ancestors up to the nearest Manager, whatever the
            // item tree says.
            (Some(chats), Some(parent_chat)) => {
                let node = |id: &str| chat_node(snapshot, chats, id);
                match mast_engine::coordination_tier::check_role_parent(Some(parent_chat), &node) {
                    Ok(()) => {}
                    Err(mast_engine::coordination_tier::LeadRefusal::TooDeep { depth }) => return Some(too_deep(depth)),
                    Err(refusal) => return Some(refusal.to_string()),
                }
            }
            // No chats (the Details buttons): the item tree's estimate. Leads
            // between the new role and its Manager (the parent included): the
            // new role sits one below them and its Workers one more.
            _ => {
                let leads = above.iter().take_while(|role| role.role != StandingRoleKind::Manager).count();
                let worker_depth = leads + 2;
                if worker_depth > usize::from(mast_proto::MAX_LEAD_HIERARCHY_DEPTH) {
                    return Some(too_deep(worker_depth));
                }
            }
        }
        if let (Some(chats), Some(parent_chat)) = (chats, parent.current_chat_id.as_deref()) {
            let children: Vec<&mast_proto::Chat> =
                chats
                .iter()
                .filter(|chat| {
                    chat.parent_chat_id.as_deref() == Some(parent_chat)
                        && !chat.archived
                        && Some(chat.id.as_str()) != adopting
                        // A Reviewer or Verifier takes none of the parent's slots.
                        && !is_check_role_chat(snapshot, chat)
                })
                .collect();
            let sub_roles = children
                .iter()
                .filter(|chat| {
                    snapshot.standing_roles.iter().any(|role| {
                        is_item_role(role.role)
                            && role.scope_item_id != item_id
                            && role.current_chat_id.as_deref() == Some(chat.id.as_str())
                    })
                })
                .count();
            if sub_roles >= mast_proto::MAX_SUB_ROLES_PER_ROLE {
                return Some(format!(
                    "The Lead of \u{201c}{}\u{201d} already has {} sub-roles, the most one role can hold",
                    title(&parent.scope_item_id),
                    mast_proto::MAX_SUB_ROLES_PER_ROLE
                ));
            }
            // A sub-role counts as one of its parent's Workers.
            if children.len() >= mast_proto::MAX_WORKERS_PER_LEAD {
                return Some(format!(
                    "The Lead of \u{201c}{}\u{201d} already has {} Workers, the most one Lead can hold",
                    title(&parent.scope_item_id),
                    mast_proto::MAX_WORKERS_PER_LEAD
                ));
            }
        }
    }
    let chat_live = |id: &str| chats.is_none_or(|chats| chats.iter().any(|chat| chat.id == id && !chat.archived));
    let project = snapshot.project_root(item_id).map(|root| root.id.clone());
    let in_project = snapshot
        .standing_roles
        .iter()
        .filter(|role| is_item_role(role.role) && role.scope_item_id != item_id)
        // A project's own Coordinator is the project's role, not an item role.
        .filter(|role| Some(&role.scope_item_id) != project.as_ref())
        .filter(|role| snapshot.project_root(&role.scope_item_id).map(|root| &root.id) == project.as_ref())
        // As the engine counts: a Completed item's role has handed its slot
        // back; an archived item's role keeps it while its chat is unarchived.
        .filter(|role| snapshot.item(&role.scope_item_id).is_none_or(|it| it.status != mast_proto::WorkItemStatus::Completed))
        .filter(|role| role.current_chat_id.as_deref().is_some_and(chat_live))
        .count();
    if in_project >= mast_proto::MAX_LEADS_PER_PROJECT {
        return Some(format!(
            "This project already runs {} Leads and Coordinators, the most it can hold",
            mast_proto::MAX_LEADS_PER_PROJECT
        ));
    }
    None
}

/// Why Set Lead / Set Coordinator would be refused for `item_id`, if so.
pub(crate) fn refusal(
    snapshot: Option<&WorkOutlineSnapshot>,
    item_id: &str,
    choice: RoleChoice,
) -> Option<String> {
    refusal_with(snapshot, None, item_id, choice, ITEM_ROLES_SUPPORTED)
}

/// [`refusal`] with the Space's chats, so the parent's sub-role and Worker
/// counts match the engine's. `adopting` is the existing chat that would take
/// the role; like the engine, the counts leave it out. The popover uses this.
pub(crate) fn refusal_with_chats(
    snapshot: Option<&WorkOutlineSnapshot>,
    chats: &[mast_proto::Chat],
    item_id: &str,
    adopting: Option<&str>,
    choice: RoleChoice,
) -> Option<String> {
    refusal_with(snapshot, Some(Counted { chats, adopting }), item_id, choice, ITEM_ROLES_SUPPORTED)
}

/// The chats the launch counts, and the chat being adopted (left out).
#[derive(Clone, Copy)]
struct Counted<'a> {
    chats: &'a [mast_proto::Chat],
    adopting: Option<&'a str>,
}

/// Why the Set Lead / Set Coordinator entries are greyed out, if so: only
/// when there is no popover to show (no outline, no item, an archived item, a
/// project). Every other refusal opens the popover, which says why inline.
pub(crate) fn entry_refusal(snapshot: Option<&WorkOutlineSnapshot>, item_id: &str) -> Option<String> {
    let Some(snapshot) = snapshot else {
        return refusal(None, item_id, RoleChoice::Lead);
    };
    let reason = refusal_with(Some(snapshot), None, item_id, RoleChoice::Lead, ITEM_ROLES_SUPPORTED)?;
    let structural = snapshot.item(item_id).is_none_or(|item| item.archived_at.is_some() || item.is_project)
        || !ITEM_ROLES_SUPPORTED;
    structural.then_some(reason)
}

/// [`refusal`] with the item-roles gate given, so the rules behind it stay
/// testable while the gate is off.
fn refusal_with(
    snapshot: Option<&WorkOutlineSnapshot>,
    chats: Option<Counted<'_>>,
    item_id: &str,
    choice: RoleChoice,
    item_roles: bool,
) -> Option<String> {
    let Some(snapshot) = snapshot else {
        return Some("This Space's outline is not loaded".into());
    };
    let Some(item) = snapshot.item(item_id) else {
        return Some("That work item is gone".into());
    };
    if item.archived_at.is_some() {
        return Some("Restore the work item first".into());
    }
    if item.is_project {
        return Some("A project's Manager is set from its own row".into());
    }
    if !item_roles {
        return Some(ITEM_ROLES_PENDING.into());
    }
    if choice == RoleChoice::Coordinator && !COORDINATORS_SUPPORTED {
        return Some(format!("{}s are not available on this host yet", choice.name()));
    }
    if choice.is_check() {
        return check_refusal(snapshot, chats.map(|counted| counted.chats), item_id, choice);
    }
    // One item role per item, whichever kind (the engine refuses a second).
    if let Some(held) = [StandingRoleKind::Lead, StandingRoleKind::Coordinator]
        .into_iter()
        .find(|kind| snapshot.standing_role(*kind, item_id).is_some_and(|role| role.current_chat_id.is_some()))
    {
        let name = if held == StandingRoleKind::Coordinator { "Coordinator" } else { "Lead" };
        return Some(format!("This item already has a {name}"));
    }
    if roles_above(snapshot, chats.map(|counted| counted.chats), item_id).is_empty() {
        return Some("A running Manager or Lead above this item must exist first".into());
    }
    if let Some(reason) = tier_refusal(snapshot, chats, item_id) {
        return Some(reason);
    }
    let packet = role_packet(snapshot, item_id);
    if packet.over() {
        return Some(format!(
            "The context packet is {} characters over the {} limit: shorten the description or instructions",
            packet.chars - packet.limit,
            packet.limit
        ));
    }
    None
}

/// Why a Reviewer or Verifier on `item_id` would be refused: one of each per
/// item (a holder whose chat is archived has left), and a live Manager, Lead
/// or Coordinator on or above the item to report to. A check role takes no
/// sub-role, project or Worker slot and carries no context packet.
fn check_refusal(
    snapshot: &WorkOutlineSnapshot,
    chats: Option<&[mast_proto::Chat]>,
    item_id: &str,
    choice: RoleChoice,
) -> Option<String> {
    let held = snapshot.standing_role(choice.standing_kind(), item_id).and_then(|role| role.current_chat_id.as_deref()).is_some_and(|holder| {
        chats.is_none_or(|chats| chats.iter().any(|chat| chat.id == holder && !chat.archived))
    });
    if held {
        return Some(format!("This item already has a {}", choice.name()));
    }
    if nearest_check_parent(snapshot, chats, item_id).is_none() {
        return Some("A running Manager, Lead or Coordinator on or above this item must exist first".into());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work_outline::store::fixture_ids::*;
    use crate::work_outline::store::fixture_snapshot;

    fn role(kind: StandingRoleKind, item: &str, chat: &str) -> mast_proto::StandingRole {
        mast_proto::StandingRole {
            id: mast_proto::standing_role_id(kind, item),
            role: kind,
            scope_item_id: item.into(),
            current_chat_id: Some(chat.into()),
            chain: vec![chat.into()],
            fallback_chain: Vec::new(),
            state: mast_proto::StandingRoleState::Idle,
            worker_model: None,
            read_only: None,
            disabled_at_ms: None,
        }
    }

    fn manager(item: &str, chat: &str) -> mast_proto::StandingRole {
        role(StandingRoleKind::Manager, item, chat)
    }

    /// `API` is a project holding a running Manager; `API_AUTH` is its child.
    fn snapshot() -> WorkOutlineSnapshot {
        let mut snapshot = fixture_snapshot("s1");
        snapshot.items.iter_mut().find(|i| i.id == API).unwrap().is_project = true;
        snapshot.standing_roles.push(manager(API, CHAT_API));
        snapshot
    }

    #[test]
    fn a_child_of_a_live_role_may_set_a_manager_and_reports_to_it() {
        let snapshot = snapshot();
        assert_eq!(refusal_with(Some(&snapshot), None, API_AUTH, RoleChoice::Lead, true), None);
        let parent = nearest_live_role(&snapshot, None, API_AUTH).unwrap();
        assert_eq!((parent.scope_item_id.as_str(), parent.chat_id.as_str()), (API, CHAT_API));
        let chain = reports_to_chain(&snapshot, API_AUTH, RoleChoice::Lead);
        assert_eq!(chain.len(), 2);
        assert!(chain[0].starts_with("Manager \u{b7} ") && chain[1].ends_with("(new)"));
    }

    #[test]
    fn refusals_name_their_reason() {
        let mut snapshot = snapshot();
        let reason = |snapshot: &WorkOutlineSnapshot, item: &str, choice| refusal_with(Some(snapshot), None, item, choice, true).unwrap();
        assert!(reason(&snapshot, API, RoleChoice::Lead).contains("project"));
        assert_eq!(refusal(None, API_AUTH, RoleChoice::Lead).unwrap(), "This Space's outline is not loaded");
        // An Lead is the engine's Lead; one item role per item.
        snapshot.standing_roles.push(role(StandingRoleKind::Lead, API_AUTH, "other"));
        assert!(reason(&snapshot, API_AUTH, RoleChoice::Lead).contains("already has a Lead"));
        assert!(reason(&snapshot, API_AUTH, RoleChoice::Coordinator).contains("already has a Lead"));
        snapshot.standing_roles.retain(|role| role.scope_item_id != API_AUTH);
        snapshot.standing_roles.push(role(StandingRoleKind::Coordinator, API_AUTH, "other"));
        assert!(reason(&snapshot, API_AUTH, RoleChoice::Lead).contains("already has a Coordinator"));
        snapshot.standing_roles.retain(|role| role.scope_item_id != API);
        snapshot.standing_roles.retain(|role| role.scope_item_id != API_AUTH);
        assert!(reason(&snapshot, API_AUTH, RoleChoice::Lead).contains("running Manager or Lead above"));
    }

    #[test]
    fn an_oversized_packet_is_refused_with_the_overage() {
        let mut snapshot = snapshot();
        snapshot.items.iter_mut().find(|i| i.id == API_AUTH).unwrap().description =
            Some("x".repeat(PACKET_LIMIT + 10));
        let packet = role_packet(&snapshot, API_AUTH);
        assert!(packet.over());
        assert!(refusal_with(Some(&snapshot), None, API_AUTH, RoleChoice::Lead, true).unwrap().contains("over the 8000 limit"));
    }

    #[test]
    fn item_role_entries_are_enabled_and_start_the_engine_item_roles() {
        const { assert!(ITEM_ROLES_SUPPORTED && COORDINATORS_SUPPORTED) };
        let snapshot = snapshot();
        for choice in RoleChoice::ALL {
            assert_eq!(refusal(Some(&snapshot), API_AUTH, choice), None);
        }
        assert_eq!(RoleChoice::Lead.standing_kind(), StandingRoleKind::Lead);
        assert_eq!(RoleChoice::Coordinator.standing_kind(), StandingRoleKind::Coordinator);
    }

    /// `LAUNCH` is a project with a running Manager; every item is Active.
    /// `extra` adds Active children: (id, parent).
    fn tier_snapshot(extra: &[(&str, &str)]) -> WorkOutlineSnapshot {
        let mut snapshot = fixture_snapshot("s1");
        for item in &mut snapshot.items {
            item.status = mast_proto::WorkItemStatus::Active;
        }
        snapshot.items.iter_mut().find(|i| i.id == LAUNCH).unwrap().is_project = true;
        let template = snapshot.items.iter().find(|i| i.id == UI).unwrap().clone();
        for (id, parent) in extra {
            let mut child = template.clone();
            child.id = (*id).into();
            child.title = format!("Item {id}");
            child.parent_work_item_id = Some((*parent).into());
            child.raw_parent_work_item_id = Some((*parent).into());
            child.child_ids.clear();
            child.chat_ids.clear();
            snapshot.items.iter_mut().find(|i| i.id == *parent).unwrap().child_ids.push(child.id.clone());
            snapshot.items.push(child);
        }
        snapshot.standing_roles.push(manager(LAUNCH, "mgr"));
        snapshot
    }

    fn tier(snapshot: &WorkOutlineSnapshot, item: &str) -> Option<String> {
        refusal_with(Some(snapshot), None, item, RoleChoice::Lead, true)
    }

    /// A chat as the engine lists it: `parent` is its parent chat.
    fn chat(id: &str, parent: Option<&str>, archived: bool) -> mast_proto::Chat {
        serde_json::from_value(serde_json::json!({
            "id": id, "deviceId": "dev", "archived": archived, "parentChatId": parent,
            "createdAt": "2026-12-01T12:00:00Z",
        }))
        .expect("chat")
    }

    fn tier_with(snapshot: &WorkOutlineSnapshot, chats: &[mast_proto::Chat], item: &str) -> Option<String> {
        refusal_with(Some(snapshot), Some(Counted { chats, adopting: None }), item, RoleChoice::Lead, true)
    }

    #[test]
    fn a_role_under_a_coordinator_is_refused_inline() {
        let mut snapshot = tier_snapshot(&[]);
        snapshot.standing_roles.push(role(StandingRoleKind::Coordinator, API, "coord"));
        let reason = tier(&snapshot, API_AUTH).unwrap();
        assert!(reason.contains(mast_engine::coordination_tier::LEAF_REFUSAL) && reason.contains("API"), "{reason}");
        // A sibling outside the Coordinator's scope is fine.
        assert_eq!(tier(&snapshot, UI), None);
    }

    #[test]
    fn a_sub_role_is_allowed_and_depth_four_is_refused() {
        let mut snapshot = tier_snapshot(&[("deep", API_AUTH)]);
        snapshot.standing_roles.push(role(StandingRoleKind::Lead, API, "lead"));
        assert_eq!(tier(&snapshot, API_AUTH), None, "a sub-role of a Lead sits at depth 2");
        let chain = reports_to_links(&snapshot, None, API_AUTH, RoleChoice::Lead);
        assert_eq!(chain.iter().map(|link| link.kind).collect::<Vec<_>>(), [
            StandingRoleKind::Manager,
            StandingRoleKind::Lead,
            StandingRoleKind::Lead
        ]);
        assert!(chain[2].new && chain[2].label().ends_with("(new)"));
        snapshot.standing_roles.push(role(StandingRoleKind::Lead, API_AUTH, "sub"));
        let reason = tier(&snapshot, "deep").unwrap();
        assert!(reason.contains("depth 4") && reason.contains("limit of 3"), "{reason}");
    }

    #[test]
    fn a_third_sub_role_is_refused_counting_the_parent_chats_children() {
        let mut snapshot = tier_snapshot(&[("b", API), ("c", API)]);
        snapshot.standing_roles.push(role(StandingRoleKind::Lead, API, "lead"));
        snapshot.standing_roles.push(role(StandingRoleKind::Lead, API_AUTH, "sub-1"));
        snapshot.standing_roles.push(role(StandingRoleKind::Coordinator, "b", "sub-2"));
        let mut chats = vec![chat("lead", None, false), chat("sub-1", Some("lead"), false), chat("sub-2", None, false)];
        // The engine counts by chat parent: a role chat that is not the
        // Lead's child is not its sub-role, whatever the item tree says.
        assert_eq!(tier_with(&snapshot, &chats, "c"), None, "the second sub-role fits");
        chats[2].parent_chat_id = Some("lead".into());
        let reason = tier_with(&snapshot, &chats, "c").unwrap();
        assert!(reason.contains("already has 2 sub-roles"), "{reason}");
        // A Completed sub-role still holds its slot until its chat is archived.
        snapshot.items.iter_mut().find(|i| i.id == "b").unwrap().status = mast_proto::WorkItemStatus::Completed;
        assert!(tier_with(&snapshot, &chats, "c").unwrap().contains("already has 2 sub-roles"));
        chats[2].archived = true;
        assert_eq!(tier_with(&snapshot, &chats, "c"), None);
        // Without the chats (the Details buttons) the popover has the last word.
        chats[2].archived = false;
        assert_eq!(refusal(Some(&snapshot), "c", RoleChoice::Lead), None);
    }

    #[test]
    fn a_lead_with_its_workers_full_takes_no_sub_role() {
        let mut snapshot = tier_snapshot(&[]);
        snapshot.standing_roles.push(role(StandingRoleKind::Lead, API, "lead"));
        let mut chats = vec![chat("lead", None, false)];
        chats.extend((0..mast_proto::MAX_WORKERS_PER_LEAD).map(|ix| chat(&format!("w{ix}"), Some("lead"), false)));
        let reason = tier_with(&snapshot, &chats, API_AUTH).unwrap();
        assert!(reason.contains(&format!("already has {} Workers", mast_proto::MAX_WORKERS_PER_LEAD)), "{reason}");
        chats[1].archived = true;
        assert_eq!(tier_with(&snapshot, &chats, API_AUTH), None);
    }

    #[test]
    fn adopting_one_of_the_leads_own_chats_leaves_it_out_of_the_count() {
        let mut snapshot = tier_snapshot(&[]);
        snapshot.standing_roles.push(role(StandingRoleKind::Lead, API, "lead"));
        let mut chats = vec![chat("lead", None, false)];
        chats.extend((0..mast_proto::MAX_WORKERS_PER_LEAD).map(|ix| chat(&format!("w{ix}"), Some("lead"), false)));
        let adopt = |adopting| refusal_with_chats(Some(&snapshot), &chats, API_AUTH, adopting, RoleChoice::Lead);
        assert!(adopt(None).is_some(), "a new chat would be one Worker too many");
        assert_eq!(adopt(Some("w0")), None, "the adopted Worker is already counted");
    }

    #[test]
    fn a_chat_with_live_workers_is_flagged_for_check_roles() {
        let mut snapshot = tier_snapshot(&[]);
        snapshot.standing_roles.push(role(StandingRoleKind::Reviewer, API, "rev"));
        let busy = |chats: &[mast_proto::Chat]| runs_live_workers(&snapshot, chats, "host");
        assert!(!busy(&[chat("host", None, false)]), "no children");
        assert!(busy(&[chat("host", None, false), chat("w", Some("host"), false)]), "a live Worker");
        assert!(!busy(&[chat("host", None, false), chat("w", Some("host"), true)]), "an archived Worker");
        assert!(!busy(&[chat("host", None, false), chat("rev", Some("host"), false)]), "a check-role child");
        // A half-started Reviewer (provisional, not yet in the outline's roles)
        // is a check-role child too, not a Worker.
        let mut half = chat("half", Some("host"), false);
        half.standing_role_successor = Some(mast_proto::standing_role_provisional_marker(StandingRoleKind::Reviewer, UI, "op"));
        assert!(!busy(&[chat("host", None, false), half]), "a provisional check-role child");
    }

    #[test]
    fn a_fifth_role_in_a_project_is_refused() {
        let mut snapshot = tier_snapshot(&[("x1", LAUNCH), ("x2", LAUNCH), ("x3", LAUNCH)]);
        for (item, chat) in [(API, "r1"), (UI, "r2"), ("x1", "r3")] {
            snapshot.standing_roles.push(role(StandingRoleKind::Lead, item, chat));
        }
        assert_eq!(tier(&snapshot, "x3"), None, "the fourth role fits");
        snapshot.standing_roles.push(role(StandingRoleKind::Coordinator, "x2", "r4"));
        let reason = tier(&snapshot, "x3").unwrap();
        assert!(reason.contains("already runs 4 Leads and Coordinators"), "{reason}");
        // An archived item's role still counts, as in the engine; a Completed
        // item's role or an archived role chat does not.
        snapshot.items.iter_mut().find(|i| i.id == "x2").unwrap().archived_at = Some(1);
        assert!(tier(&snapshot, "x3").is_some());
        let chats: Vec<mast_proto::Chat> =
            ["mgr", "r1", "r2", "r3"].map(|id| chat(id, None, false)).into_iter().chain([chat("r4", None, true)]).collect();
        assert_eq!(tier_with(&snapshot, &chats, "x3"), None);
        snapshot.items.iter_mut().find(|i| i.id == "x2").unwrap().archived_at = None;
        snapshot.items.iter_mut().find(|i| i.id == "x2").unwrap().status = mast_proto::WorkItemStatus::Completed;
        assert_eq!(tier(&snapshot, "x3"), None);
        // A role in another project does not count.
        assert_eq!(tier(&snapshot, HOUSEKEEPING).as_deref(), Some("A running Manager or Lead above this item must exist first"));
    }

    #[test]
    fn a_lead_on_a_completed_or_archived_item_is_passed_over_everywhere() {
        // M (LAUNCH) -> A (API, Lead) -> B (API_AUTH): with A Completed, the
        // launch, the chain and the tier check all go to the Manager.
        let mut snapshot = tier_snapshot(&[]);
        snapshot.standing_roles.push(role(StandingRoleKind::Lead, API, "lead"));
        assert_eq!(nearest_live_role(&snapshot, None, API_AUTH).unwrap().chat_id, "lead");
        for done in [true, false] {
            let api = snapshot.items.iter_mut().find(|i| i.id == API).unwrap();
            if done {
                api.status = mast_proto::WorkItemStatus::Completed;
            } else {
                api.status = mast_proto::WorkItemStatus::Active;
                api.archived_at = Some(1);
            }
            let parent = nearest_live_role(&snapshot, None, API_AUTH).unwrap();
            assert_eq!((parent.kind, parent.chat_id.as_str()), (StandingRoleKind::Manager, "mgr"));
            let chain = reports_to_links(&snapshot, None, API_AUTH, RoleChoice::Lead);
            assert_eq!(chain.iter().map(|link| link.kind).collect::<Vec<_>>(), [
                StandingRoleKind::Manager,
                StandingRoleKind::Lead
            ]);
            assert!(chain[1].new);
            assert_eq!(tier(&snapshot, API_AUTH), None, "a top-level role under the Manager");
        }
    }

    #[test]
    fn a_coordinator_above_is_passed_over_for_the_parent_and_the_chain() {
        let mut snapshot = snapshot();
        let item = snapshot.items.iter().find(|i| i.id == API_AUTH).unwrap().clone();
        let mut child = item.clone();
        child.id = "auth-child".into();
        child.title = "Auth child".into();
        child.parent_work_item_id = Some(API_AUTH.into());
        child.raw_parent_work_item_id = Some(API_AUTH.into());
        child.child_ids.clear();
        snapshot.items.iter_mut().find(|i| i.id == API_AUTH).unwrap().child_ids.push(child.id.clone());
        snapshot.items.push(child);
        snapshot.standing_roles.push(role(StandingRoleKind::Coordinator, API_AUTH, "coord"));
        let parent = nearest_live_role(&snapshot, None, "auth-child").unwrap();
        assert_eq!(parent.chat_id, CHAT_API);
        let chain = reports_to_chain(&snapshot, "auth-child", RoleChoice::Lead);
        assert_eq!(chain.len(), 2, "{chain:?}");
        // A live Lead (its item not Completed) is the parent.
        snapshot.items.iter_mut().find(|i| i.id == API_AUTH).unwrap().status = mast_proto::WorkItemStatus::Active;
        snapshot.standing_roles.push(role(StandingRoleKind::Lead, API_AUTH, "lead"));
        snapshot.standing_roles.retain(|role| role.role != StandingRoleKind::Coordinator);
        assert_eq!(nearest_live_role(&snapshot, None, "auth-child").unwrap().chat_id, "lead");
    }

    fn check(snapshot: &WorkOutlineSnapshot, chats: Option<&[mast_proto::Chat]>, item: &str, choice: RoleChoice) -> Option<String> {
        refusal_with(Some(snapshot), chats.map(|chats| Counted { chats, adopting: None }), item, choice, true)
    }

    #[test]
    fn a_reviewer_and_verifier_report_to_the_nearest_role_one_of_each() {
        let mut snapshot = tier_snapshot(&[]);
        for choice in [RoleChoice::Reviewer, RoleChoice::Verifier] {
            assert!(choice.is_check());
            assert_eq!(check(&snapshot, None, API_AUTH, choice), None);
            assert_eq!(launch_parent(&snapshot, None, API_AUTH, choice).unwrap().chat_id, "mgr");
        }
        // The role on the item itself is the nearest, a Coordinator included.
        snapshot.standing_roles.push(role(StandingRoleKind::Coordinator, API_AUTH, "coord"));
        let parent = launch_parent(&snapshot, None, API_AUTH, RoleChoice::Reviewer).unwrap();
        assert_eq!((parent.kind, parent.chat_id.as_str()), (StandingRoleKind::Coordinator, "coord"));
        let chain = reports_to_links(&snapshot, None, API_AUTH, RoleChoice::Reviewer);
        assert_eq!(chain.iter().map(|link| link.kind).collect::<Vec<_>>(), [
            StandingRoleKind::Manager,
            StandingRoleKind::Coordinator,
            StandingRoleKind::Reviewer
        ]);
        // One of each per item; the other kind is still free.
        snapshot.standing_roles.push(role(StandingRoleKind::Reviewer, API_AUTH, "rev"));
        assert_eq!(check(&snapshot, None, API_AUTH, RoleChoice::Reviewer).as_deref(), Some("This item already has a Reviewer"));
        assert_eq!(check(&snapshot, None, API_AUTH, RoleChoice::Verifier), None);
        // A Reviewer is never a parent: the Verifier still reports to the Coordinator.
        assert_eq!(launch_parent(&snapshot, None, API_AUTH, RoleChoice::Verifier).unwrap().chat_id, "coord");
        // A holder whose chat is archived has left the role.
        let chats = ["mgr", "coord"].map(|id| chat(id, None, false)).into_iter().chain([chat("rev", Some("coord"), true)]).collect::<Vec<_>>();
        assert_eq!(check(&snapshot, Some(&chats), API_AUTH, RoleChoice::Reviewer), None);
        // No live role on or above the item: nothing to report to.
        snapshot.standing_roles.clear();
        assert!(check(&snapshot, None, API_AUTH, RoleChoice::Verifier).unwrap().contains("Manager, Lead or Coordinator"));
    }

    #[test]
    fn check_roles_take_no_sub_role_or_worker_slot() {
        let mut snapshot = tier_snapshot(&[]);
        snapshot.standing_roles.push(role(StandingRoleKind::Lead, API, "lead"));
        let mut chats = vec![chat("mgr", None, false), chat("lead", Some("mgr"), false)];
        chats.extend((0..mast_proto::MAX_WORKERS_PER_LEAD).map(|ix| chat(&format!("w{ix}"), Some("lead"), false)));
        // A full Lead still takes a Reviewer: it is outside the caps.
        assert!(check(&snapshot, Some(&chats), API_AUTH, RoleChoice::Lead).is_some());
        assert_eq!(check(&snapshot, Some(&chats), API_AUTH, RoleChoice::Reviewer), None);
        // A Reviewer chat under the Lead is not one of its Workers.
        chats.pop();
        snapshot.standing_roles.push(role(StandingRoleKind::Reviewer, API, "rev"));
        chats.push(chat("rev", Some("lead"), false));
        assert_eq!(check(&snapshot, Some(&chats), API_AUTH, RoleChoice::Lead), None);
        // Nor is a first start that has not taken the role yet.
        snapshot.standing_roles.retain(|role| role.role != StandingRoleKind::Reviewer);
        chats.last_mut().unwrap().standing_role_successor =
            Some(mast_proto::standing_role_provisional_tag(StandingRoleKind::Verifier, API));
        assert_eq!(check(&snapshot, Some(&chats), API_AUTH, RoleChoice::Lead), None);
    }

    /// FIX B: with the chats, depth is the engine's chat-ancestry rule, in
    /// both directions where the item tree says otherwise.
    #[test]
    fn depth_follows_chat_ancestry_where_the_item_tree_disagrees() {
        let max = usize::from(mast_proto::MAX_LEAD_HIERARCHY_DEPTH);
        // Item tree: Manager -> Lead (API) -> Lead (API_AUTH) -> "deep".
        let mut snapshot = tier_snapshot(&[("deep", API_AUTH)]);
        snapshot.standing_roles.push(role(StandingRoleKind::Lead, API, "lead"));
        snapshot.standing_roles.push(role(StandingRoleKind::Lead, API_AUTH, "sub"));
        let deep = format!("depth {}", max + 1);
        assert!(tier(&snapshot, "deep").unwrap().contains(&deep), "the item tree's estimate");
        // The sub-role chat was adopted straight under the Manager: the engine
        // sees one Lead above, so the launch fits.
        let mut chats = vec![chat("mgr", None, false), chat("lead", Some("mgr"), false), chat("sub", Some("mgr"), false)];
        assert_eq!(tier_with(&snapshot, &chats, "deep"), None);
        assert_eq!(
            mast_engine::coordination_tier::check_role_parent(Some("sub"), &|id| chat_node(&snapshot, &chats, id)),
            Ok(())
        );
        // The other way: one Lead in the item tree, but its chat sits under
        // another Lead's chat, so the engine refuses and so does the popover.
        snapshot.standing_roles.retain(|role| role.scope_item_id != API_AUTH);
        assert_eq!(tier(&snapshot, API_AUTH), None, "the item tree's estimate");
        chats[2] = chat("x", Some("mgr"), false);
        snapshot.standing_roles.push(role(StandingRoleKind::Lead, UI, "x"));
        chats[1].parent_chat_id = Some("x".into());
        assert!(tier_with(&snapshot, &chats, API_AUTH).unwrap().contains(&deep));
    }

    /// FIX C: a Lead whose chat is archived is not live, so the popover
    /// offers the Manager as the parent, a launch the engine takes.
    #[test]
    fn a_lead_whose_chat_is_archived_is_passed_over_with_the_chats() {
        let mut snapshot = tier_snapshot(&[]);
        snapshot.standing_roles.push(role(StandingRoleKind::Lead, API, "lead"));
        let chats = vec![chat("mgr", None, false), chat("lead", Some("mgr"), true)];
        assert_eq!(nearest_live_role(&snapshot, None, API_AUTH).unwrap().chat_id, "lead", "without chats");
        for choice in RoleChoice::ALL {
            assert_eq!(check(&snapshot, Some(&chats), API_AUTH, choice), None, "{choice:?}");
            let parent = launch_parent(&snapshot, Some(&chats), API_AUTH, choice).unwrap();
            assert_eq!((parent.kind, parent.chat_id.as_str()), (StandingRoleKind::Manager, "mgr"));
            assert!(chats.iter().any(|chat| chat.id == parent.chat_id && !chat.archived));
            let node = |id: &str| chat_node(&snapshot, &chats, id);
            assert_eq!(mast_engine::coordination_tier::check_role_parent(Some(&parent.chat_id), &node), Ok(()));
        }
        let chain = reports_to_links(&snapshot, Some(&chats), API_AUTH, RoleChoice::Lead);
        assert_eq!(chain.iter().map(|link| link.kind).collect::<Vec<_>>(), [
            StandingRoleKind::Manager,
            StandingRoleKind::Lead
        ]);
    }

    #[test]
    fn a_check_parent_is_the_engines_deepest_live_role() {
        let mut snapshot = snapshot();
        let parent = |snapshot: &WorkOutlineSnapshot, item| nearest_check_parent(snapshot, None, item).map(|p| p.chat_id);
        // The Manager on API is the nearest role for API itself and its child.
        assert_eq!(parent(&snapshot, API_AUTH).as_deref(), Some(CHAT_API));
        // A role on the item itself is deeper, so it wins. The fixture has
        // API_AUTH Completed, where an item role is not live.
        snapshot.items.iter_mut().find(|i| i.id == API_AUTH).unwrap().status = mast_proto::WorkItemStatus::Active;
        snapshot.standing_roles.push(role(StandingRoleKind::Lead, API_AUTH, "lead"));
        assert_eq!(parent(&snapshot, API_AUTH).as_deref(), Some("lead"));
        assert_eq!(parent(&snapshot, API).as_deref(), Some(CHAT_API), "a role below the item is not above it");
        // Two at one depth: the greater role id wins ("lead:" over
        // "coordinator:"), as in the engine, whatever the registry order.
        snapshot.standing_roles.push(role(StandingRoleKind::Coordinator, API_AUTH, "coord"));
        assert_eq!(parent(&snapshot, API_AUTH).as_deref(), Some("lead"));
        snapshot.standing_roles.reverse();
        assert_eq!(parent(&snapshot, API_AUTH).as_deref(), Some("lead"), "registry order does not matter");
    }

    #[test]
    fn a_verifier_under_a_read_only_parent_that_is_not_a_lead_cannot_build() {
        let configured = |id: &str, sandbox| {
            let mut row = chat(id, None, false);
            row.config = Some(mast_proto::ChatConfig {
                harness: mast_proto::HarnessId::ClaudeCode,
                model: None,
                reasoning: None,
                model_options: Default::default(),
                sandbox,
                auto_approve: false,
                approval_rules: false,
            });
            row
        };
        let (ro, ww) = (mast_proto::SandboxLevel::ReadOnly, mast_proto::SandboxLevel::WorkspaceWrite);
        let mut snapshot = snapshot();
        // Under the Manager on API: read-only means no builds, workspace-write builds.
        assert!(verifier_runs_read_only(&snapshot, &[configured(CHAT_API, ro)], API_AUTH));
        assert!(!verifier_runs_read_only(&snapshot, &[configured(CHAT_API, ww)], API_AUTH));
        // A read-only Lead's cap is workspace-write: its Verifier still builds.
        snapshot.items.iter_mut().find(|i| i.id == API_AUTH).unwrap().status = mast_proto::WorkItemStatus::Active;
        snapshot.standing_roles.push(role(StandingRoleKind::Lead, API_AUTH, "lead"));
        assert!(!verifier_runs_read_only(&snapshot, &[configured(CHAT_API, ro), configured("lead", ro)], API_AUTH));
    }
}
