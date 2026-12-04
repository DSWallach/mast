//! What the Mast Manager may do outside its own Space (C2).
//!
//! Authority comes from the live designation, re-read on every agent call
//! (see `AgentTools::context`): a cleared, turned-off or handed-on Mast
//! Manager loses it at its next call.
//!
//! - **Messages.** In another Space it may message role holders only: a
//!   Coordinator, Manager, Lead or the Space Manager. A plain Worker,
//!   Reviewer or Verifier there is refused with the role holder to go
//!   through. Its own Space, and every other chat's reach, are unchanged.
//! - **Digests.** A Space Manager's reports reach it as bounded digests; in
//!   a Space with no Space Manager, the project roles' digests do. With no
//!   live Mast Manager, nothing changes. Worker reports never reach it.
//! - **Instructions.** It proposes, never applies, changes to another
//!   Space's instructions, directives and templates: each becomes a
//!   Required Action in that Space for the user to decide.

use mast_proto::{
    Chat, CreateUserActionRequestParams, InstructionRevisionEntry, InstructionSourceKind,
    StandingRoleKind, UserActionOriginKind, UserActionRequestOrigin, WorkOutlineActor,
    WorkOutlineActorKind, WorkOutlineMutation,
};

use crate::personal_assistant::PersonalAssistantStore;
use crate::space_manager::digest::{self, DigestRoute};
use crate::workspace_host::WorkspaceHost;

/// Instruction id (and scope id) of the Mast Manager's built-in role entry.
pub const MAST_MANAGER_ROLE_INSTRUCTION_ID: &str = "builtin:mast-manager-role";

/// How far up the chat tree a refusal looks for a role holder to name.
const MAX_PARENT_HOPS: usize = 32;

// ── Messages ───────────────────────────────────────────────────────────

/// The role `chat_id` holds right now that the Mast Manager may message
/// across Spaces, by name; `None` for a plain Worker, Reviewer or Verifier.
pub fn role_holder_label(workspace: &WorkspaceHost, chat_id: &str) -> Option<&'static str> {
    if workspace.space_manager_space_of_chat(chat_id).is_some() {
        return Some("Space Manager");
    }
    match workspace.standing_role_of_chat(chat_id).map(|role| role.role) {
        Some(StandingRoleKind::Manager) => return Some("Manager"),
        Some(StandingRoleKind::Coordinator) => return Some("Coordinator"),
        Some(StandingRoleKind::Lead) => return Some("Lead"),
        // A Reviewer or Verifier is a leaf check role, messaged like a Worker.
        Some(StandingRoleKind::Reviewer | StandingRoleKind::Verifier) => return None,
        // A turned-off Space Manager's row, or the assistant row: no role.
        Some(StandingRoleKind::SpaceManager | StandingRoleKind::Assistant) | None => {}
    }
    // A Lead a paired Manager started here holds no role row.
    workspace.peer_lead_item(chat_id).map(|_| "Lead")
}

/// The Space the Mast Manager counts as its own: the device's Personal
/// Space when its chat is filed there. A spaceless one, or one filed in an
/// ordinary Space, has none, so every Space is another Space to it.
pub fn own_space(mast_manager: &Chat) -> Option<&str> {
    mast_manager
        .space_id
        .as_deref()
        .filter(|space| *space == mast_proto::Space::personal_id(&mast_manager.device_id))
}

/// Whether `source` is the live Mast Manager right now: designated (or a
/// run of its scheduled task), turned on and not archived. Read on every
/// call, so a hand-off predecessor or a cleared or turned-off one sends
/// under ordinary rules at once.
pub fn is_live_mast_manager(workspace: &WorkspaceHost, store: &PersonalAssistantStore, source: &Chat) -> bool {
    !source.archived && store.is_enabled() && store.is_assistant(source, || workspace.read_chats().unwrap_or_default())
}

