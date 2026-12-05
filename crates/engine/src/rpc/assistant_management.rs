//! The personal assistant's desktop management bridge. Never accepts arbitrary
//! RPC names: the shared, discoverable catalog is the authority for dispatch.
use super::*;
use mast_proto::{agent_tools::AgentToolCallParams, mast_management};

mod management_view;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManagementCall {
    method: Option<String>,
    #[serde(default = "empty_params")]
    params: serde_json::Value,
    /// The exact user instruction in this chat, for project coordination.
    #[serde(default, rename = "userMessageId")]
    user_message_id: Option<String>,
    /// Opt-in projection of the reply; see [`management_view`].
    #[serde(default)]
    view: Option<management_view::ManagementView>,
}

fn empty_params() -> serde_json::Value {
    serde_json::json!({})
}

impl EngineRpc {
    pub(super) async fn assistant_manage(
        &self,
        call: &AgentToolCallParams,
    ) -> Result<serde_json::Value, RpcError> {
        // This re-reads the designation on EVERY call, including catalog reads.
        // A removed assistant, an old run token, or an ordinary chat cannot use
        // the desktop's management authority.
        let origin = self
            .agent_tools
            .authenticate_tool(call)
            .map_err(|e| RpcError::Failed(e.to_wire_message()))?;
        if !origin.personal_assistant {
            return Err(RpcError::Failed(
                "unauthorized: mast_manage requires the user-designated personal assistant. \
                 Other chats read quota with quota_status, artifacts of their Space with \
                 artifact_read, and effective instructions and model defaults with \
                 work_outline_read_subtree (includeEffectiveInstructions) or \
                 work_outline_read_current"
                    .into(),
            ));
        }
        let args: ManagementCall = parse_params(call.arguments.clone()).map_err(|error| match error {
            RpcError::BadParams(message) => {
                RpcError::BadParams(format!("mast_manage: {message}. {}", mast_management::REQUEST_SHAPE))
            }
            other => other,
        })?;
        let catalog = mast_management::operations();
        let Some(method) = args.method else {
            return Ok(catalog);
        };
        if catalog.get(&method).is_none() {
            let methods = catalog
                .as_object()
                .ok_or_else(|| RpcError::Failed("Management catalog is unavailable".into()))?
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            return Err(RpcError::Failed(format!(
                "Unsupported management method {method}. Valid methods: {methods}. Call mast_manage with {{}} for examples."
            )));
        }
        if !args.params.is_object() {
            return Err(RpcError::Failed("params must be an object".into()));
        }
        refuse_assistant_task_spec_write(&method, &args.params)?;
        // Coordination stays the user's in every Space: refused before a
        // change to another Space could be proposed instead.
        self.refuse_assistant_coordination_write(&method, &args.params)?;
        // Another Space's instructions and directives: proposed there as a
        // Required Action, never applied.
        if let Some(reply) = self.mast_manager_propose_only(&origin, &method, &args.params).await? {
            return Ok(reply);
        }
        refuse_assistant_directive_write(&method, &args.params)?;
        self.refuse_manager_loosening_itself(&origin.chat_id, &method, &args.params)?;
        if method == methods::WORK_OUTLINE_MUTATE
            && let Ok(mast_proto::WorkOutlineMutation::SetProjectCoordination(mut change)) =
                serde_json::from_value::<mast_proto::WorkOutlineMutation>(args.params.clone())
        {
            mast_doc::registry::work_outline::check_operation_id(&change.operation_id)
                .map_err(|error| RpcError::Failed(error.to_wire_message()))?;
            change.operation_id = mast_proto::agent_tools::operation_id(&origin.chat_id, &change.operation_id);
            let tools = self.agent_tools.clone();
            let reply = tokio::task::spawn_blocking(move || {
                tools.change_project_coordination(
                    &origin.chat_id, change, args.user_message_id.as_deref(), None, None,
                )
            }).await.map_err(|error| RpcError::Failed(error.to_string()))?
                .map_err(|error| RpcError::Failed(error.to_wire_message()))?;
            return Ok(args.view.unwrap_or_default().apply(reply));
        }
        // Reuse the desktop handlers: revision checks, validation, persistence,
        // watch publication and device routing stay in one place. The catalog
        // never includes AgentToolCall, authentication or privilege grants.
        let hint = guide_hint(&catalog, &method, &args.params);
        let reply = Box::pin(self.handle(&method, args.params))
            .await
            .map_err(|error| match error {
                RpcError::BadParams(message) => {
                    // Serde supplies the wire names for the enum that failed to parse.
                    let detail = match message.split_once(", expected ") {
                        Some((received, valid)) if message.starts_with("unknown variant ") => {
                            format!("{received}. Valid variants: {valid}")
                        }
                        _ => message,
                    };
                    RpcError::BadParams(format!("mast_manage {method}: {detail}. {hint}"))
                }
                other => other,
            })?;
        let view = args.view.unwrap_or_default();
        let value = match reply {
            RpcReply::Value(value) => value,
            // Desktop watches become one-shot snapshots; dropping the stream
            // immediately releases its subscription.
            RpcReply::Stream(mut stream) => {
                tokio::time::timeout(std::time::Duration::from_secs(15), stream.next())
                    .await
                    .map_err(|_| RpcError::Failed("Management snapshot timed out".into()))?
                    .ok_or_else(|| RpcError::Failed("Management snapshot ended".into()))?
            }
        };
        Ok(view.apply(value))
    }
}

