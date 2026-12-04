//! Handing off a Mast Manager chat that has no Space. It has no work item, so
//! the item launch cannot carry it. The designation moves first, by a
//! compare-and-set on what was observed; then the successor is made with no
//! Space on this device, its first turn queued, the wakes moved and the
//! source ended. Idempotent by operation id: the successor id derives from
//! it, and a retry after the designation moved redoes the remaining steps.

use super::space_manager_launch::ReleasePrepared;
use super::*;

/// A spaceless chat runs in its projectless folder.
const PROJECTLESS_CWD: &str = "~";

impl WorkItemLaunchService {
    /// Whether `source` hands off down [`Self::hand_off_mast_manager`]: a chat
    /// with no Space on this device that the Mast Manager designation (live
    /// or parked) names, or a retry of such a hand-off whose successor now
    /// holds it.
    pub(crate) fn is_spaceless_mast_manager_hand_off(&self, source: &mast_proto::Chat, operation_id: &str) -> bool {
        let tokens = self.sessions.agent_tokens();
        let store = tokens.personal_assistant();
        source.space_id.as_deref().is_none_or(str::is_empty)
            && source.device_id == self.workspace.device_id()
            && (store.designates(&source.id) || store.designates(&derive_id(operation_id, roles::CHAT)))
    }

    /// Hand the spaceless Mast Manager chat `from` off to a new spaceless
    /// chat on this device, carrying `summary` as its first message.
    /// `archive: Some(false)` keeps `from` unarchived.
    pub async fn hand_off_mast_manager(
        &self,
        wakes: &crate::orchestrator_wakes::OrchestratorWakes,
        from: &str,
        summary: String,
        config: Option<ChatConfig>,
        operation_id: &str,
        archive: Option<bool>,
    ) -> Result<CreateChatForWorkItemReply, WorkOutlineError> {
        // An agent-tool hand-off held its call open until the launch ends.
        let _release = ReleasePrepared(self, operation_id);
        let _gate = self.gate.lock().await;
        let to = derive_id(operation_id, roles::CHAT);
        let message_id = derive_id(operation_id, roles::MESSAGE);
        let command_id = derive_id(operation_id, roles::COMMAND);
        let tokens = self.sessions.agent_tokens();
        let store = tokens.personal_assistant();
        let source = self
            .workspace
            .chat(from)
            .map_err(engine_error)?
            .ok_or_else(|| error(WorkOutlineErrorCode::NotFound, "Chat not found"))?;
        let cwd = source.cwd.clone().filter(|cwd| !cwd.is_empty()).unwrap_or_else(|| PROJECTLESS_CWD.to_owned());
        if store.designates(&to) {
            // A replay after the designation moved: only the hand-off that
            // moved it, from this source, may finish it.
            if !store.designates_hand_off(from, &to) {
                return Err(conflict("This hand-off's successor was handed the Mast Manager from another chat"));
            }
        } else {
            if !self.is_spaceless_mast_manager_hand_off(&source, operation_id) {
                return Err(error(
                    WorkOutlineErrorCode::Invalid,
                    "Only the Mast Manager hands off a chat with no Space",
                ));
            }
            if source.archived {
                return Err(error(WorkOutlineErrorCode::Invalid, "An archived chat cannot hand off orchestration"));
            }
            if let Some(existing) = self.workspace.chat(&to).map_err(engine_error)?
                && (existing.space_id.as_deref().is_some_and(|space| !space.is_empty())
                    || existing.device_id != self.workspace.device_id())
            {
                return Err(conflict("The hand-off's chat belongs to a Space or another device"));
            }
            let observed = store
                .observe_hand_off(&source, &[])
                .ok_or_else(|| conflict("The chat is no longer the Mast Manager"))?;
            // Test seam: a user change landing between the observation and
            // the compare-and-set.
            tokens.manager_status().test_hook("mast_manager_hand_off_observed", operation_id);
            // Move the designation first: a user change that wins leaves no
            // successor, no queued turn and no moved wakes behind.
            let moved = store
                .transfer_mast_manager(&source, &to, &observed)
                .map_err(|err| engine_error(crate::EngineError::Other(format!("Could not save the Mast Manager hand-off: {err}"))))?;
            if !moved {
                self.archive_lost_successor(&to)?;
                return Err(conflict("The Mast Manager changed during the hand-off"));
            }
        }
        // From here every step is idempotent, so a replay redoes what a
        // crash cut off.
        let config = config.or(source.config.clone());
        let _hold = self.doc_host.hold_first_dispatch(&to);
        if self.workspace.chat(&to).map_err(engine_error)?.is_none() {
            self.workspace
                .create_chat(&to, None, Some(self.workspace.device_id()), config, Some(cwd.clone()))
                .map_err(engine_error)?;
        }
        if let Some(title) = source.title.as_deref()
            && self.workspace.chat(&to).map_err(engine_error)?.is_some_and(|chat| chat.title.is_none())
        {
            self.workspace.rename_chat(&to, title).map_err(engine_error)?;
        }
        self.workspace.persist_registry_now().map_err(engine_error)?;
        // The Mast Manager's own first turn: its role envelope, then the
        // hand-off summary, with no Space Manager role text. A successor
        // gets it again, so the role never lives only in a summary.
        let successor = self
            .workspace
            .chat(&to)
            .map_err(engine_error)?
            .ok_or_else(|| error(WorkOutlineErrorCode::NotFound, "Mast Manager chat not found"))?;
        let text = crate::mast_manager_authority::with_role_envelope(summary);
        let payload = self.first_turn(&successor, &message_id, text, &cwd);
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
        self.end_mast_manager_source(from, &to, archive)?;
        self.doc_host.forward_handed_off_queue_soon(from);
        self.finish_terminal_handoff(wakes, from, &to, &message_id);
        self.space_manager_hand_off_reply(to, message_id, command_id, cwd)
    }

    /// A successor a lost hand-off left behind (none, normally: the
    /// designation moves before it is made) is archived.
    fn archive_lost_successor(&self, to: &str) -> Result<(), WorkOutlineError> {
        if self.workspace.chat(to).map_err(engine_error)?.is_some_and(|chat| !chat.archived) {
            self.workspace.set_chat_archived(to, true).map_err(engine_error)?;
            self.workspace.persist_registry_now().map_err(engine_error)?;
        }
        Ok(())
    }

    fn end_mast_manager_source(&self, from: &str, to: &str, archive: Option<bool>) -> Result<(), WorkOutlineError> {
        if archive != Some(false) {
            self.workspace
                .end_chat_by_hand_off(from, to)
                .map_err(|detail| error(WorkOutlineErrorCode::Invalid, detail))?;
        }
        self.workspace.persist_registry_now().map_err(engine_error)
    }
}