/// The engine's check on a message from `source_chat_id` to
/// `target_chat_id`, run where the message is queued: a live Mast Manager
/// is held to [`check_message`]; every other sender passes untouched.
#[inline(never)]
pub fn refuse_send(
    workspace: &WorkspaceHost,
    store: &PersonalAssistantStore,
    source_chat_id: &str,
    target_chat_id: &str,
) -> Result<(), String> {
    let Some(source) = workspace.chat(source_chat_id).ok().flatten() else {
        return Ok(());
    };
    if !is_live_mast_manager(workspace, store, &source) {
        return Ok(());
    }
    let Some(target) = workspace.chat(target_chat_id).ok().flatten() else {
        return Ok(());
    };
    check_message(workspace, &source, &target)
}

/// Refuse the live Mast Manager `source_chat_id` starting a chat with a
/// first turn in `space_id`, another Space than its own. Checked before the
/// chat exists, so a refusal leaves nothing behind: a new child there is a
/// plain Worker, which the Mast Manager may not message.
pub fn refuse_new_chat(
    workspace: &WorkspaceHost,
    store: &PersonalAssistantStore,
    source_chat_id: &str,
    space_id: &str,
) -> Result<(), String> {
    let Some(source) = workspace.chat(source_chat_id).ok().flatten() else {
        return Ok(());
    };
    if space_id.is_empty() || own_space(&source) == Some(space_id) || !is_live_mast_manager(workspace, store, &source) {
        return Ok(());
    }
    let space_name = workspace
        .space(space_id)
        .ok()
        .flatten()
        .and_then(|space| space.name.filter(|name| !name.trim().is_empty()))
        .unwrap_or_else(|| space_id.to_owned());
    Err(format!(
        "refused: the Mast Manager messages only role holders (Coordinator, Manager, Lead, Space Manager) in another Space, \
         and a new chat with a prompt in Space \"{space_name}\" would be a plain worker. No chat was created. {}",
        go_through(workspace, None, space_id),
    ))
}

/// Whether the Mast Manager `mast_manager` may message `target`. `Err` is
/// the refusal, naming who to go through.
pub fn check_message(workspace: &WorkspaceHost, mast_manager: &Chat, target: &Chat) -> Result<(), String> {
    let target_space = target.space_id.as_deref().unwrap_or_default();
    if target_space.is_empty() || own_space(mast_manager) == Some(target_space) {
        return Ok(());
    }
    if role_holder_label(workspace, &target.id).is_some() {
        return Ok(());
    }
    let space_name = workspace
        .space(target_space)
        .ok()
        .flatten()
        .and_then(|space| space.name.filter(|name| !name.trim().is_empty()))
        .unwrap_or_else(|| target_space.to_owned());
    Err(format!(
        "refused: the Mast Manager messages only role holders (Coordinator, Manager, Lead, Space Manager) in another Space, \
         and chat {} is a plain worker in Space \"{space_name}\". {}",
        short(&target.id),
        go_through(workspace, target.parent_chat_id.clone(), target_space),
    ))
}

/// Who to message instead of `target`: its nearest role-holding ancestor,
/// else its Space's Space Manager.
fn go_through(workspace: &WorkspaceHost, parent: Option<String>, space_id: &str) -> String {
    let mut next = parent;
    for _ in 0..MAX_PARENT_HOPS {
        let Some(id) = next.take() else { break };
        let Some(chat) = workspace.chat(&id).ok().flatten() else { break };
        if chat.space_id.as_deref() != Some(space_id) {
            break;
        }
        if !chat.archived
            && let Some(label) = role_holder_label(workspace, &chat.id)
        {
            return format!("Go through its {label}: send_message to chat {}{}.", chat.id, titled(&chat));
        }
        next = chat.parent_chat_id.clone().filter(|parent| *parent != chat.id);
    }
    if let Some(holder) = workspace
        .space_manager(space_id)
        .filter(|role| role.is_enabled_space_manager())
        .and_then(|role| role.current_chat_id)
    {
        return format!("Go through the Space's Space Manager: send_message to chat {holder}.");
    }
    "That Space has no role holder above it: ask the user, or message a Coordinator, Manager or Lead there.".to_owned()
}