impl EngineRpc {
    /// The Mast Manager's user RPCs and their `*PersonalAssistant` aliases.
    pub(super) async fn mast_manager_rpc(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<RpcReply, RpcError> {
        let store = self.agent_tools.tokens().personal_assistant();
        let failed = |error: std::io::Error| RpcError::Failed(format!("could not save the Mast Manager: {error}"));
        match method {
            methods::SET_MAST_MANAGER | methods::SET_PERSONAL_ASSISTANT => {
                let p: ChatParams = parse_params(params)?;
                let chat = self
                    .workspace
                    .chat(&p.chat_id)
                    .ok()
                    .flatten()
                    .ok_or_else(|| RpcError::Failed("chat not found".into()))?;
                // A chat in a Space, or a chat with no Space on this device:
                // the designation is device-local, so a spaceless chat on
                // another device could never run as this device's Manager.
                if chat.space_id.as_deref().is_none_or(str::is_empty)
                    && chat.device_id != self.workspace.device_id()
                {
                    return Err(RpcError::Failed(
                        "only chats in a Space, or chats on this device, can be the Mast Manager".into(),
                    ));
                }
                if chat.is_background_task_run() {
                    return Err(RpcError::Failed(
                        "background task runs cannot be the Mast Manager".into(),
                    ));
                }
                store.set(&chat).map_err(failed)?;
            }
            methods::CLEAR_MAST_MANAGER | methods::CLEAR_PERSONAL_ASSISTANT => {
                store.clear().map_err(failed)?;
            }
            methods::SET_MAST_MANAGER_ENABLED => {
                let p: mast_proto::SetMastManagerEnabledParams = parse_params(params)?;
                store.set_enabled(p.enabled).map_err(failed)?;
            }
            methods::START_MAST_MANAGER => {
                let p: mast_proto::StartMastManagerParams = parse_params(params)?;
                let key = p.idempotency_key.trim();
                if key.is_empty() {
                    return Err(RpcError::BadParams("idempotencyKey is required".into()));
                }
                let chats = self.workspace.read_chats().map_err(|e| RpcError::Failed(e.to_string()))?;
                let refused = |refusal: crate::personal_assistant::StartRefusal| RpcError::Failed(refusal.to_string());
                let plan = store.begin_start(key, self.workspace.device_id(), &chats);
                // Archive the chat of any start this one found superseded,
                // whether or not this one goes ahead.
                store.archive_superseded_starts(&self.workspace);
                if let crate::personal_assistant::StartPlan::Create(chat_id) = plan.map_err(refused)? {
                    store.complete_start(&self.workspace, key, &chat_id).map_err(refused)?;
                }
            }
            _ => return RpcReply::value(&self.mast_manager_reply()),
        }
        // A user change or a Start may have overtaken a start whose chat
        // exists: archive it. Reads (Get) never archive.
        store.archive_superseded_starts(&self.workspace);
        RpcReply::value(&self.mast_manager_reply())
    }

    /// The coordination changes only the user makes, refused for the
    /// assistant wherever they are aimed.
    fn refuse_assistant_coordination_write(&self, method: &str, params: &serde_json::Value) -> Result<(), RpcError> {
        if method != methods::WORK_OUTLINE_MUTATE {
            return Ok(());
        }
        match serde_json::from_value::<mast_proto::WorkOutlineMutation>(params.clone()) {
            Ok(mast_proto::WorkOutlineMutation::UpdateWorkItem(change))
                if change.changes.coordination.is_some() =>
            {
                return Err(RpcError::Failed("Use setProjectCoordination to request this change".into()));
            }
            Ok(mast_proto::WorkOutlineMutation::ResolveUserActionRequest(change))
                if self.workspace.coordination_approval(&change.user_action_request_id)
                    .and_then(|request| request.dedupe_key)
                    .is_some_and(|key| key.starts_with("project-coordination:")) =>
            {
                return Err(RpcError::Failed("Only the user can approve project coordination".into()));
            }
            Ok(mast_proto::WorkOutlineMutation::UpdateWorkItem(change))
                if change.changes.is_project == Some(false)
                    && self.workspace.work_item_has_explicit_coordination(&change.work_item_id) =>
            {
                return Err(RpcError::Failed("The user must demote a project with explicit coordination".into()));
            }
            Ok(mast_proto::WorkOutlineMutation::SetContainerTemplate(change))
                if change.template.as_ref().is_some_and(|template| {
                    template.root.preorder().iter().any(|(_, node)| node.coordination.is_some())
                }) =>
            {
                return Err(RpcError::Failed("The user sets coordination in container templates".into()));
            }
            Ok(mast_proto::WorkOutlineMutation::ImportWorkItemTemplate(change))
                if template_node_sets_coordination(&change.body) =>
            {
                return Err(RpcError::Failed("The user sets coordination in project templates".into()));
            }
            _ => {}
        }
        Ok(())
    }

    /// The Mast Manager's change to another Space's instructions or
    /// directives, raised there as a Required Action; `None` for any other
    /// call, which goes ahead as before.
    async fn mast_manager_propose_only(
        &self,
        origin: &mast_proto::agent_tools::AgentOrigin,
        method: &str,
        params: &serde_json::Value,
    ) -> Result<Option<serde_json::Value>, RpcError> {
        let (workspace, origin, method, params) = (self.workspace.clone(), origin.clone(), method.to_owned(), params.clone());
        tokio::task::spawn_blocking(move || {
            use crate::mast_manager_authority as authority;
            let chat = workspace.chat(&origin.chat_id).ok().flatten();
            let own_space = chat.as_ref().and_then(authority::own_space);
            let Some(change) = authority::foreign_instruction_change(&workspace, own_space, &method, &params) else {
                return Ok(None);
            };
            let change = change.map_err(RpcError::Failed)?;
            let operation_id = params
                .get("operationId")
                .and_then(serde_json::Value::as_str)
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| RpcError::BadParams("operationId is required".into()))?;
            let title = chat.and_then(|chat| chat.title).unwrap_or_default();
            authority::raise_proposal(&workspace, &origin.chat_id, &title, &change, &params, operation_id)
                .map(Some)
                .map_err(RpcError::Failed)
        })
        .await
        .map_err(|error| RpcError::Failed(error.to_string()))?
    }

