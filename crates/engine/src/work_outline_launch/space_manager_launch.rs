//! Starting and handing off a Space Manager. Its chat has no work item: it
//! runs in the Space's folder and holds the Space's `spaceManager:<spaceId>`
//! role, so these steps skip the item launch's assignment, execution binding
//! and instruction revision. Both are idempotent by operation id: the chat id
//! derives from it, and every step checks what is already there.

use super::*;
use mast_proto::{
    StandingRoleKind, StartSpaceManagerParams, StartSpaceManagerReply,
};

/// The first message when the caller gives none.
const DEFAULT_PROMPT: &str = "You are this Space's Space Manager. Read the Space's outline and chats, then report what needs attention.";

impl WorkItemLaunchService {
    /// Start a new chat as the Space's Space Manager (see
    /// [`StartSpaceManagerParams`]). The steps run in a fixed order so a crash
    /// anywhere is finished by a retry with the same operation id: the chat
    /// is created provisional (read-only, hidden), saved, its first turn
    /// queued and saved, and only then does one registry batch make it the
    /// holder. A retry after that finds itself the holder and returns.
    pub async fn start_space_manager(
        &self,
        p: &StartSpaceManagerParams,
    ) -> Result<StartSpaceManagerReply, WorkOutlineError> {
        let _gate = self.gate.lock().await;
        let op = p.operation_id.as_str();
        if op.is_empty() || op.len() > mast_doc::MAX_SPACE_MANAGER_OPERATION_ID_LEN {
            return Err(error(
                WorkOutlineErrorCode::Invalid,
                format!("operationId is 1 to {} characters", mast_doc::MAX_SPACE_MANAGER_OPERATION_ID_LEN),
            ));
        }
        let kind = StandingRoleKind::SpaceManager;
        let chat_id = derive_id(op, roles::CHAT);
        let message_id = derive_id(op, roles::MESSAGE);
        let command_id = derive_id(op, roles::COMMAND);
        let space = self
            .workspace
            .space(&p.space_id)
            .map_err(engine_error)?
            .ok_or_else(|| error(WorkOutlineErrorCode::NotFound, "The Space does not exist"))?;
        if space.device_id != self.workspace.device_id() {
            return Err(error(
                WorkOutlineErrorCode::Invalid,
                "Only the Space's host starts its Space Manager",
            ));
        }
        let role = self.workspace.space_manager(&p.space_id).ok_or_else(|| {
            error(WorkOutlineErrorCode::Invalid, "The Space Manager is off; turn it on first")
        })?;
        let replayed = role.current_chat_id.as_deref() == Some(chat_id.as_str());
        if !replayed {
            if role.disabled_at_ms.is_some() {
                return Err(error(
                    WorkOutlineErrorCode::Invalid,
                    "The Space Manager is off; turn it on first",
                ));
            }
            if let Some(holder) = role.current_chat_id.as_deref() {
                return Err(conflict(format!(
                    "The Space Manager already runs in chat {holder}; hand it off instead"
                )));
            }
            if let Some(pending) = self.workspace.pending_standing_hand_off(kind, &p.space_id) {
                return Err(conflict(format!(
                    "The Space Manager is handing off to chat {}; retry once it finishes",
                    pending.to_chat_id
                )));
            }
        }
        self.check_read_only_harness(&chat_id, p.config.as_ref())?;
        self.ensure_chat(
            &chat_id,
            &p.space_id,
            &space.path,
            p.config.clone(),
            None,
            Some(ProvisionalRole {
                tag: mast_proto::standing_role_provisional_marker(kind, &p.space_id, op),
                keeps_parent: false,
            }),
            None,
        )?;
        self.workspace.persist_registry_now().map_err(engine_error)?;
        let text = p
            .prompt
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or(DEFAULT_PROMPT)
            .to_owned();
        let payload = self.space_manager_turn(&chat_id, &message_id, text, &space.path)?;
        self.doc_host
            .quota_store()
            .bind_quota_operation(&chat_id, &message_id, op)
            .map_err(|error| engine_error(error.into()))?;
        self.ensure_turn_queued(&chat_id, &command_id, &message_id, payload)?;
        if !replayed {
            self.activate_role_chat(kind, &p.space_id, &chat_id)?;
        }
        Ok(StartSpaceManagerReply { chat_id, replayed })
    }