fn titled(chat: &Chat) -> String {
    chat.title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(|title| format!(" (\"{title}\")"))
        .unwrap_or_default()
}

fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

// ── Digests ────────────────────────────────────────────────────────────

/// The live Mast Manager's chat on `device_id`: designated, turned on, not
/// archived and on this device. `None` leaves every report where it went.
pub fn live_mast_manager(workspace: &WorkspaceHost, store: &PersonalAssistantStore, device_id: &str) -> Option<String> {
    if !store.is_enabled() {
        return None;
    }
    let assistant = store.get()?;
    let chat = if assistant.scheduled_task.is_some() {
        let chats = workspace.read_chats().ok()?;
        assistant.current(&chats).cloned()?
    } else {
        workspace.chat(&assistant.chat_id).ok().flatten()?
    };
    (!chat.archived && chat.device_id == device_id).then_some(chat.id)
}

/// Where `from`'s digest goes when the Mast Manager takes it: `from` is a
/// live Space Manager, or a project role in a Space with no live Space
/// Manager, and the Mast Manager is live here and is not `from`. T10's
/// Space Manager route is read first; this is the fallback.
pub fn digest_route(workspace: &WorkspaceHost, store: &PersonalAssistantStore, from: &str, device_id: &str) -> Option<DigestRoute> {
    let chat = workspace.chat(from).ok().flatten()?;
    let space_id = chat.space_id.filter(|space| !space.is_empty())?;
    // Only role holders: anything else returns before the designation is read.
    let route = if workspace.space_manager_space_of_chat(from).as_deref() == Some(space_id.as_str()) {
        DigestRoute {
            space_manager_chat: String::new(),
            project_item_id: space_id.clone(),
            space_id,
            from_role: StandingRoleKind::SpaceManager,
        }
    } else {
        let role = workspace.standing_role_of_chat(from)?;
        if !digest::is_project_role(workspace, &space_id, &role)
            || digest::live_space_manager(workspace, &space_id, device_id).is_some()
        {
            return None;
        }
        DigestRoute { space_manager_chat: String::new(), space_id, project_item_id: role.scope_item_id, from_role: role.role }
    };
    let holder = live_mast_manager(workspace, store, device_id).filter(|holder| holder != from)?;
    Some(DigestRoute { space_manager_chat: holder, ..route })
}

/// Who holds `from`'s digest for `space_id` right now, re-read under the
/// wake lock: the Mast Manager for a live Space Manager's report, else the
/// live Space Manager, else the live Mast Manager. `mast_manager` is
/// [`live_mast_manager`], read by the caller before it took the lock: a
/// scheduled-task designation reads the whole chat list, which the lock
/// must not wait on.
pub fn digest_holder(
    workspace: &WorkspaceHost,
    mast_manager: Option<String>,
    space_id: &str,
    from: &str,
    device_id: &str,
) -> Option<String> {
    if workspace.space_manager_space_of_chat(from).as_deref() == Some(space_id) {
        return mast_manager;
    }
    digest::live_space_manager(workspace, space_id, device_id).or(mast_manager)
}

// ── Instructions ───────────────────────────────────────────────────────

/// Built-in instructions of the Mast Manager, delivered once as an envelope:
/// on a hand-off successor's first turn, and see [`envelope_first_run`] (it
/// has no work item, so no revision carries it).
pub fn mast_manager_role_instructions() -> String {
    "You are the user's Mast Manager: one chat per device that oversees every Space. You do no project work yourself. Rules marked (*) are enforced by Mast: a call that breaks one is refused.\n\
Reach:\n\
- In the Personal Space you are filed in, if any, you reach every chat. (*) In any other Space you message role holders only (Coordinator, Manager, Lead, Space Manager); a plain Worker, Reviewer or Verifier there is refused, and the refusal names who to go through.\n\
- Reading stays as wide as before: read_chat and get_chat reach every Space.\n\
Reports:\n\
- Space Managers on this device report to you as bounded digests. In a Space with no Space Manager, its project Managers and Coordinators do. Worker reports never reach you. One wake carries a batch; answer the batch, not each digest.\n\
- Put what needs the user at the top of your reply, one line per topic.\n\
Instructions and directives:\n\
- (*) You propose, never apply, changes to another Space's instructions or directives: each becomes a Required Action in that Space and nothing changes until the user decides. Only the user approves directives anywhere.\n\
- Never answer a decision for the user.\n\
Never block on a chat: no `wait: true`, no `wait_for_turn`. Hand off with `hand_off_orchestrator` when your context fills."
        .to_owned()
}

