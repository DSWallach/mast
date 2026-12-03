//! "Set Manager… / Set Coordinator…": the rules behind the entry and its
//! dialog. Pure functions over the Work Outline snapshot, so the context menu,
//! the Details button and the dialog all refuse for the same reason.
//!
//! The dialog is a front end to the engine's role launch (Start Chat with a
//! standing role and the parent role's chat); nothing here creates, adopts or
//! reparents a role itself. An item's "Manager" is the engine's Lead: only a
//! project has a `StandingRoleKind::Manager`.

use mast_proto::{StandingRoleKind, WorkItemView, WorkOutlineSnapshot};

use super::model;

/// Which of the three design-A variations the dialog draws:
/// `MAST_ROLES_VARIANT` = 1, 2 or 3 (default 1).
// TODO(roles-variants): remove after David's pick
pub(crate) fn roles_variant() -> u8 {
    match std::env::var("MAST_ROLES_VARIANT").as_deref() {
        Ok("2") => 2,
        Ok("3") => 3,
        _ => 1,
    }
}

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

/// The reason the entries show while [`ITEM_ROLES_SUPPORTED`] is off.
pub(crate) const ITEM_ROLES_PENDING: &str = "Available once item roles are enabled";

/// The role the user is setting on an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RoleChoice {
    Manager,
    Coordinator,
}

impl RoleChoice {
    pub(crate) fn index(self) -> usize {
        match self {
            Self::Manager => 0,
            Self::Coordinator => 1,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Manager => "Manager",
            Self::Coordinator => "Coordinator",
        }
    }

    /// The engine role this choice starts on a non-project item: an item's
    /// Manager is a Lead.
    pub(crate) fn standing_kind(self) -> StandingRoleKind {
        match self {
            Self::Manager => StandingRoleKind::Lead,
            Self::Coordinator => StandingRoleKind::Coordinator,
        }
    }