    /// The designation as the sidebar shows it: absent when it resolves to
    /// no unarchived chat, so the UI offers Start.
    fn mast_manager_reply(&self) -> mast_proto::PersonalAssistantReply {
        let store = self.agent_tools.tokens().personal_assistant();
        let assistant = store.get().filter(|assistant| {
            let chats = self.workspace.read_chats().unwrap_or_default();
            assistant.current(&chats).is_some_and(|chat| !chat.archived)
        });
        mast_proto::PersonalAssistantReply {
            assistant,
            enabled: Some(store.is_enabled()),
        }
    }

    /// `mast_manage` acts as the user, so it is the one way an agent's call
    /// reaches `setManagerReadOnly`. A chat that is also a project's Manager
    /// (the personal assistant given a Manager role) must not use it to lift
    /// its own read-only runs: only the user, in the app, does that. Turning
    /// the setting on, and changing another project's, stay allowed.
    fn refuse_manager_loosening_itself(
        &self,
        chat_id: &str,
        method: &str,
        params: &serde_json::Value,
    ) -> Result<(), RpcError> {
        if method != "WorkOutlineMutate" {
            return Ok(());
        }
        // The typed mutation, as the handler will parse it, so no other shape
        // of the same call slips past a check on raw keys.
        let Ok(mast_proto::WorkOutlineMutation::SetManagerReadOnly(change)) =
            serde_json::from_value::<mast_proto::WorkOutlineMutation>(params.clone())
        else {
            return Ok(());
        };
        if change.read_only {
            return Ok(());
        }
        if self
            .workspace
            .manager_scope_item_of_chat(chat_id)
            .as_deref()
            == Some(change.work_item_id.as_str())
        {
            return Err(RpcError::Failed(
                "unauthorized: a Manager cannot turn off its own read-only runs; ask the user to change it in the project's settings"
                    .into(),
            ));
        }
        Ok(())
    }
}