/// The Mast Manager's role entry, the one entry of its envelope.
pub fn mast_manager_instruction_entries() -> Vec<InstructionRevisionEntry> {
    vec![InstructionRevisionEntry {
        instruction_id: MAST_MANAGER_ROLE_INSTRUCTION_ID.to_owned(),
        source_kind: InstructionSourceKind::SpaceRoot,
        scope_id: MAST_MANAGER_ROLE_INSTRUCTION_ID.to_owned(),
        scope_title: "Mast Manager".to_owned(),
        text: mast_manager_role_instructions(),
        order: 0,
        provenance: mast_proto::InstructionProvenance::default(),
    }]
}

/// `text` behind the Mast Manager's role envelope.
pub fn with_role_envelope(text: String) -> String {
    match mast_proto::render_instruction_envelope(1, &mast_manager_instruction_entries()) {
        Ok(envelope) => format!("{envelope}\n{text}"),
        Err(_) => text,
    }
}

/// Put the role envelope in front of `payload` when it is a Run for the live
/// Mast Manager whose chat has never had the role text: its first turn
/// after a Start, or its next turn after the user made an existing chat the
/// Mast Manager. A hand-off successor's first turn already carries it.
/// `history` is the chat's earlier messages and commands, serialized; it is
/// read only for the live Mast Manager and only until the text is seen.
#[inline(never)]
pub fn envelope_first_run(
    workspace: &WorkspaceHost,
    store: &PersonalAssistantStore,
    chat_id: &str,
    payload: &mut mast_doc::SessionCommandPayload,
    history: impl FnOnce() -> Vec<String>,
) {
    use mast_doc::SessionCommandPayload::{Run, RunWithInstructions};
    let (Run { request, .. } | RunWithInstructions { request, .. }) = payload else {
        return;
    };
    // Fast path first: an ordinary chat's Run stops here, before any clone
    // or chat read.
    if !store.may_be_assistant(chat_id) || !store.is_enabled() || store.role_text_seen(chat_id) {
        return;
    }
    let Some(chat) = workspace.chat(chat_id).ok().flatten() else { return };
    if !is_live_mast_manager(workspace, store, &chat) {
        return;
    }
    let role = mast_manager_role_instructions();
    let marker = role.lines().next().unwrap_or_default();
    if !request.prompt.contains(marker) && !history().iter().any(|earlier| earlier.contains(marker)) {
        request.prompt = with_role_envelope(std::mem::take(&mut request.prompt));
    }
    store.mark_role_text_seen(chat_id);
}

/// A change to another Space's instructions or directives, as the Required
/// Action that proposes it there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposedChange {
    pub space_id: String,
    /// The item the request is filed on.
    pub work_item_id: String,
    pub summary: String,
}