    /// What the role does, for its card.
    pub(crate) fn blurb(self) -> &'static str {
        match self {
            Self::Manager => "Reads, plans and delegates. Read-only: its workers do the writing.",
            Self::Coordinator => "Writes and lands the item's work itself, reporting to the role above.",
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

    /// Filled fraction of the meter, capped at 1.
    pub(crate) fn fraction(&self) -> f32 {
        (self.chars as f32 / self.limit as f32).min(1.0)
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
/// or an item Manager): the role the new one reports to. A Coordinator has no
/// role children, so it is passed over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParentRole {
    pub kind: StandingRoleKind,
    pub scope_item_id: String,
    pub scope_title: String,
    pub chat_id: String,
}

pub(crate) fn nearest_live_role(snapshot: &WorkOutlineSnapshot, item_id: &str) -> Option<ParentRole> {
    let path = model::item_path(snapshot, item_id);
    path.iter().rev().skip(1).find_map(|ancestor: &&WorkItemView| {
        snapshot
            .standing_roles
            .iter()
            .filter(|role| role.scope_item_id == ancestor.id && can_parent(role.role))
            .find_map(|role| {
                Some(ParentRole {
                    kind: role.role,
                    scope_item_id: ancestor.id.clone(),
                    scope_title: ancestor.title.clone(),
                    chat_id: role.current_chat_id.clone()?,
                })
            })
    })
}

fn can_parent(kind: StandingRoleKind) -> bool {
    matches!(kind, StandingRoleKind::Manager | StandingRoleKind::Lead)
}

/// The reports-to chain, outermost first: the roles above the item, then the
/// item and its new role, as labels.
pub(crate) fn reports_to_chain(
    snapshot: &WorkOutlineSnapshot,
    item_id: &str,
    choice: RoleChoice,
) -> Vec<String> {
    let path = model::item_path(snapshot, item_id);
    let mut chain = Vec::new();
    for (ix, item) in path.iter().enumerate() {
        let last = ix + 1 == path.len();
        if last {
            chain.push(format!("{} \u{b7} {} (new)", choice.name(), item.title.trim()));
            continue;
        }
        for role in snapshot
            .standing_roles
            .iter()
            .filter(|role| role.scope_item_id == item.id && role.current_chat_id.is_some())
        {
            // A Coordinator above takes no sub-roles: the new role reports
            // past it, so it is not in the chain.
            let name = match role.role {
                StandingRoleKind::Manager | StandingRoleKind::Lead => "Manager",
                _ => continue,
            };
            chain.push(format!("{name} \u{b7} {}", item.title.trim()));
        }
    }
    chain
}

/// Why Set Manager / Set Coordinator would be refused for `item_id`, if so.
pub(crate) fn refusal(
    snapshot: Option<&WorkOutlineSnapshot>,
    item_id: &str,
    choice: RoleChoice,
) -> Option<String> {
    refusal_with(snapshot, item_id, choice, ITEM_ROLES_SUPPORTED)
}

/// [`refusal`] with the item-roles gate given, so the rules behind it stay
/// testable while the gate is off.
fn refusal_with(
    snapshot: Option<&WorkOutlineSnapshot>,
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
    // One item role per item, whichever kind (the engine refuses a second).
    if let Some(held) = [StandingRoleKind::Lead, StandingRoleKind::Coordinator]
        .into_iter()
        .find(|kind| snapshot.standing_role(*kind, item_id).is_some_and(|role| role.current_chat_id.is_some()))
    {
        let name = if held == StandingRoleKind::Coordinator { "Coordinator" } else { "Manager" };
        return Some(format!("This item already has a {name}"));
    }
    if nearest_live_role(snapshot, item_id).is_none() {
        return Some("A running Manager above this item must exist first".into());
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
        assert_eq!(refusal_with(Some(&snapshot), API_AUTH, RoleChoice::Manager, true), None);
        let parent = nearest_live_role(&snapshot, API_AUTH).unwrap();
        assert_eq!((parent.scope_item_id.as_str(), parent.chat_id.as_str()), (API, CHAT_API));
        let chain = reports_to_chain(&snapshot, API_AUTH, RoleChoice::Manager);
        assert_eq!(chain.len(), 2);
        assert!(chain[0].starts_with("Manager \u{b7} ") && chain[1].ends_with("(new)"));
    }

    #[test]
    fn refusals_name_their_reason() {
        let mut snapshot = snapshot();
        let reason = |snapshot: &WorkOutlineSnapshot, item: &str, choice| refusal_with(Some(snapshot), item, choice, true).unwrap();
        assert!(reason(&snapshot, API, RoleChoice::Manager).contains("project"));
        assert_eq!(refusal(None, API_AUTH, RoleChoice::Manager).unwrap(), "This Space's outline is not loaded");
        // An item Manager is the engine's Lead; one item role per item.
        snapshot.standing_roles.push(role(StandingRoleKind::Lead, API_AUTH, "other"));
        assert!(reason(&snapshot, API_AUTH, RoleChoice::Manager).contains("already has a Manager"));
        assert!(reason(&snapshot, API_AUTH, RoleChoice::Coordinator).contains("already has a Manager"));
        snapshot.standing_roles.retain(|role| role.scope_item_id != API_AUTH);
        snapshot.standing_roles.push(role(StandingRoleKind::Coordinator, API_AUTH, "other"));
        assert!(reason(&snapshot, API_AUTH, RoleChoice::Manager).contains("already has a Coordinator"));
        snapshot.standing_roles.retain(|role| role.scope_item_id != API);
        snapshot.standing_roles.retain(|role| role.scope_item_id != API_AUTH);
        assert!(reason(&snapshot, API_AUTH, RoleChoice::Manager).contains("running Manager above"));
    }

    #[test]
    fn an_oversized_packet_is_refused_with_the_overage() {
        let mut snapshot = snapshot();
        snapshot.items.iter_mut().find(|i| i.id == API_AUTH).unwrap().description =
            Some("x".repeat(PACKET_LIMIT + 10));
        let packet = role_packet(&snapshot, API_AUTH);
        assert!(packet.over() && packet.fraction() == 1.0);
        assert!(refusal_with(Some(&snapshot), API_AUTH, RoleChoice::Manager, true).unwrap().contains("over the 8000 limit"));
    }

    #[test]
    fn item_role_entries_are_enabled_and_start_the_engine_item_roles() {
        const { assert!(ITEM_ROLES_SUPPORTED && COORDINATORS_SUPPORTED) };
        let snapshot = snapshot();
        for choice in [RoleChoice::Manager, RoleChoice::Coordinator] {
            assert_eq!(refusal(Some(&snapshot), API_AUTH, choice), None);
        }
        assert_eq!(RoleChoice::Manager.standing_kind(), StandingRoleKind::Lead);
        assert_eq!(RoleChoice::Coordinator.standing_kind(), StandingRoleKind::Coordinator);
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
        let parent = nearest_live_role(&snapshot, "auth-child").unwrap();
        assert_eq!(parent.chat_id, CHAT_API);
        let chain = reports_to_chain(&snapshot, "auth-child", RoleChoice::Manager);
        assert_eq!(chain.len(), 2, "{chain:?}");
        snapshot.standing_roles.push(role(StandingRoleKind::Lead, API_AUTH, "lead"));
        snapshot.standing_roles.retain(|role| role.role != StandingRoleKind::Coordinator);
        assert_eq!(nearest_live_role(&snapshot, "auth-child").unwrap().chat_id, "lead");
    }
}
