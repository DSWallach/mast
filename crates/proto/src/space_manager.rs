//! The Space Manager: one standing role per Space, scoped by the Space id
//! (row id `spaceManager:<spaceId>`). The user turns it on and off; a chat
//! holding it administers the whole Space read-only (see
//! `AgentRoleProfile::SpaceManager`).

use serde::{Deserialize, Serialize};

/// Params of `SetSpaceManagerEnabled`. Turning on creates the role with no
/// chat (or clears the turn-off of an existing one, keeping its chain);
/// turning off clears the holder, keeps the chain, and has the Space's owner
/// drop the holder's pending wakes and tell it. A repeated `operationId`
/// changes nothing. Turning off while a hand-off is pending is refused;
/// retry once it finishes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetSpaceManagerEnabledParams {
    pub space_id: String,
    pub enabled: bool,
    /// 1 to 128 characters; reuse it only to retry this same change.
    pub operation_id: String,
}

/// Reply of `SetSpaceManagerEnabled`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetSpaceManagerEnabledReply {
    /// The role after the call.
    pub role: Option<crate::StandingRole>,
    /// False for a replayed operation or a role already in that state.
    pub changed: bool,
}

/// Params of `StartSpaceManager`: start a new chat as the Space's Space
/// Manager. The role must be on and have no live holder. The chat runs in
/// the Space's folder, read-only, with no work item. The chat id derives from
/// `operationId`, so a retry after a crash finishes the same start once.
/// Forwarded to the Space's host, which needs `space-manager-v1`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartSpaceManagerParams {
    pub space_id: String,
    /// The first message. Absent: a short default asking it to read the Space.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<crate::ChatConfig>,
    pub operation_id: String,
    /// Set by the engine when it forwards the call to the Space's host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_device_id: Option<String>,
}

/// Reply of `StartSpaceManager`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartSpaceManagerReply {
    pub chat_id: String,
    /// True when this operation had already started the chat.
    pub replayed: bool,
}

/// Params of `SetSpaceManagerBulkConfirmation`: the user's choice to let the
/// Space Manager apply outline changes over 10 items without the dry run and
/// "Approve bulk change" Required Action. Only the user's UI or RPC sets it;
/// it is not reachable through `mast_manage` or any agent tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetSpaceManagerBulkConfirmationParams {
    pub space_id: String,
    pub skip_bulk_confirmation: bool,
    pub operation_id: String,
}