/// When the Mast Manager's `mast_manage` call `method`/`params` changes the
/// instructions or directives of a Space other than its [`own_space`]
/// (`None` when it has none), the change it proposes; `None` when it is not
/// such a change and goes ahead as before. `Err` when it is one but no item
/// in that Space can carry the request.
pub fn foreign_instruction_change(
    workspace: &WorkspaceHost,
    own_space: Option<&str>,
    method: &str,
    params: &serde_json::Value,
) -> Option<Result<ProposedChange, String>> {
    if method != mast_rpc::methods::WORK_OUTLINE_MUTATE {
        return None;
    }
    if is_mast_global_write(params) {
        return Some(Err(MAST_GLOBAL_REFUSAL.to_owned()));
    }
    let (space_id, item, summary) = instruction_target(workspace, params)?;
    if own_space == Some(space_id.as_str()) {
        return None;
    }
    let work_item_id = match item.filter(|item| live_item(workspace, &space_id, item)) {
        Some(item) => item,
        None => match filing_item(workspace, &space_id) {
            Some(item) => item,
            None => {
                return Some(Err(format!(
                    "refused: the Mast Manager only proposes changes to another Space's instructions, and Space {space_id} \
                     has no open work item to raise the Required Action on; ask the user directly"
                )));
            }
        },
    };
    Some(Ok(ProposedChange { space_id, work_item_id, summary }))
}

const MAST_GLOBAL_REFUSAL: &str = "refused: Mast-global instructions are the user's own (D-85); only the user writes them. \
     Propose one with `instruction_propose` target `mastGlobal`";

/// Whether `params` is a `work_outline_mutate` instruction write scoped to
/// the Mast-global list, which no Manager makes, whatever its Space.
fn is_mast_global_write(params: &serde_json::Value) -> bool {
    matches!(
        serde_json::from_value::<WorkOutlineMutation>(params.clone()),
        Ok(WorkOutlineMutation::CreateWorkItemInstruction(p)) if p.scope == mast_proto::InstructionScope::MastGlobal
    )
}

/// The Space, item (if the change names one) and summary of an instruction,
/// directive, template or inheritance write; `None` for any other mutation.
fn instruction_target(workspace: &WorkspaceHost, params: &serde_json::Value) -> Option<(String, Option<String>, String)> {
    let op = params.get("op").and_then(serde_json::Value::as_str)?;
    if mast_doc::registry::work_outline::directives::is_directive_op(op) {
        let item = params.get("workItemId").and_then(serde_json::Value::as_str).map(str::to_owned);
        let space = params
            .get("spaceId")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .or_else(|| item.as_deref().and_then(|item| workspace.work_item_space(item)))?;
        let text = params.get("text").and_then(serde_json::Value::as_str).map(|text| format!(": {}", clip(text))).unwrap_or_default();
        return Some((space, item, format!("Directive change ({op}){text}")));
    }
    let mutation = serde_json::from_value::<WorkOutlineMutation>(params.clone()).ok()?;
    let by_instruction = |id: &str, what: &str, text: Option<&str>| {
        let found = find_instruction(workspace, id)?;
        let text = text.map(|text| format!(": {}", clip(text))).unwrap_or_default();
        Some((found.space_id, found.work_item_id, format!("{what} instruction {id}{text}")))
    };
    match mutation {
        WorkOutlineMutation::CreateWorkItemInstruction(p) => {
            let item = match p.scope {
                mast_proto::InstructionScope::WorkItem { work_item_id } => Some(work_item_id),
                mast_proto::InstructionScope::SpaceRoot => None,
                // Refused before this (Mast-global) or by the registry (unknown).
                mast_proto::InstructionScope::MastGlobal | mast_proto::InstructionScope::Unknown => return None,
            };
            let scope = if item.is_some() { "work item" } else { "Space root" };
            Some((p.space_id, item, format!("Add a {scope} instruction: {}", clip(&p.text))))
        }
        WorkOutlineMutation::UpdateWorkItemInstruction(p) => by_instruction(&p.instruction_id, "Edit", Some(&p.text)),
        WorkOutlineMutation::MoveWorkItemInstruction(p) => by_instruction(&p.instruction_id, "Move", None),
        WorkOutlineMutation::ArchiveWorkItemInstruction(p) => by_instruction(&p.instruction_id, "Remove", None),
        WorkOutlineMutation::RestoreWorkItemInstruction(p) => by_instruction(&p.instruction_id, "Restore", None),
        WorkOutlineMutation::ApproveWorkItemInstructionProposal(p) => {
            let proposal = find_proposal(workspace, &p.proposal_id)?;
            Some((proposal.space_id, proposal.target.work_item_id, format!("Approve instruction proposal {}", p.proposal_id)))
        }
        WorkOutlineMutation::RejectWorkItemInstructionProposal(p) => {
            let proposal = find_proposal(workspace, &p.proposal_id)?;
            Some((proposal.space_id, proposal.target.work_item_id, format!("Reject instruction proposal {}", p.proposal_id)))
        }
        // Templates carry instruction text into the items they shape.
        WorkOutlineMutation::ImportWorkItemTemplate(p) => {
            Some((p.space_id, None, format!("Import the project template \"{}\"", clip(&p.name))))
        }
        WorkOutlineMutation::SetContainerTemplate(p) => {
            let what = if p.template.is_some() { "Set" } else { "Clear" };
            Some((p.space_id, Some(p.work_item_id), format!("{what} the container template of an item")))
        }
        WorkOutlineMutation::ApplyContainerTemplate(p) => {
            Some((p.space_id, Some(p.work_item_id), "Apply the container template to an item".to_owned()))
        }
        // Inheriting decides which instructions reach the item's chats.
        WorkOutlineMutation::UpdateWorkItem(p) => {
            let inherit = p.changes.inherit_parent_instructions?;
            let space = workspace.work_item_space(&p.work_item_id)?;
            let what = if inherit { "Inherit" } else { "Stop inheriting" };
            Some((space, Some(p.work_item_id), format!("{what} parent instructions on an item")))
        }
        _ => None,
    }
}