/// The assistant delegates ordinary Work Outline updates to desktop handlers,
/// but structured task specifications require a direct user-side call.
fn refuse_assistant_task_spec_write(method: &str, params: &serde_json::Value) -> Result<(), RpcError> {
    if method == methods::WORK_OUTLINE_MUTATE
        && matches!(
            serde_json::from_value::<mast_proto::WorkOutlineMutation>(params.clone()),
            Ok(mast_proto::WorkOutlineMutation::UpdateWorkItem(change))
                if !change.changes.task_spec.is_unchanged()
        )
    {
        return Err(RpcError::Failed(
            "unauthorized: task specifications require a direct desktop update".into(),
        ));
    }
    Ok(())
}

/// The assistant's calls run as the local user, and only the user may
/// approve or record directives as their own: the assistant proposes with
/// `directive_propose` like any agent.
fn refuse_assistant_directive_write(method: &str, params: &serde_json::Value) -> Result<(), RpcError> {
    // The tag alone decides; no need to deserialize the whole mutation.
    if method == methods::WORK_OUTLINE_MUTATE
        && params
            .get("op")
            .and_then(serde_json::Value::as_str)
            .is_some_and(mast_doc::registry::work_outline::directives::is_directive_op)
    {
        return Err(RpcError::Failed(
            "unauthorized: directives are reviewed by the user directly; propose with directive_propose".into(),
        ));
    }
    Ok(())
}

