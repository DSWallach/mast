//! Keeps the "Needs you" lists honest when a chat's work moves on.
//!
//! A chat that hit a usage limit and was continued by a successor stays in the
//! workspace (it may run again once its limit resets), still `Errored`. Left
//! alone it counts as needing the user for good, in the app-icon pop-up, the
//! tray menu and the lamp. This module is the one place that settles what such
//! a chat left behind. It is event-driven: a successor committing, a chat being
//! archived, and one pass when the host starts. Nothing here polls.
//!
//! - The stalled chat's status goes `Errored` to `Idle` and a "Continued in"
//!   notice is written into it. The error text stays in the transcript.
//! - Open requests the chat raised for the user (ask, approve, choose) move to
//!   the successor, which now owns the work; the original chat id is kept as a
//!   fact so the history stays readable. Answering them reaches the successor.
//! - The system requests credit fallback raised about the chat ("out of
//!   credits and nothing left to switch to", "hand-off keeps failing") resolve
//!   as superseded: they described a state that no longer holds.
//!
//! Every step is idempotent: the mutations carry operation ids derived from the
//! request and the target, so a retry, a restart or a second event writes
//! nothing new.

use mast_proto::work_outline::derive_id;
use mast_proto::work_outline_user_actions::{
    CreateUserActionRequestParams, RequestFact, ResolveUserActionRequestParams, UpdateUserActionRequestParams,
    UserActionKind, UserActionOriginKind, UserActionRequestOrigin, UserActionRequestView,
};
use mast_proto::{WorkOutlineActor, WorkOutlineActorKind, WorkOutlineMutation};

use crate::sessions::SessionsEngine;
use crate::workspace_host::WorkspaceHost;

/// Texts of the system requests credit fallback raises about a stuck chat. The
/// raising code and the resolver share them so the two cannot drift.
pub(crate) const ESCALATION_TEXT: &str = "A Manager is out of credits and has nothing left to switch to";
pub(crate) const STUCK_TEXT: &str = "A Manager is out of credits and its hand-off keeps failing";

/// Label of the fact that keeps the chat a request was first raised in.
const ORIGIN_FACT: &str = "First raised in chat";

fn system_actor(workspace: &WorkspaceHost) -> WorkOutlineActor {
    WorkOutlineActor {
        kind: WorkOutlineActorKind::System,
        device_id: workspace.device_id().to_owned(),
        chat_id: None,
        message_id: None,
    }
}

/// The open, canonical requests of one Space.
fn open_requests(workspace: &WorkspaceHost, space_id: &str) -> Vec<UserActionRequestView> {
    let inputs = workspace.work_outline_inputs(space_id);
    mast_doc::materialize_work_outline(space_id, &inputs)
        .user_action_requests
        .into_iter()
        .filter(UserActionRequestView::is_unresolved)
        .collect()
}

/// A request the user answers and the chat's owner acts on. Reviews, hand-off
/// requests and notices describe the finished work of the chat itself, so they
/// stay where they are.
fn follows_the_work(request: &UserActionRequestView) -> bool {
    request.origin_kind == UserActionOriginKind::Chat
        && !request.chat_id.is_empty()
        && matches!(
            request.effective_kind(),
            UserActionKind::Ask | UserActionKind::Approve | UserActionKind::Choose
        )
}

/// A system request credit fallback raised about `chat`.
fn is_credit_request_about(request: &UserActionRequestView, chat: &str) -> bool {
    request.origin_kind == UserActionOriginKind::System
        && (request.text == ESCALATION_TEXT || request.text == STUCK_TEXT)
        && request.info.as_deref().is_some_and(|info| info.contains(chat))
}

fn resolve(workspace: &WorkspaceHost, request: &UserActionRequestView, note: &str) -> bool {
    let mutation = WorkOutlineMutation::ResolveUserActionRequest(ResolveUserActionRequestParams {
        outcome: Some("superseded".to_owned()),
        values: None,
        via: None,
        user_action_request_id: request.id.clone(),
        note: Some(note.to_owned()),
        answer: None,
        operation_id: derive_id(&request.id, "stale-needs-you-resolve"),
    });
    match workspace.work_outline_mutate(&mutation, &system_actor(workspace), &[]) {
        Ok(_) => true,
        Err(error) => {
            tracing::warn!(request = %request.id, %error, "stale request could not be resolved");
            false
        }
    }
}

/// Resolve the system requests credit fallback raised about `chat`. Returns how
/// many were resolved.
pub(crate) fn resolve_credit_requests(workspace: &WorkspaceHost, chat: &str, note: &str) -> usize {
    let Ok(Some(space_id)) = workspace.chat(chat).map(|chat| chat.and_then(|chat| chat.space_id)) else { return 0 };
    open_requests(workspace, &space_id)
        .iter()
        .filter(|request| is_credit_request_about(request, chat))
        .filter(|request| resolve(workspace, request, note))
        .count()
}