/// An instruction by id, in whichever Space has it.
fn find_instruction(workspace: &WorkspaceHost, id: &str) -> Option<mast_proto::WorkItemInstructionView> {
    find_in_spaces(workspace, |snapshot| snapshot.instructions.into_iter().find(|i| i.id == id))
}

/// An instruction proposal by id, in whichever Space has it.
fn find_proposal(workspace: &WorkspaceHost, id: &str) -> Option<mast_proto::WorkItemInstructionProposalView> {
    find_in_spaces(workspace, |snapshot| snapshot.instruction_proposals.into_iter().find(|p| p.id == id))
}

fn find_in_spaces<T>(workspace: &WorkspaceHost, mut find: impl FnMut(mast_proto::WorkOutlineSnapshot) -> Option<T>) -> Option<T> {
    workspace.read_spaces().ok()?.into_iter().find_map(|space| {
        let inputs = workspace.work_outline_inputs(&space.id);
        find(mast_doc::materialize_work_outline(&space.id, &inputs))
    })
}

fn live_item(workspace: &WorkspaceHost, space_id: &str, item: &str) -> bool {
    let inputs = workspace.work_outline_inputs(space_id);
    mast_doc::materialize_work_outline(space_id, &inputs)
        .items
        .iter()
        .any(|row| row.id == item && row.archived_at.is_none())
}

/// The item a Space-wide proposal is filed on: the Space's first open
/// top-level item.
fn filing_item(workspace: &WorkspaceHost, space_id: &str) -> Option<String> {
    let inputs = workspace.work_outline_inputs(space_id);
    let snapshot = mast_doc::materialize_work_outline(space_id, &inputs);
    snapshot
        .items
        .iter()
        .filter(|item| item.parent_work_item_id.is_none() && item.archived_at.is_none())
        .min_by(|a, b| a.order_key.cmp(&b.order_key))
        .map(|item| item.id.clone())
}

fn clip(text: &str) -> String {
    const MAX: usize = 160;
    let line = text.lines().next().unwrap_or_default().trim();
    if line.chars().count() <= MAX {
        line.to_owned()
    } else {
        format!("{}…", line.chars().take(MAX).collect::<String>())
    }
}