    /// Hand the Space Manager role held by `from` to a new chat in the same
    /// Space, carrying `summary` as its first message. The successor is
    /// reserved first (so it is read-only from its first moment), created,
    /// its turn queued, the workers and wakes moved, and the role rotated,
    /// which archives `from`. A retry with the same operation id resumes.
    pub async fn hand_off_space_manager(
        &self,
        wakes: &crate::orchestrator_wakes::OrchestratorWakes,
        from: &str,
        summary: String,
        config: Option<ChatConfig>,
        operation_id: &str,
    ) -> Result<CreateChatForWorkItemReply, WorkOutlineError> {
        // An agent-tool hand-off held its call open until the launch ends.
        let _release = ReleasePrepared(self, operation_id);
        let _gate = self.gate.lock().await;
        let kind = StandingRoleKind::SpaceManager;
        let to = derive_id(operation_id, roles::CHAT);
        let message_id = derive_id(operation_id, roles::MESSAGE);
        let command_id = derive_id(operation_id, roles::COMMAND);
        let source = self
            .workspace
            .chat(from)
            .map_err(engine_error)?
            .ok_or_else(|| error(WorkOutlineErrorCode::NotFound, "Chat not found"))?;
        let space_id = source
            .space_id
            .clone()
            .ok_or_else(|| error(WorkOutlineErrorCode::Invalid, "The chat has no Space"))?;
        let role = self.workspace.space_manager(&space_id).ok_or_else(|| {
            error(WorkOutlineErrorCode::Invalid, "The chat is not this Space's Space Manager")
        })?;
        if role.current_chat_id.as_deref() == Some(to.as_str()) {
            // A replay after the commit: finish what a crash may have cut off.
            self.doc_host.forward_handed_off_queue_soon(from);
            self.finish_terminal_handoff(wakes, from, &to, &message_id);
            let cwd = self.workspace.chat(&to).map_err(engine_error)?.and_then(|chat| chat.cwd).unwrap_or_default();
            return self.space_manager_hand_off_reply(to, message_id, command_id, cwd);
        }
        if role.disabled_at_ms.is_some() {
            return Err(error(
                WorkOutlineErrorCode::Invalid,
                "The Space Manager is off; turn it on before handing it off",
            ));
        }
        if role.current_chat_id.as_deref() != Some(from) {
            return Err(conflict("The chat no longer holds the Space Manager role"));
        }
        let space = self
            .workspace
            .space(&space_id)
            .map_err(engine_error)?
            .ok_or_else(|| error(WorkOutlineErrorCode::NotFound, "The Space does not exist"))?;
        let config = config.or(source.config);
        self.check_read_only_harness(&to, config.as_ref())?;
        self.workspace
            .reserve_standing_role_hand_off(from, &to, operation_id, Some(&space_id))
            .map_err(conflict)?;
        // The successor's first turn waits until the hand-off commits and the
        // predecessor has stopped (the registry holds it from the commit on).
        let _hold = self.doc_host.hold_first_dispatch(&to);
        self.ensure_chat(&to, &space_id, &space.path, config, None, None, None)?;
        if let Some(title) = source.title.as_deref()
            && self.workspace.chat(&to).map_err(engine_error)?.is_some_and(|chat| chat.title.is_none())
        {
            self.workspace.rename_chat(&to, title).map_err(engine_error)?;
        }
        self.workspace.persist_registry_now().map_err(engine_error)?;
        let payload = self.space_manager_turn(&to, &message_id, summary, &space.path)?;
        self.doc_host
            .quota_store()
            .bind_quota_operation(&to, &message_id, operation_id)
            .map_err(|error| engine_error(error.into()))?;
        self.ensure_turn_queued(&to, &command_id, &message_id, payload)?;
        self.doc_host.persist_chat_now(&to).map_err(engine_error)?;
        wakes
            .hand_off_orchestrator_without_delivery(from, &to, from)
            .await
            .map_err(|detail| error(WorkOutlineErrorCode::Invalid, detail))?;
        self.record_handoff_notice(from, &to, operation_id)?;
        self.workspace
            .rotate_space_manager_for_handoff(from, &to, operation_id, &space_id)
            .map_err(conflict)?
            .filter(|role| role.role == kind)
            .ok_or_else(|| conflict("The Space Manager role moved elsewhere during the hand-off"))?;
        self.workspace.persist_registry_now().map_err(engine_error)?;
        // What reached the predecessor while it was handing off moves on; its
        // turn is ended and confirmed stopped before the successor's starts.
        self.doc_host.forward_handed_off_queue_soon(from);
        self.finish_terminal_handoff(wakes, from, &to, &message_id);
        self.space_manager_hand_off_reply(to, message_id, command_id, space.path)
    }

    /// The hand-off reply in the shape every hand-off returns.
    pub(super) fn space_manager_hand_off_reply(
        &self,
        chat_id: String,
        message_id: String,
        command_id: String,
        execution_root: String,
    ) -> Result<CreateChatForWorkItemReply, WorkOutlineError> {
        let (state, detail) = self.turn_state(&chat_id, &message_id)?;
        Ok(CreateChatForWorkItemReply {
            chat_id,
            message_id,
            command_id,
            revision_id: None,
            application_id: None,
            execution_root,
            state,
            detail,
            failover: None,
        })
    }

