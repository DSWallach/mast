//! Manager controls: "Use Existing Chat" for a project's vacant Manager slot.
//! A plain synchronous function so the `AdoptManagerChat` arm in `rpc.rs` stays
//! thin (see the STACK RULE there). It adds the project, chat-kind and caller
//! checks to [`WorkspaceHost::adopt_standing_role`], which owns the rest
//! (live holder, other role, archived chat, Space, host); it writes no second
//! hand-off or adoption path.

use crate::{WorkspaceHost, work_outline::WorkOutlineService};
use mast_proto::{AdoptManagerChatParams, AdoptManagerChatReply, AdoptRefusal, ReparentChatParams, ReparentChatReply, ReparentRefusal, StandingRoleKind};

/// Who is asking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Actor<'a> {
    /// The user in the app, or an assistant the user designated to act as them.
    User,
    /// A chat's own agent tools.
    Chat(&'a str),
    /// An admin chat whose change the user has already approved (the caller
    /// checked the approval; nothing here substitutes for it).
    ApprovedAdmin,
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
    // The acting Manager's own project, when a chat acts.
    let mut caller_scope = None;
    if let Actor::Chat(caller) = actor {
        // Only the current Manager of a strictly enclosing project: never the
        // project's own Manager, and never a worker or another Manager.
        let held = workspace.standing_role_of_chat(caller).filter(|role| role.role == StandingRoleKind::Manager);
        let ancestor = held.as_ref().is_some_and(|role| role.scope_item_id != p.project_item_id && snapshot.is_within(&role.scope_item_id, &p.project_item_id));
        if !ancestor {
            return Err(AdoptRefusal::NotAncestor);
        }
        caller_scope = held.map(|role| (caller, role.scope_item_id));
    }
    let current = workspace.standing_role(StandingRoleKind::Manager, &p.project_item_id);
    let holds_slot = current.as_ref().is_some_and(|role| role.current_chat_id.as_deref() == Some(p.chat_id.as_str()));
    let chat = match workspace.chat(&p.chat_id).ok().flatten() {
        Some(chat) => chat,
        None if holds_slot => return Ok(AdoptManagerChatReply { role: current.unwrap(), replayed: true }),
        None => return Err(AdoptRefusal::ChatMissing),
    };
    // The tool path cannot forward to the chat's host, so it refuses instead
    // of writing a row that device owns (the UI's RPC forwards there).
    if caller_scope.is_some() && chat.device_id != workspace.device_id() {
        return Err(AdoptRefusal::Other("the chat lives on another device; adopt it from there".into()));
    }
    if let Some(role) = current.filter(|_| holds_slot) {
        // A retry repairs a parent write that failed after the adoption. A
        // chat that already has a parent keeps it.
        if let Some((caller, _)) = caller_scope
            && chat.parent_chat_id.is_none()
        {
            let now = chrono::Utc::now().timestamp_millis();
            workspace.set_chat_parent(&p.chat_id, Some(caller), caller, now).map_err(AdoptRefusal::Other)?;
        }
        assign_to_project(workspace, actor, p, &space_id)?;
        return Ok(AdoptManagerChatReply { role, replayed: true });
    }
    if chat.space_id.as_deref() != Some(space_id.as_str()) {
        return Err(AdoptRefusal::OtherSpace);
    }
    // A Manager may adopt only a chat below it (its child or a descendant), or
    // one assigned inside its own project. The new Manager reports to the caller.
    let mut parented_by_actor = false;
    if let Some((caller, scope)) = &caller_scope {
        parented_by_actor = descends_from(workspace, &chat, caller);
        let assigned_in_scope = snapshot
            .assignments
            .iter()
            .find(|a| a.chat_id == p.chat_id)
            .and_then(|a| a.work_item_id.as_deref())
            .is_some_and(|item| snapshot.is_within(scope, item));
        if !parented_by_actor && !assigned_in_scope {
            return Err(AdoptRefusal::NotInCallerScope);
        }
    }
    if (chat.parent_chat_id.is_some() && !parented_by_actor)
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
    assign_to_project(workspace, actor, p, &space_id)?;
    // The adopting Manager becomes the new Manager's parent, so it reports
    // there (a descendant moves up to a direct child).
    if let Some((caller, _)) = caller_scope
        && chat.parent_chat_id.as_deref() != Some(caller)
    {
        let now = chrono::Utc::now().timestamp_millis();
        workspace.set_chat_parent(&p.chat_id, Some(caller), caller, now).map_err(AdoptRefusal::Other)?;
    }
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
    let Some(kind) = p.role.filter(|kind| crate::coordination_tier::is_item_role(*kind) || kind.is_check_role()) else {
        return Err(AdoptRefusal::Other("only a Lead, Coordinator, Reviewer or Verifier slot is filled here".into()));
    };
    if p.operation_id.trim().is_empty() {
        return Err(AdoptRefusal::Other("operationId is required".into()));
    }
    let item_id = &p.project_item_id;
    let space_id = workspace.work_item_space(item_id).ok_or_else(|| AdoptRefusal::Other("the work item does not exist".into()))?;
    let snapshot = outline.snapshot(&space_id);
    if let Actor::Chat(caller) = actor {
        // A Reviewer or Verifier may also be set by a Coordinator, and by the
        // role on the checked item itself.
        let check = kind.is_check_role();
        let held = workspace.standing_role_of_chat(caller).filter(|role| {
            matches!(role.role, StandingRoleKind::Manager | StandingRoleKind::Lead)
                || (check && role.role == StandingRoleKind::Coordinator)
        });
        if !held.is_some_and(|role| (check || role.scope_item_id != *item_id) && snapshot.is_within(&role.scope_item_id, item_id)) {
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

/// An adopted chat that was assigned to another item (a Worker's task) is
/// moved to the project it now manages, as a started Manager is: it no longer
/// holds the Worker's item. An unassigned chat stays unassigned. A replay
/// finds the chat already on the project and writes nothing; that check, not
/// the derived `operationId` (assignments are not deduplicated by it), is what
/// makes a replay a no-op. A replay after a write that did not happen repairs it.
fn assign_to_project(workspace: &WorkspaceHost, actor: Actor<'_>, p: &AdoptManagerChatParams, space_id: &str) -> Result<(), AdoptRefusal> {
    use mast_proto::work_outline::{derive_id, roles};
    let Some(item) = workspace.chat_assigned_work_item(&p.chat_id, space_id) else { return Ok(()) };
    if item == p.project_item_id {
        return Ok(());
    }
    // The adoption is already authorized, so a Manager's adoption writes the
    // assignment as this device (an agent may only assign its own chat).
    let kind = match actor {
        Actor::Chat(_) => mast_proto::WorkOutlineActorKind::System,
        Actor::User | Actor::ApprovedAdmin => mast_proto::WorkOutlineActorKind::User,
    };
    let actor = mast_proto::WorkOutlineActor { kind, device_id: workspace.device_id().to_owned(), chat_id: None, message_id: None };
    let mutation = mast_proto::WorkOutlineMutation::AssignChatToWorkItem(mast_proto::AssignChatToWorkItemParams {
        chat_id: p.chat_id.clone(),
        work_item_id: p.project_item_id.clone(),
        operation_id: derive_id(&format!("adopt-manager:{}:{}", p.project_item_id, p.chat_id), roles::ASSIGNMENT),
    });
    workspace.work_outline_mutate(&mutation, &actor, &[]).map(|_| ()).map_err(|e| AdoptRefusal::Other(e.message))
}

/// True when `caller` is on `chat`'s parent chain (bounded, so a damaged
/// chain with a loop ends).
fn descends_from(workspace: &WorkspaceHost, chat: &mast_proto::Chat, caller: &str) -> bool {
    let mut parent = chat.parent_chat_id.clone();
    for _ in 0..256 {
        match parent {
            Some(id) if id == caller => return true,
            Some(id) => parent = workspace.chat(&id).ok().flatten().and_then(|c| c.parent_chat_id),
            None => return false,
        }
    }
    false
}

/// Reparent `p.chat_id` under `p.parent_chat_id`. The user and an approved
/// admin may move any chat within a Space; a Manager only chats assigned inside
/// its own project, under itself or another chat assigned there. Cycles,
/// archived chats and cross-Space moves are refused by the registry.
pub fn reparent_chat(
    workspace: &WorkspaceHost,
    outline: &WorkOutlineService,
    actor: Actor<'_>,
    p: &ReparentChatParams,
) -> Result<ReparentChatReply, ReparentRefusal> {
    if p.operation_id.trim().is_empty() {
        return Err(ReparentRefusal::Other("operationId is required".into()));
    }
    let chat = workspace.chat(&p.chat_id).ok().flatten().ok_or(ReparentRefusal::ChatMissing)?;
    // A chat's registry row belongs to its host: the RPC forwards there, and
    // the tool path (which cannot forward) refuses instead of writing a row
    // the host owns.
    if chat.device_id != workspace.device_id() {
        return Err(ReparentRefusal::Other("the chat lives on another device; move it from there".into()));
    }
    let replay = ReparentChatReply { chat_id: p.chat_id.clone(), parent_chat_id: p.parent_chat_id.clone(), replayed: true };
    if let Actor::Chat(caller) = actor {
        let held = workspace.standing_role_of_chat(caller).filter(|role| role.role == StandingRoleKind::Manager);
        let (Some(role), Some(space_id)) = (held, chat.space_id.as_deref()) else { return Err(ReparentRefusal::NotInScope) };
        let snapshot = outline.snapshot(space_id);
        let assigned_in_scope = |id: &str| {
            snapshot.assignments.iter().find(|a| a.chat_id == id).and_then(|a| a.work_item_id.as_deref()).is_some_and(|item| snapshot.is_within(&role.scope_item_id, item))
        };
        let parent_ok = p.parent_chat_id.as_deref().is_some_and(|parent| parent == caller || assigned_in_scope(parent));
        if p.chat_id == caller || !assigned_in_scope(&p.chat_id) || !parent_ok {
            return Err(ReparentRefusal::NotInScope);
        }
    }
    // A Lead or Manager reports to a Manager (or the Manager moving it),
    // never to a plain worker or a Lead.
    if workspace.standing_role_of_chat(&p.chat_id).is_some()
        && let Some(parent) = p.parent_chat_id.as_deref()
        && !matches!(actor, Actor::Chat(caller) if caller == parent)
        && workspace.standing_role_of_chat(parent).is_none_or(|role| role.role != StandingRoleKind::Manager)
    {
        return Err(ReparentRefusal::RoleNeedsManagerParent);
    }
    let now = chrono::Utc::now().timestamp_millis();
    let actor_label = match actor {
        Actor::User => "user".to_owned(),
        Actor::ApprovedAdmin => "admin".to_owned(),
        Actor::Chat(caller) => caller.to_owned(),
    };
    let changed = workspace.set_chat_parent(&p.chat_id, p.parent_chat_id.as_deref(), &actor_label, now).map_err(ReparentRefusal::Other)?;
    if !changed {
        return Ok(replay);
    }
    Ok(ReparentChatReply { replayed: false, ..replay })
}
