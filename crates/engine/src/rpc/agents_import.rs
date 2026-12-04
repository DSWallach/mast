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
                        .map_err(blocking)?
                        .map_err(RpcError::Failed)?;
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
            .map_err(|e| RpcError::Failed(e.to_string()))?
            .map_err(RpcError::Failed)?;
        let mut reply = ImportAgentsFilesReply {
            files: prepared.files,
            new_clauses: prepared.fresh.len().min(MAX_PROMPT_CLAUSES) as u32,
            already_proposed: prepared.already_proposed,
            source_changed: prepared.source_changed,
            skipped: prepared.skipped.clone(),
            ..Default::default()
        };
        if prepared.fresh.is_empty() {
            return RpcReply::value(&reply);
        }
        // One run, one item and one chat: a retry of the same click finds the
        // live run (its nonce is the clauses, not the time).
        let (import, service) = (self.agents_import.clone(), self.work_outline.clone());
        let (space_id, fresh, skipped) = (p.space_id.clone(), prepared.fresh.clone(), prepared.skipped.clone());
        let (workspace, sessions) = (self.workspace.clone(), self.sessions.clone());
        let run = tokio::task::spawn_blocking(move || {
            let ended = |chat_id: &str| run_chat_ended(&workspace, &sessions, chat_id);
            import.start_run(&service, &device, &space_id, &fresh, &skipped, now, ended)
        })
        .await
        .map_err(|e| RpcError::Failed(e.to_string()))?
        .map_err(RpcError::Failed)?;
        if run.existing {
            // The live run already has its chat: launching again would reuse its
            // operation id with a different prompt and conflict.
            reply.chat_id = Some(run.chat_id);
            reply.work_item_id = Some(run.work_item_id);
            return RpcReply::value(&reply);
        }
        let launch = mast_proto::CreateChatForWorkItemParams {
            work_item_id: run.work_item_id.clone(),
            initial_prompt: mast_proto::WorkItemPrompt {
                text: agents_files::worker_prompt(&prepared.fresh),
                attachments: Vec::new(),
            },
            config: None,
            execution_override: None,
            worktree_choice: None,
            operation_id: run.chat_operation_id.clone(),
            parent_chat_id: None,
            target_device_id: None,
            account_id: None,
            standing_role: None,
            launch_role: Some(mast_proto::LaunchRole::Worker),
        };
        let launched = match self.create_chat_for_work_item(launch).await {
            Ok(launched) => launched,
            Err(error) => {
                // Close the run so the next click launches afresh rather than
                // returning a run with no chat.
                let (import, service) = (self.agents_import.clone(), self.work_outline.clone());
                let abandoned = tokio::task::spawn_blocking(move || import.abandon_run(&service, &run, now)).await;
                if let Ok(Err(cleanup)) | Err(cleanup) = abandoned.map_err(|e| e.to_string()) {
                    tracing::warn!(%cleanup, "agents import: the failed run was not closed");
                }
                return Err(error);
            }
        };
        reply.chat_id = Some(launched.chat_id);
        reply.work_item_id = Some(run.work_item_id);
        RpcReply::value(&reply)
    }
}

/// Whether a run's chat is no longer running: archived, failed, or finished
/// its turn. A chat not written yet, or idle before its first turn, is a
/// launch in flight and still counts as running.
fn run_chat_ended(workspace: &WorkspaceHost, sessions: &SessionsEngine, chat_id: &str) -> bool {
    let Ok(Some(chat)) = workspace.chat(chat_id) else { return false };
    if chat.archived {
        return true;
    }
    let session = sessions.session_status(chat_id).or_else(|| workspace.session(chat_id));
    let ran = chat.harness_session_id.is_some() || session.as_ref().is_some_and(|s| s.last_completed_turn.is_some());
    match session.map(|s| s.status) {
        Some(mast_proto::SessionStatus::Errored) => true,
        Some(mast_proto::SessionStatus::Idle) | None => ran,
        Some(mast_proto::SessionStatus::Working | mast_proto::SessionStatus::AwaitingInput) => false,
    }
}