    /// A Space Manager does not start work inside a coordinated project: the
    /// project's own Manager or Coordinator does. Read from the live outline
    /// against the nearest project at or above `work_item_id`, so nested
    /// items count and a coordination change made while the launch ran is
    /// seen by the second check, just before the first turn is queued. Its
    /// workers are read-only, on Ask, and never role chats.
    pub(super) fn check_space_manager_worker(
        &self,
        p: &CreateChatForWorkItemParams,
        space_id: &str,
    ) -> Result<(), WorkOutlineError> {
        if !p.parent_chat_id.as_deref().is_some_and(|parent| self.workspace.chat_was_space_manager(parent)) {
            return Ok(());
        }
        let work_item_id = p.work_item_id.as_str();
        // Its workers inherit its read-only rights, whatever the client sent.
        if p.standing_role.is_some() {
            return Err(error(
                WorkOutlineErrorCode::Invalid,
                "A Space Manager does not start Leads, Managers or Coordinators",
            ));
        }
        if !p.config.as_ref().is_some_and(|config| config.sandbox == SandboxLevel::ReadOnly && !config.auto_approve) {
            return Err(error(
                WorkOutlineErrorCode::Invalid,
                "A Space Manager's workers run read-only and on Ask",
            ));
        }
        let (_, project) = self.workspace.item_ancestry(space_id, work_item_id);
        let Some(project) = project else { return Ok(()) };
        let snapshot = mast_doc::materialize_work_outline(space_id, &self.workspace.work_outline_inputs(space_id));
        let Some(view) = snapshot.item(&project) else { return Ok(()) };
        let coordination = view.effective_coordination(&snapshot);
        if coordination == mast_proto::ProjectCoordination::Off {
            return Ok(());
        }
        let kind = match coordination {
            mast_proto::ProjectCoordination::Coordinator => StandingRoleKind::Coordinator,
            _ => StandingRoleKind::Manager,
        };
        let holder = snapshot
            .standing_role(kind, &project)
            .and_then(|role| role.current_chat_id.clone());
        let who = match holder {
            Some(chat) => format!("its {} chat {chat}", kind.as_str()),
            None => format!("its {}", kind.as_str()),
        };
        Err(error(
            WorkOutlineErrorCode::Invalid,
            format!(
                "Project \"{}\" ({project}) is coordinated: ask {who} to start this work, or set the project's coordination to Off first",
                view.title
            ),
        ))
    }

    /// A Space Manager always runs read-only: refuse a harness that cannot
    /// enforce it (Antigravity) before the chat exists.
    fn check_read_only_harness(&self, chat_id: &str, config: Option<&ChatConfig>) -> Result<(), WorkOutlineError> {
        let harness = config.map_or_else(|| self.doc_host.harness_for(chat_id), |config| config.harness);
        if mast_harness::capabilities(harness).read_only {
            return Ok(());
        }
        Err(error(
            WorkOutlineErrorCode::Invalid,
            format!("{harness:?} has no read-only mode, which a Space Manager needs; use Claude Code or Codex"),
        ))
    }

    /// The first turn of a Space Manager chat, from its saved config.
    pub(super) fn space_manager_turn(
        &self,
        chat_id: &str,
        message_id: &str,
        text: String,
        cwd: &str,
    ) -> Result<SessionCommandPayload, WorkOutlineError> {
        let chat = self
            .workspace
            .chat(chat_id)
            .map_err(engine_error)?
            .ok_or_else(|| error(WorkOutlineErrorCode::NotFound, "Space Manager chat not found"))?;
        // Its role text and the Space root's instructions, as the envelope
        // a work item's chat gets, ahead of the first message. A hand-off
        // successor gets it again, so the role never lives only in a summary.
        let space_id = chat.space_id.as_deref().unwrap_or_default();
        let entries = self.workspace.space_manager_instruction_entries(space_id);
        let text = match mast_proto::render_instruction_envelope(1, &entries) {
            Ok(envelope) => format!("{envelope}\n{text}"),
            Err(_) => text,
        };
        Ok(self.first_turn(&chat, message_id, text, cwd))
    }

    /// A handed-off chat's first turn running `text` as it is, with no
    /// role envelope.
    pub(super) fn first_turn(
        &self,
        chat: &mast_proto::Chat,
        message_id: &str,
        text: String,
        cwd: &str,
    ) -> SessionCommandPayload {
        let prompt = WorkItemPrompt { text, attachments: Vec::new() };
        let mut request = prompt_request(&prompt, chat.config.as_ref(), cwd);
        if request.harness.is_none() {
            request.harness = Some(self.doc_host.harness_for(&chat.id));
        }
        if let Some(harness) = request.harness
            && request.model.as_deref().is_none_or(|model| model.trim().is_empty())
        {
            request.model = mast_proto::resolve_model(harness, None);
        }
        SessionCommandPayload::Run { request, message_id: message_id.to_owned() }
    }
}

/// Releases an agent tool call held open for `hand_off_space_manager`, on
/// every exit.
pub(super) struct ReleasePrepared<'a>(pub(super) &'a WorkItemLaunchService, pub(super) &'a str);

impl Drop for ReleasePrepared<'_> {
    fn drop(&mut self) {
        self.0.sessions.agent_tokens().release_prepared(self.1);
    }
}
