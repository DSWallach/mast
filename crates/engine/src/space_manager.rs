//! The Space Manager's user-facing settings: turning the role on and off and
//! the "Skip bulk confirmation" choice. Both are synced registry writes, so
//! any device may make them; the Space's host reacts to a turn-off (see
//! `OrchestratorWakes::complete_disabled_space_managers`). Starting and
//! handing off its chat live with the launch service
//! (`work_outline_launch::space_manager_launch`).
//!
//! The role's rights are never stored on the chat: every tool call derives
//! them from the live role row (`RegistryDoc::space_manager_space_of_chat`),
//! so a turn-off, a hand-off or a deleted Space takes them away at the next
//! call.

pub mod digest;

use mast_proto::{
    SetSpaceManagerBulkConfirmationParams, SetSpaceManagerEnabledParams,
    SetSpaceManagerEnabledReply, StartSpaceManagerParams, StartSpaceManagerReply,
};

use crate::work_outline_launch::WorkItemLaunchService;
use crate::workspace_host::WorkspaceHost;

/// Turn the Space Manager on or off and return the role as it now stands.
pub fn set_enabled(
    workspace: &WorkspaceHost,
    p: &SetSpaceManagerEnabledParams,
) -> Result<SetSpaceManagerEnabledReply, String> {
    let toggle = workspace.set_space_manager_enabled(&p.space_id, p.enabled, &p.operation_id)?;
    Ok(SetSpaceManagerEnabledReply {
        role: workspace.space_manager(&p.space_id),
        changed: toggle.changed,
    })
}

/// Record the user's bulk-confirmation choice. Reached only from the user's
/// RPC surface: the agent tools and `mast_manage` have no path to it.
pub fn set_bulk_confirmation(
    workspace: &WorkspaceHost,
    p: &SetSpaceManagerBulkConfirmationParams,
) -> Result<(), String> {
    workspace.set_space_manager_skip_bulk_confirmation(
        &p.space_id,
        p.skip_bulk_confirmation,
        &p.operation_id,
    )
}

/// Start a new chat as the Space's Space Manager (RPC `StartSpaceManager`,
/// `mast_manage` op `StartSpaceManager`). The steps live with the launch
/// service, whose chat-creation and turn-queueing helpers they reuse; it
/// refuses unless the role is on, this device hosts the Space and no chat
/// holds the role, and completes once per operation id.
pub async fn start(
    launch: &WorkItemLaunchService,
    p: &StartSpaceManagerParams,
) -> Result<StartSpaceManagerReply, mast_proto::WorkOutlineError> {
    launch.start_space_manager(p).await
}
