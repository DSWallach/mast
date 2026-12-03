//! "Set Manager… / Set Coordinator…": the rules behind the entry and its
//! dialog. Pure functions over the Work Outline snapshot, so the context menu,
//! the Details button and the dialog all refuse for the same reason.
//!
//! The dialog is a front end to engine calls that already exist (Start Chat
//! with a standing role, `AdoptManagerChat`); nothing here creates, adopts or
//! reparents a role itself.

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
// TODO(A2): item roles (Lead/Coordinator via create_chat standingRole) come from
// work/roles-a2-coordinator; the integration pass flips this and wires the Start
// path in `open_start_chat_as`. True once `StandingRoleKind::Coordinator` and item roles land.
pub(crate) const COORDINATORS_SUPPORTED: bool = false;

/// Whether this host can start or adopt a role on a non-project item.
// TODO(A7): wire the dialog's Start / Use existing to the item-role start path
// A2 exposes (create_chat standingRole lead/coordinator), then flip this.
// Until then every Set Manager / Set Coordinator entry is disabled, never an
// entry that always errors.
pub(crate) const ITEM_ROLES_SUPPORTED: bool = false;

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

    /// The standing role this choice maps to, when the host has one.
    pub(crate) fn standing_kind(self) -> Option<StandingRoleKind> {
        match self {
            Self::Manager => Some(StandingRoleKind::Manager),
            // TODO(A2): Some(StandingRoleKind::Coordinator)
            Self::Coordinator => None,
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

/// The nearest live role above `item_id`: the role the new one reports to.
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
            .filter(|role| role.scope_item_id == ancestor.id)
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
            let name = match role.role {
                StandingRoleKind::Manager => "Manager",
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
    let gated = choice == RoleChoice::Coordinator && !COORDINATORS_SUPPORTED;
    let Some(kind) = choice.standing_kind().filter(|_| !gated) else {
        return Some(format!("{}s are not available on this host yet", choice.name()));
    };
    if snapshot
        .standing_role(kind, item_id)
        .is_some_and(|role| role.current_chat_id.is_some())
    {
        return Some(format!("This item already has a {}", choice.name()));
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

    fn manager(item: &str, chat: &str) -> mast_proto::StandingRole {
        mast_proto::StandingRole {
            id: mast_proto::standing_role_id(StandingRoleKind::Manager, item),
            role: StandingRoleKind::Manager,
            scope_item_id: item.into(),
            current_chat_id: Some(chat.into()),
            chain: vec![chat.into()],
            fallback_chain: Vec::new(),
            state: mast_proto::StandingRoleState::Idle,
            worker_model: None,
            read_only: None,
        }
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
        assert!(reason(&snapshot, API_AUTH, RoleChoice::Coordinator).contains("not available"));
        assert_eq!(refusal(None, API_AUTH, RoleChoice::Manager).unwrap(), "This Space's outline is not loaded");
        snapshot.standing_roles.push(manager(API_AUTH, "other"));
        assert!(reason(&snapshot, API_AUTH, RoleChoice::Manager).contains("already has a Manager"));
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
    fn every_item_role_entry_is_disabled_while_item_roles_are_off() {
        assert!(!ITEM_ROLES_SUPPORTED);
        let snapshot = snapshot();
        for choice in [RoleChoice::Manager, RoleChoice::Coordinator] {
            assert_eq!(refusal(Some(&snapshot), API_AUTH, choice).as_deref(), Some(ITEM_ROLES_PENDING));
        }
    }
}