/// Move the open requests `from` raised for the user to `to`, which took the
/// work over. Returns how many moved.
pub(crate) fn repoint_requests(workspace: &WorkspaceHost, from: &str, to: &str) -> usize {
    let Ok(Some(source)) = workspace.chat(from) else { return 0 };
    let Some(space_id) = source.space_id else { return 0 };
    // A successor that is archived or elsewhere cannot receive the answers.
    let can_receive = workspace.chat(to).ok().flatten()
        .is_some_and(|chat| !chat.archived && chat.space_id.as_deref() == Some(&space_id));
    if !can_receive {
        return 0;
    }
    open_requests(workspace, &space_id)
        .iter()
        .filter(|request| request.chat_id == from && follows_the_work(request))
        .filter(|request| repoint(workspace, request, from, to))
        .count()
}

fn repoint(workspace: &WorkspaceHost, request: &UserActionRequestView, from: &str, to: &str) -> bool {
    let mut facts = request.facts.clone();
    // A request that moved before keeps the chat it was first raised in.
    if !facts.iter().any(|fact| fact.label == ORIGIN_FACT) {
        let fact = RequestFact { label: ORIGIN_FACT.to_owned(), value: from.to_owned() };
        if facts.len() >= 8 {
            facts.pop();
        }
        facts.push(fact);
    }
    let mutation = WorkOutlineMutation::UpdateUserActionRequest(UpdateUserActionRequestParams {
        user_action_request_id: request.id.clone(),
        request: CreateUserActionRequestParams {
            options: request.options.clone(),
            links: request.links.clone(),
            facts,
            kind: request.kind,
            priority: request.priority,
            work_item_id: request.work_item_id.clone(),
            // The message and tool call belong to the chat that stalled.
            origin: UserActionRequestOrigin {
                kind: UserActionOriginKind::Chat,
                chat_id: to.to_owned(),
                message_id: None,
                tool_call_id: None,
            },
            text: request.text.clone(),
            info: request.info.clone(),
            dedupe_key: request.dedupe_key.clone(),
            operation_id: derive_id(&format!("{}:{to}", request.id), "stale-needs-you-repoint"),
        },
    });
    match workspace.work_outline_mutate(&mutation, &system_actor(workspace), &[]) {
        Ok(_) => true,
        Err(error) => {
            tracing::warn!(request = %request.id, %error, "request could not follow its chat's successor");
            false
        }
    }
}

/// What "Continued in" says: a link the transcript renders as the successor.
pub(crate) fn continued_line(workspace: &WorkspaceHost, successor: &str) -> String {
    let title = workspace.chat(successor).ok().flatten().and_then(|chat| chat.title)
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| format!("chat {}", successor.chars().take(8).collect::<String>()));
    format!("Continued in [{}](mast://chat/{successor}).", title.replace(['[', ']'], ""))
}

/// The successor `chat` handed its work to, if any: a recorded hand-off, else
/// a credit-fallback successor.
pub(crate) fn successor_of(workspace: &WorkspaceHost, chat: &str) -> Option<String> {
    workspace.handed_off_to(chat).or_else(|| crate::credit_fallback::successor_of(workspace, chat))
}

/// Settle everything `stalled` left behind now that `successor` carries its
/// work: status, requests. The caller writes the transcript notice, once.
/// Returns whether the status changed.
pub(crate) fn settle(workspace: &WorkspaceHost, sessions: &SessionsEngine, stalled: &str, successor: &str) -> bool {
    let changed = sessions.settle_continued(stalled);
    repoint_requests(workspace, stalled, successor);
    resolve_credit_requests(workspace, stalled, &format!("Continued in chat {successor}"));
    changed
}

/// One pass at start: settle the chats whose work already moved on and clear
/// the requests that outlived their chat. Safe to run on every start.
pub(crate) fn reconcile(workspace: &WorkspaceHost, sessions: &SessionsEngine) {
    let Ok(chats) = workspace.read_chats() else { return };
    let device = workspace.device_id().to_owned();
    for chat in &chats {
        let successor = successor_of(workspace, &chat.id).filter(|id| chats.iter().any(|known| known.id == *id));
        match successor {
            Some(successor) => {
                if chat.device_id == device {
                    sessions.settle_continued(&chat.id);
                }
                repoint_requests(workspace, &chat.id, &successor);
                resolve_credit_requests(workspace, &chat.id, &format!("Continued in chat {successor}"));
            }
            None if chat.archived && crate::credit_fallback::has_record(workspace, &chat.id) => {
                resolve_credit_requests(workspace, &chat.id, "The chat was archived");
            }
            None => {}
        }
    }
}