/// What a `bad params` refusal points at: the call shape and the guide entry
/// for `method`, narrowed to the example for the `op` or `action` the caller
/// sent when the guide has one.
fn guide_hint(catalog: &serde_json::Value, method: &str, params: &serde_json::Value) -> String {
    let entry = &catalog[method];
    let tag = ["op", "action", "query"]
        .into_iter()
        .find_map(|key| params.get(key).and_then(serde_json::Value::as_str).map(|value| (key, value)));
    let example = entry["examples"].as_array().and_then(|examples| {
        let (key, value) = tag?;
        examples.iter().find(|example| example[key] == value)
    });
    let shown = match example {
        Some(example) => format!("example: {example}"),
        None => match (entry.get("params"), entry.get("examples")) {
            (Some(params), _) => format!("params: {params}"),
            (None, Some(examples)) => format!("examples: {examples}"),
            (None, None) => "call mast_manage with {} for the guide".to_owned(),
        },
    };
    let notes = entry["notes"].as_str().map(|notes| format!(" Notes: {notes}")).unwrap_or_default();
    format!(
        "{} Guide entry {method} ({}): {shown}.{notes}",
        mast_management::REQUEST_SHAPE,
        entry["section"].as_str().unwrap_or("mast_manage"),
    )
}

fn template_node_sets_coordination(node: &mast_proto::TemplateNode) -> bool {
    node.coordination.is_some() || node.children.iter().any(template_node_sets_coordination)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directive_writes_cannot_go_through_assistant_management() {
        let review = serde_json::json!({
            "op": "reviewDirectives", "spaceId": "space", "operationId": "op",
            "decisions": [{"directiveId": "d", "action": "approve"}],
        });
        let propose = serde_json::json!({
            "op": "proposeDirective", "spaceId": "space", "text": "t", "operationId": "op",
        });
        for params in [review, propose] {
            assert!(refuse_assistant_directive_write(methods::WORK_OUTLINE_MUTATE, &params).is_err(), "{params}");
        }
        let rename = serde_json::json!({
            "op": "updateWorkItem", "workItemId": "item", "operationId": "op",
            "changes": {"title": "Renamed"},
        });
        assert!(refuse_assistant_directive_write(methods::WORK_OUTLINE_MUTATE, &rename).is_ok());
    }

    #[test]
    fn assistant_cannot_set_the_directive_review_rule() {
        let params = serde_json::json!({
            "op": "setDirectiveAutoAccept", "workItemId": "project", "enabled": true, "operationId": "op",
        });
        assert!(refuse_assistant_directive_write(methods::WORK_OUTLINE_MUTATE, &params).is_err(), "{params}");
    }

    #[test]
    fn catalog_task_spec_cannot_be_set_or_cleared_through_assistant_management() {
        for spec in [serde_json::json!({"requiredReport": true}), serde_json::Value::Null] {
            let params = serde_json::json!({
                "op": "updateWorkItem", "workItemId": "item", "operationId": "op",
                "changes": {"taskSpec": spec},
            });
            assert!(refuse_assistant_task_spec_write(methods::WORK_OUTLINE_MUTATE, &params).is_err());
        }
        let params = serde_json::json!({
            "op": "updateWorkItem", "workItemId": "item", "operationId": "op",
            "changes": {"title": "Renamed"},
        });
        assert!(refuse_assistant_task_spec_write(methods::WORK_OUTLINE_MUTATE, &params).is_ok());
    }

    #[test]
    fn a_bad_params_hint_names_the_shape_and_the_matching_example() {
        let catalog = mast_management::operations();
        let params = serde_json::json!({"op": "approveWorkItemInstructionProposal", "proposalId": "p"});
        let hint = guide_hint(&catalog, methods::WORK_OUTLINE_MUTATE, &params);
        assert!(hint.contains(mast_management::REQUEST_SHAPE), "{hint}");
        assert!(hint.contains("Guide entry WorkOutlineMutate (work outline): example: "), "{hint}");
        assert!(hint.contains("\"approvedText\""), "{hint}");
        // No matching example: the entry's params.
        let hint = guide_hint(&catalog, "WatchWorkOutline", &serde_json::json!({}));
        assert!(hint.contains("params: {\"spaceId\":\"SPACE\"}"), "{hint}");
    }

    #[test]
    fn sidebar_and_session_guide_examples_are_valid_mutations() {
        let catalog = mast_management::operations();
        for example in catalog["Mutate"]["examples"].as_array().unwrap() {
            serde_json::from_value::<MutateParams>(example.clone()).unwrap();
        }
    }
}
