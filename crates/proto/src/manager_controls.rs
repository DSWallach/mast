//! Manager controls: put an existing chat into a project's vacant Manager slot
//! ("Use Existing Chat"). Hand Off of an occupied slot stays on
//! `HandOffOrchestrator`; the holder and its hand-off history are read from
//! the project's [`crate::StandingRole`] (`currentChatId`, `chain`, `state`).

use serde::{Deserialize, Serialize};

/// Params of `AdoptManagerChat`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdoptManagerChatParams {
    /// The project whose Manager slot is vacant.
    pub project_item_id: String,
    /// The existing chat that becomes the Manager. It keeps its transcript
    /// and receives the Manager's instructions on its next turn.
    pub chat_id: String,
    /// Required, for audit and tracing. A retry is idempotent by chat: while
    /// `chatId` still holds the slot the call succeeds with `replayed: true`;
    /// once the slot has moved on (a hand-off) a retry is refused like any
    /// adoption into an occupied slot.
    pub operation_id: String,
    /// Set by the engine when it forwards the call to the chat's host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_device_id: Option<String>,
    /// The slot to fill. Absent = the project's Manager (`projectItemId` is a
    /// project). `lead` or `coordinator` fills an item role on
    /// `projectItemId` with the same checks as starting one: the item, its
    /// parent role, depth, the role cap, one role per item, the parent's
    /// budget and lease; the chat is moved under its parent role's chat.
    /// Only hosts with `item-role-adopt-v1` read it, so callers gate on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<crate::StandingRoleKind>,
}

/// Reply of `AdoptManagerChat`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdoptManagerChatReply {
    /// The project's Manager role after the call.
    pub role: crate::StandingRole,
    /// True when the chat already held the slot (a retry or a second click).
    pub replayed: bool,
}

/// Why a chat cannot be adopted. The wire message is `refusal.to_string()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdoptRefusal {
    NotAProject,
    ChatMissing,
    OtherSpace,
    NotOrdinary,
    NotAncestor,
    /// A Manager tried to adopt a chat that is neither below it nor assigned
    /// inside its own project.
    NotInCallerScope,
    Other(String),
}

impl std::fmt::Display for AdoptRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAProject => f.write_str("only a project has a Manager slot"),
            Self::ChatMissing => f.write_str("chat does not exist"),
            Self::OtherSpace => f.write_str("the chat belongs to another Space"),
            Self::NotOrdinary => f.write_str("only an ordinary chat can take a role: not a worker, side chat, scheduled run, or a chat that holds a role"),
            Self::NotAncestor => f.write_str("unauthorized: only the user, or the Manager of an enclosing project, can put a chat into this project's Manager slot"),
            Self::NotInCallerScope => f.write_str("unauthorized: a Manager can adopt only a chat below it or a chat assigned inside its own project"),
            Self::Other(message) => f.write_str(message),
        }
    }
}

/// Params of `ReparentChat`: make `chatId` a child of `parentChatId`
/// (`null` detaches it). Worker updates and `report_to_parent` follow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReparentChatParams {
    pub chat_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_chat_id: Option<String>,
    /// Required. A retry that finds the chat already under the parent
    /// succeeds with `replayed: true`.
    pub operation_id: String,
    /// Set by the engine when it forwards the call to the chat's host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_device_id: Option<String>,
}

/// Reply of `ReparentChat`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReparentChatReply {
    pub chat_id: String,
    pub parent_chat_id: Option<String>,
    pub replayed: bool,
}

/// Why a reparent was refused. The wire message is `refusal.to_string()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReparentRefusal {
    ChatMissing,
    /// The caller is not the user and the chat or the new parent is outside
    /// its scope.
    NotInScope,
    /// The chat holds a Lead or Manager role, and the new parent is neither
    /// the acting Manager nor a Manager.
    RoleNeedsManagerParent,
    Other(String),
}

impl std::fmt::Display for ReparentRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ChatMissing => f.write_str("chat does not exist"),
            Self::NotInScope => f.write_str("unauthorized: a Manager can only reparent chats inside its own project, under itself or another chat of that project"),
            Self::RoleNeedsManagerParent => f.write_str("a Lead or Manager chat can move only under a Manager"),
            Self::Other(message) => f.write_str(message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params_use_camel_case_and_omit_the_forward_target() {
        let p = AdoptManagerChatParams { project_item_id: "p".into(), chat_id: "c".into(), operation_id: "o".into(), target_device_id: None, role: None };
        assert_eq!(serde_json::to_value(&p).unwrap(), serde_json::json!({"projectItemId":"p","chatId":"c","operationId":"o"}));
    }

    #[test]
    fn reparent_params_use_camel_case_and_a_missing_parent_detaches() {
        let p = ReparentChatParams { chat_id: "c".into(), parent_chat_id: Some("p".into()), operation_id: "o".into(), target_device_id: None };
        assert_eq!(serde_json::to_value(&p).unwrap(), serde_json::json!({"chatId":"c","parentChatId":"p","operationId":"o"}));
        let detach: ReparentChatParams = serde_json::from_value(serde_json::json!({"chatId":"c","operationId":"o"})).unwrap();
        assert_eq!(detach.parent_chat_id, None);
    }
}