/// Raise `change` as a Required Action in its Space, as the system on the
/// Mast Manager's behalf (its chat is in another Space, or none, so it
/// cannot raise one there itself). Nothing else is written. `operation_id`
/// makes a retry return the same request.
pub fn raise_proposal(
    workspace: &WorkspaceHost,
    mast_manager_chat: &str,
    mast_manager_title: &str,
    change: &ProposedChange,
    params: &serde_json::Value,
    operation_id: &str,
) -> Result<serde_json::Value, String> {
    let who = if mast_manager_title.trim().is_empty() {
        format!("chat {mast_manager_chat}")
    } else {
        format!("\"{}\" (chat {mast_manager_chat})", mast_manager_title.trim())
    };
    let detail = format!(
        "The Mast Manager {who} proposes this change to the Space's instructions or directives. \
         Nothing was changed: make it yourself if you agree, then resolve this request.\n\nRequested change:\n{}",
        serde_json::to_string_pretty(params).unwrap_or_default()
    );
    let dedupe = format!("mast-manager-proposal:{}", &mast_proto::derive_id(operation_id, "mm-proposal")[..16]);
    let op = mast_proto::agent_tools::operation_id(mast_manager_chat, &format!("mm-proposal:{operation_id}"));
    let request = WorkOutlineMutation::CreateUserActionRequest(CreateUserActionRequestParams {
        options: Vec::new(),
        links: Vec::new(),
        facts: Vec::new(),
        kind: Some(mast_proto::work_outline_user_actions::UserActionKind::Approve),
        priority: None,
        work_item_id: change.work_item_id.clone(),
        origin: UserActionRequestOrigin { kind: UserActionOriginKind::System, ..Default::default() },
        text: format!("Mast Manager proposes: {}", change.summary),
        info: Some(detail),
        dedupe_key: Some(dedupe),
        operation_id: op,
    });
    let actor = WorkOutlineActor {
        kind: WorkOutlineActorKind::System,
        device_id: workspace.device_id().to_owned(),
        chat_id: None,
        message_id: None,
    };
    let reply = workspace.work_outline_mutate(&request, &actor, &[]).map_err(|error| error.to_wire_message())?;
    Ok(serde_json::json!({
        "applied": false,
        "proposed": true,
        "spaceId": change.space_id,
        "workItemId": change.work_item_id,
        "requestId": reply.user_action_request_id,
        "note": "Nothing was changed. The Mast Manager only proposes changes to another Space's instructions and \
                 directives: a Required Action now waits on the user in that Space.",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The role text is a snapshot: a change to it is a reviewed change.
    #[test]
    fn mast_manager_role_instructions_snapshot() {
        assert_eq!(mast_manager_role_instructions(), include_str!("snapshots/mast_manager_role_instructions.txt"));
    }

    #[test]
    fn the_envelope_carries_the_role_and_no_space_manager_text() {
        let text = with_role_envelope("Carry on".into());
        assert!(text.contains("You are the user's Mast Manager"), "{text}");
        assert!(text.contains("<mast_work_outline_instructions"), "{text}");
        assert!(text.ends_with("\nCarry on"), "{text}");
        assert!(!text.contains("Space's Space Manager"), "{text}");
    }

    #[test]
    fn a_mast_global_instruction_write_is_refused_and_a_space_one_is_not() {
        let write = |scope: serde_json::Value| {
            serde_json::json!({"op": "createWorkItemInstruction", "operationId": "op-1", "spaceId": "s1", "scope": scope, "text": "x"})
        };
        let mast_global = write(serde_json::json!({"type": "mastGlobal"}));
        assert!(serde_json::from_value::<WorkOutlineMutation>(mast_global.clone()).is_ok(), "the literal must decode");
        assert!(is_mast_global_write(&mast_global));
        assert!(!is_mast_global_write(&write(serde_json::json!({"type": "spaceRoot"}))));
        assert!(!is_mast_global_write(&serde_json::json!({"op": "noSuchOp"})));
        assert!(MAST_GLOBAL_REFUSAL.starts_with("refused:"));
    }

    #[test]
    fn clip_keeps_the_first_line_and_bounds_it() {
        assert_eq!(clip("one\ntwo"), "one");
        assert!(clip(&"x".repeat(500)).chars().count() <= 161);
    }
}
