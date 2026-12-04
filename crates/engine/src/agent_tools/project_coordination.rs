use super::*;
use mast_proto::{
    CreateUserActionRequestParams, ProjectCoordination, SetProjectCoordinationParams,
    UserActionKind, UserActionOriginKind, UserActionRequestOrigin, WorkOutlineActorKind,
};

impl AgentToolsService {
    /// Both agent surfaces use one approval path. The request id binds a
    /// positive decision to this chat and the exact mutation, across retries.
    pub(crate) fn change_project_coordination(
        &self,
        chat_id: &str,
        change: SetProjectCoordinationParams,
        user_message_id: Option<&str>,
        admin_space: Option<&str>,
        guard: Option<&crate::work_outline::ManagerGuard>,
    ) -> Result<Value, AgentToolError> {
        mast_doc::registry::work_outline::check_operation_id(&change.operation_id)?;
        let space = self
            .workspace
            .work_item_space(&change.work_item_id)
            .ok_or_else(|| AgentToolError::invalid("Project not found"))?;
        if admin_space.is_some_and(|allowed| allowed != space) {
            return Err(
                WorkOutlineError::unauthorized("Project is outside this chat's scope").into(),
            );
        }
        let snapshot = self.work_outline.snapshot(&space);
        let item = snapshot
            .item(&change.work_item_id)
            .ok_or_else(|| AgentToolError::invalid("Project not found"))?;
        let coordination = change.coordination;
        let mode = match coordination {
            ProjectCoordination::Off => "Off",
            ProjectCoordination::Manager { delegate: false } => "Manager without delegation",
            ProjectCoordination::Manager { delegate: true } => "Manager with delegation",
            ProjectCoordination::Coordinator => "Coordinator",
        };
        let command = format!("Set project coordination for {} to {mode}.", item.id);
        let description = format!("Set project coordination to {mode}");
        let mutation = WorkOutlineMutation::SetProjectCoordination(change);
        let fingerprint = mast_doc::registry::work_outline::inputs_hash(&mutation);
        let approval_op =
            agent_tools::operation_id(chat_id, &format!("project-coordination:{fingerprint}"));
        let approval_id = derive_id(&approval_op, roles::REQUEST);
        let approval = self
            .workspace
            .coordination_approval(&approval_id)
            .filter(|request| {
                request.work_item_id == item.id
                    && request.origin_kind == UserActionOriginKind::System
                    && request
                        .created_by
                        .as_ref()
                        .is_some_and(|actor| actor.kind == WorkOutlineActorKind::System)
                    && request.text == description
                    && request.effective_kind() == UserActionKind::Approve
            });
        // Only the user's latest message can approve, and a message approves
        // one change: the applied operation id is derived from it, so the
        // recorded operation replays instead of applying a second time.
        let in_chat = user_message_id.is_some_and(|id| {
            self.doc_host.as_ref().and_then(|host| host.open(chat_id).ok())
                .and_then(|handle| handle.doc().read_entries().ok())
                .and_then(|entries| {
                    entries.into_iter().rev().find(|entry| entry.role == mast_doc::MessageRole::User)
                })
                .is_some_and(|entry| {
                    entry.id == id
                        && matches!(entry.parts.as_slice(), [mast_doc::MessagePart::Text { text, .. }]
                            if text.trim() == command)
                })
        });
        let approved = approval
            .as_ref()
            .and_then(|request| request.resolution.as_ref())
            .is_some_and(|res| {
                res.by.kind == WorkOutlineActorKind::User
                    && res.outcome.as_deref() == Some("approved")
            });
        if in_chat || approved {
            let mutation = match (mutation, user_message_id.filter(|_| in_chat)) {
                (WorkOutlineMutation::SetProjectCoordination(change), Some(message_id)) => {
                    WorkOutlineMutation::SetProjectCoordination(SetProjectCoordinationParams {
                        operation_id: agent_tools::operation_id(
                            chat_id,
                            &format!("project-coordination-message:{message_id}"),
                        ),
                        ..change
                    })
                }
                (other, _) => other,
            };
            let mut actor = self.work_outline.local_user();
            actor.chat_id = Some(chat_id.to_owned());
            actor.message_id = user_message_id.filter(|_| in_chat).map(str::to_owned);
            return Ok(serde_json::to_value(self.work_outline.mutate_guarded(
                &mutation,
                &actor,
                admin_space,
                guard,
            )?)
            .unwrap_or_default());
        }
        if approval.as_ref().is_some_and(|request| !request.is_open()) {
            return Err(WorkOutlineError::unauthorized(
                "The user did not approve this coordination change",
            )
            .into());
        }
        self.workspace
            .validate_project_coordination(&item.id, coordination)?;
        let actor = mast_proto::WorkOutlineActor {
            kind: WorkOutlineActorKind::System,
            device_id: self.workspace.device_id().to_owned(),
            chat_id: None,
            message_id: None,
        };
        let request = WorkOutlineMutation::CreateUserActionRequest(CreateUserActionRequestParams {
            options: Vec::new(),
            links: Vec::new(),
            facts: Vec::new(),
            kind: Some(UserActionKind::Approve),
            priority: None,
            work_item_id: item.id.clone(),
            origin: UserActionRequestOrigin {
                kind: UserActionOriginKind::System,
                ..Default::default()
            },
            text: description,
            info: Some(format!(
                "Requested by chat {chat_id}. Project ID: {}.",
                item.id
            )),
            dedupe_key: Some(format!("project-coordination:{approval_id}")),
            operation_id: approval_op,
        });
        let reply = self
            .work_outline
            .mutate_guarded(&request, &actor, admin_space, guard)?;
        Ok(json!({
            "needsApproval": true,
            "requestId": reply.user_action_request_id,
            "note": "Retry the same operation after the user approves the Required Action.",
            "userMessage": command,
        }))
    }
}
