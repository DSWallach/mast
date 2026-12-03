//! Manager controls: "Use Existing Chat" for a project's vacant Manager slot.
//! A plain synchronous function so the `AdoptManagerChat` arm in `rpc.rs` stays
//! thin (see the STACK RULE there). It adds the project, chat-kind and caller
//! checks to [`WorkspaceHost::adopt_standing_role`], which owns the rest
//! (live holder, other role, archived chat, Space, host); it writes no second
//! hand-off or adoption path.

use crate::{WorkspaceHost, work_outline::WorkOutlineService};
use mast_proto::{AdoptManagerChatParams, AdoptManagerChatReply, AdoptRefusal, StandingRoleKind};

/// Who is asking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Actor<'a> {
    /// The user in the app, or an assistant the user designated to act as them.
    User,
    /// A chat's own agent tools.
    Chat(&'a str),
}

/// Replay is by chat, not by `operationId`: a retry while `chat_id` still holds
/// the slot returns it with `replayed`; after a hand-off moved the slot on, the
/// retry gets the usual refusal for an occupied slot.
pub fn adopt_manager_chat(
    workspace: &WorkspaceHost,
    outline: &WorkOutlineService,
    actor: Actor<'_>,
    p: &AdoptManagerChatParams,
) -> Result<AdoptManagerChatReply, AdoptRefusal> {
    if p.operation_id.trim().is_empty() {
        return Err(AdoptRefusal::Other("operationId is required".into()));
    }
    let space_id = workspace.work_item_space(&p.project_item_id).ok_or_else(|| AdoptRefusal::Other("the project does not exist".into()))?;
    let snapshot = outline.snapshot(&space_id);
    if !snapshot.item(&p.project_item_id).is_some_and(|item| item.is_project) {
        return Err(AdoptRefusal::NotAProject);
    }
    if let Actor::Chat(caller) = actor {
        // Only the current Manager of a strictly enclosing project: never the
        // project's own Manager, and never a worker or another Manager.
        let held = workspace.standing_role_of_chat(caller).filter(|role| role.role == StandingRoleKind::Manager);
        let ancestor = held.is_some_and(|role| role.scope_item_id != p.project_item_id && snapshot.is_within(&role.scope_item_id, &p.project_item_id));
        if !ancestor {
            return Err(AdoptRefusal::NotAncestor);
        }
    }
    let current = workspace.standing_role(StandingRoleKind::Manager, &p.project_item_id);
    if let Some(role) = current.filter(|role| role.current_chat_id.as_deref() == Some(p.chat_id.as_str())) {
        return Ok(AdoptManagerChatReply { role, replayed: true });
    }
    let chat = workspace.chat(&p.chat_id).ok().flatten().ok_or(AdoptRefusal::ChatMissing)?;
    if chat.space_id.as_deref() != Some(space_id.as_str()) {
        return Err(AdoptRefusal::OtherSpace);
    }
    if chat.parent_chat_id.is_some()
        || chat.side_of.is_some()
        || chat.scheduled_task.is_some()
        || workspace.chat_in_standing_role(&p.chat_id)
        || chat.standing_role_provisional().is_some()
    {
        return Err(AdoptRefusal::NotOrdinary);
    }
    let role = workspace
        .adopt_project_manager(&p.project_item_id, &p.chat_id)
        .map_err(AdoptRefusal::Other)?;
    Ok(AdoptManagerChatReply { role, replayed: false })
}

/// "Use an existing chat" for an item's Lead or Coordinator slot (`p.role`).
/// The chat checks match [`adopt_manager_chat`]; the role checks are a
/// launch's, run by [`WorkItemLaunchService::adopt_item_role`] under its gate.
/// A chat actor must hold a Manager or Lead whose item strictly encloses
/// this one.
pub async fn adopt_item_role_chat(
    workspace: &WorkspaceHost,
    outline: &WorkOutlineService,
    launch: &crate::work_outline_launch::WorkItemLaunchService,
    actor: Actor<'_>,
    p: &AdoptManagerChatParams,
) -> Result<AdoptManagerChatReply, AdoptRefusal> {
    let Some(kind) = p.role.filter(|kind| crate::coordination_tier::is_item_role(*kind)) else {
        return Err(AdoptRefusal::Other("only a Lead or Coordinator slot is filled here".into()));
    };
    if p.operation_id.trim().is_empty() {
        return Err(AdoptRefusal::Other("operationId is required".into()));
    }
    let item_id = &p.project_item_id;
    let space_id = workspace.work_item_space(item_id).ok_or_else(|| AdoptRefusal::Other("the work item does not exist".into()))?;
    let snapshot = outline.snapshot(&space_id);
    if let Actor::Chat(caller) = actor {
        let held = workspace
            .standing_role_of_chat(caller)
            .filter(|role| matches!(role.role, StandingRoleKind::Manager | StandingRoleKind::Lead));
        if !held.is_some_and(|role| role.scope_item_id != *item_id && snapshot.is_within(&role.scope_item_id, item_id)) {
            return Err(AdoptRefusal::NotAncestor);
        }
    }
    if let Some(role) = workspace.standing_role(kind, item_id).filter(|role| role.current_chat_id.as_deref() == Some(p.chat_id.as_str())) {
        return Ok(AdoptManagerChatReply { role, replayed: true });
    }
    let chat = workspace.chat(&p.chat_id).ok().flatten().ok_or(AdoptRefusal::ChatMissing)?;
    if chat.space_id.as_deref() != Some(space_id.as_str()) {
        return Err(AdoptRefusal::OtherSpace);
    }
    if chat.parent_chat_id.is_some()
        || chat.side_of.is_some()
        || chat.scheduled_task.is_some()
        || workspace.chat_in_standing_role(&p.chat_id)
        || chat.standing_role_provisional().is_some()
    {
        return Err(AdoptRefusal::NotOrdinary);
    }
    let (role, replayed) = launch
        .adopt_item_role(item_id, kind, &p.chat_id, &p.operation_id)
        .await
        .map_err(|error| AdoptRefusal::Other(error.message))?;
    Ok(AdoptManagerChatReply { role, replayed })
}
