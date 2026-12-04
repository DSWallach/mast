//! Import Agents Files (T9; D-90, D-92, D-93, D-104): the setting action and
//! its review RPCs. User only (these methods exist on the control surface; an
//! agent token reaches only the agent-tool path) and device-addressable,
//! because the agents files are this device's.
//!
//! `ImportAgentsFiles` writes no proposal itself: it scans, and when a clause
//! is new it creates an "Import agents files" work item in the chosen Space
//! and starts the worker chat there with the clauses to propose. Boxed so
//! `handle`'s future stays small (the STACK RULE on `EngineRpc::handle`).

use super::*;
use mast_proto::agents_import::{
    ImportAgentsFilesParams, ImportAgentsFilesReply, ListAgentsImportReply, ReviewAgentsImportParams,
};
use mast_proto::directives::text_hash;

use crate::directives::import::agents_files::{self, MAX_PROMPT_CLAUSES};

impl EngineRpc {
    pub(super) fn agents_import_rpc<'a>(
        &'a self,
        method: &'a str,
        params: serde_json::Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<RpcReply, RpcError>> + Send + 'a>> {
        Box::pin(async move {
            let now = chrono::Utc::now().timestamp_millis();
            let import = self.agents_import.clone();
            let service = self.work_outline.clone();
            let workspace = self.workspace.clone();
            let blocking = |e: tokio::task::JoinError| RpcError::Failed(e.to_string());
            match method {
                methods::LIST_AGENTS_IMPORT => {
                    let proposals = tokio::task::spawn_blocking(move || import.list(&service, &workspace, now))
                        .await
                        .map_err(blocking)?;
                    RpcReply::value(&ListAgentsImportReply { proposals })
                }
                methods::REVIEW_AGENTS_IMPORT => {
                    let p: ReviewAgentsImportParams = parse_params(params)?;
                    let view = tokio::task::spawn_blocking(move || {
                        import.review(&service, &workspace, &p.proposal_id, p.approve, now)
                    })
                    .await
                    .map_err(blocking)?
                    .map_err(RpcError::Failed)?;
                    RpcReply::value(&view)
                }
                methods::IMPORT_AGENTS_FILES => {
                    let p: ImportAgentsFilesParams = parse_params(params)?;
                    self.import_agents_files(p, now).await
                }
                other => Err(RpcError::Failed(format!("{other} is not an agents import method"))),
            }
        })
    }

    async fn import_agents_files(&self, p: ImportAgentsFilesParams, now: i64) -> Result<RpcReply, RpcError> {
        let device = self.workspace.device_id().to_owned();
        let space = self
            .workspace
            .space(&p.space_id)
            .map_err(|e| RpcError::Failed(e.to_string()))?
            .ok_or_else(|| RpcError::Failed("work-outline/notFound: Space not found".to_owned()))?;
        if space.device_id != device {
            return Err(RpcError::Failed(
                "The import worker runs where the files are: choose a Space on this device".to_owned(),
            ));
        }
        let (import, service, workspace) = (self.agents_import.clone(), self.work_outline.clone(), self.workspace.clone());
        let prepared = tokio::task::spawn_blocking(move || import.prepare(&service, &workspace, now))
            .await
            .map_err(|e| RpcError::Failed(e.to_string()))?;
        let mut reply = ImportAgentsFilesReply {
            files: prepared.files,
            new_clauses: prepared.fresh.len().min(MAX_PROMPT_CLAUSES) as u32,
            already_proposed: prepared.already_proposed,
            source_changed: prepared.source_changed,
            ..Default::default()
        };
        if prepared.fresh.is_empty() {
            return RpcReply::value(&reply);
        }
        // One run, one item and one chat: the nonce is this run's clauses and
        // time, so a retry of the same click lands on the same rows.
        let nonce = &text_hash(&format!(
            "{device}\n{}\n{now}",
            prepared.fresh.iter().map(|c| c.content_hash.as_str()).collect::<Vec<_>>().join(",")
        ))[..32];
        let item = mast_proto::WorkOutlineMutation::CreateWorkItem(mast_proto::CreateWorkItemParams {
            space_id: p.space_id.clone(),
            parent_work_item_id: None,
            placement: Default::default(),
            title: agents_files::WORK_ITEM_TITLE.to_owned(),
            description: Some(format!(
                "Propose this device's agents files as instructions, directives, skills and hooks ({} clauses). \
                 Nothing is applied until you approve it.",
                prepared.fresh.len()
            )),
            status: None,
            operation_id: format!("agents-import-item:{nonce}"),
        });
        let service = self.work_outline.clone();
        let work_item_id = tokio::task::spawn_blocking(move || service.mutate(&item))
            .await
            .map_err(|e| RpcError::Failed(e.to_string()))?
            .map_err(|e| RpcError::Failed(e.to_wire_message()))?
            .work_item_id
            .ok_or_else(|| RpcError::Failed("The import work item was not created".to_owned()))?;
        let operation_id = format!("agents-import-chat:{nonce}");
        // Registered before the launch, so the worker's first tool list is
        // already its one-tool catalog.
        let chat_id = mast_proto::derive_id(&operation_id, mast_proto::roles::CHAT);
        self.agents_import.register_worker(&chat_id, &p.space_id, now).map_err(RpcError::Failed)?;
        let launch = mast_proto::CreateChatForWorkItemParams {
            work_item_id: work_item_id.clone(),
            initial_prompt: mast_proto::WorkItemPrompt {
                text: agents_files::worker_prompt(&prepared.fresh),
                attachments: Vec::new(),
            },
            config: None,
            execution_override: None,
            worktree_choice: None,
            operation_id,
            parent_chat_id: None,
            target_device_id: None,
            account_id: None,
            standing_role: None,
            launch_role: Some(mast_proto::LaunchRole::Worker),
        };
        let launched = self.create_chat_for_work_item(launch).await?;
        reply.chat_id = Some(launched.chat_id);
        reply.work_item_id = Some(work_item_id);
        RpcReply::value(&reply)
    }
}
