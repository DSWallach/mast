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
            queued_clauses: prepared.fresh.len().saturating_sub(MAX_PROMPT_CLAUSES) as u32,
            already_proposed: prepared.already_proposed,
            source_changed: prepared.source_changed,
            skipped: prepared.skipped.clone(),
            ..Default::default()
        };
        if prepared.fresh.is_empty() {
            return RpcReply::value(&reply);
        }
        // The worker runs read-only (see `DocHost::restrict_manager_request`),
        // which an ACP or Cursor harness cannot enforce, so its run would be
        // refused. Pick a harness that can, or refuse here, before any run,
        // item or chat exists: never a launch that fails at every click.
        // The snapshot materializes the Space's outline: off the async path.
        let (service, space_id) = (self.work_outline.clone(), p.space_id.clone());
        let snapshot = tokio::task::spawn_blocking(move || service.snapshot(&space_id))
            .await
            .map_err(|e| RpcError::Failed(e.to_string()))?;
        let role_default = crate::model_defaults::role_default_harness(
            &snapshot,
            "",
            mast_proto::LaunchRole::Worker,
            false,
            &|harness| self.sessions.reasoning_levels_of(harness),
        );
        let source = if role_default.is_some() { DefaultSource::Space } else { DefaultSource::Host };
        let space_default = role_default.unwrap_or_else(|| self.doc_host.default_harness());
        let registered = |harness| self.sessions.reasoning_levels_of(harness).is_some();
        let Some(harness) = import_worker_harness(space_default, registered) else {
            return Err(RpcError::Failed(no_read_only_harness_message(space_default, source)));
        };
        if harness != space_default {
            tracing::info!(from = ?space_default, to = ?harness, "agents import: the default harness cannot run read-only; the worker runs on another");
        }
        // One run, one item and one chat: a retry of the same click finds the
        // live run (its nonce is the clauses, not the time).
        let (import, service) = (self.agents_import.clone(), self.work_outline.clone());
        let (space_id, fresh, skipped) = (p.space_id.clone(), prepared.fresh.clone(), prepared.skipped.clone());
        let (workspace, sessions) = (self.workspace.clone(), self.sessions.clone());
        let run = tokio::task::spawn_blocking(move || {
            let ended = |chat_id: &str, started_at_ms: i64| {
                run_chat_ended(&workspace, &sessions, chat_id, started_at_ms, now)
            };
            import.start_run(&service, &device, &space_id, &fresh, &skipped, now, ended)
        })
        .await
        .map_err(|e| RpcError::Failed(e.to_string()))?
        .map_err(RpcError::Failed)?;
        reply.new_clauses = run.clauses;
        reply.queued_clauses = run.queued;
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
            // The Space's default when it can run read-only, as before; else
            // the picked harness, on its own default model.
            config: (harness != space_default).then(|| mast_proto::ChatConfig {
                harness,
                model: None,
                reasoning: None,
                model_options: Default::default(),
                sandbox: mast_proto::SandboxLevel::ReadOnly,
                auto_approve: false,
                approval_rules: false,
            }),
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

/// The harnesses that can run the import worker read-only, in the order one
/// is picked when the Space's default cannot.
const READ_ONLY_HARNESSES: [mast_proto::HarnessId; 2] = [mast_proto::HarnessId::ClaudeCode, mast_proto::HarnessId::Codex];

/// The harness the import worker runs on: `space_default` when this host
/// offers it (`registered`) and it can run read-only, else the first harness
/// this host offers that can. `None` when none can: the import is refused up
/// front. The default may be the host's fallback, which is not checked
/// against the registry before here.
fn import_worker_harness(
    space_default: mast_proto::HarnessId,
    registered: impl Fn(mast_proto::HarnessId) -> bool,
) -> Option<mast_proto::HarnessId> {
    let usable = |harness| mast_harness::capabilities(harness).read_only && registered(harness);
    if usable(space_default) {
        return Some(space_default);
    }
    READ_ONLY_HARNESSES.into_iter().find(|harness| usable(*harness))
}

/// Where the default harness of an import came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DefaultSource {
    /// The Space's worker role default.
    Space,
    /// The host's default harness: the Space sets none this host offers.
    Host,
}

/// The refusal when no harness here can run the import worker read-only.
fn no_read_only_harness_message(default: mast_proto::HarnessId, source: DefaultSource) -> String {
    let whose = match source {
        DefaultSource::Space => "this Space's default",
        DefaultSource::Host => "this device's default",
    };
    let why = if mast_harness::capabilities(default).read_only { "is not available here" } else { "has no read-only mode" };
    format!(
        "Import Agents Files needs Claude Code or Codex on this device, and neither is available. \
         Its worker runs read-only, and {} ({whose}) {why}. \
         Set up Claude Code or Codex here, then import again.",
        crate::instruction_delivery::harness_label(default)
    )
}

/// How long a run's chat may stay unwritten, or idle before its first turn,
/// and still count as a launch in flight.
const RUN_LAUNCH_GRACE_MS: i64 = 10 * 60 * 1000;

/// Whether a run's chat is no longer running: archived, failed, or finished
/// its turn. A chat not written yet, or idle before its first turn, is a
/// launch in flight and still counts as running for
/// [`RUN_LAUNCH_GRACE_MS`] after the run started; after that it is ended
/// (a launch that never ran), so the next click starts a new run.
fn run_chat_ended(
    workspace: &WorkspaceHost,
    sessions: &SessionsEngine,
    chat_id: &str,
    started_at_ms: i64,
    now_ms: i64,
) -> bool {
    let stalled = past_launch_grace(started_at_ms, now_ms);
    let chat = match workspace.chat(chat_id) {
        Ok(Some(chat)) => chat,
        Ok(None) => return stalled,
        Err(_) => return false,
    };
    if chat.archived {
        return true;
    }
    let session = sessions.session_status(chat_id).or_else(|| workspace.session(chat_id));
    let ran = chat.harness_session_id.is_some() || session.as_ref().is_some_and(|s| s.last_completed_turn.is_some());
    session_ended(session.map(|s| s.status), ran, stalled)
}

fn past_launch_grace(started_at_ms: i64, now_ms: i64) -> bool {
    now_ms.saturating_sub(started_at_ms) > RUN_LAUNCH_GRACE_MS
}

/// Whether a run's (unarchived) chat ended, from its session status,
/// whether it ever ran a turn, and whether its launch grace is over.
fn session_ended(status: Option<mast_proto::SessionStatus>, ran: bool, stalled: bool) -> bool {
    match status {
        Some(mast_proto::SessionStatus::Errored) => true,
        Some(mast_proto::SessionStatus::Idle) | None => ran || stalled,
        Some(mast_proto::SessionStatus::Working | mast_proto::SessionStatus::AwaitingInput) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mast_proto::{HarnessId, SessionStatus};

    #[test]
    fn agents_import_the_worker_harness_is_one_that_runs_read_only() {
        let all = |_| true;
        // A default that can run read-only is kept.
        assert_eq!(import_worker_harness(HarnessId::ClaudeCode, all), Some(HarnessId::ClaudeCode));
        assert_eq!(import_worker_harness(HarnessId::Codex, all), Some(HarnessId::Codex));
        // An ACP or Cursor default falls back to Claude Code, then Codex.
        for default in [HarnessId::Cursor, HarnessId::Antigravity, HarnessId::Opencode, HarnessId::Devin] {
            assert_eq!(import_worker_harness(default, all), Some(HarnessId::ClaudeCode), "{default:?}");
            assert_eq!(
                import_worker_harness(default, |h| h != HarnessId::ClaudeCode),
                Some(HarnessId::Codex),
                "{default:?}"
            );
            // Neither offered here: refused up front.
            assert_eq!(import_worker_harness(default, |h| h == default), None, "{default:?}");
        }
        // A read-only default this host does not offer (the host's fallback
        // is not checked against the registry) is not kept: Codex runs it.
        assert_eq!(
            import_worker_harness(HarnessId::ClaudeCode, |h| h != HarnessId::ClaudeCode),
            Some(HarnessId::Codex)
        );
        assert_eq!(
            import_worker_harness(HarnessId::Codex, |h| h != HarnessId::Codex),
            Some(HarnessId::ClaudeCode)
        );
        assert_eq!(import_worker_harness(HarnessId::ClaudeCode, |_| false), None);
    }

    #[test]
    fn agents_import_the_refusal_names_where_the_default_came_from() {
        let message = no_read_only_harness_message(HarnessId::Cursor, DefaultSource::Space);
        assert!(message.contains("Claude Code or Codex"), "{message}");
        assert!(message.contains("Cursor (this Space's default) has no read-only mode"), "{message}");
        let message = no_read_only_harness_message(HarnessId::Cursor, DefaultSource::Host);
        assert!(message.contains("Cursor (this device's default) has no read-only mode"), "{message}");
        assert!(!message.contains("Space's default"), "{message}");
        let message = no_read_only_harness_message(HarnessId::ClaudeCode, DefaultSource::Host);
        assert!(message.contains("(this device's default) is not available here"), "{message}");
    }

    #[test]
    fn agents_import_a_run_idle_before_its_first_turn_ends_after_the_grace() {
        let started = 1_000_000;
        assert!(!past_launch_grace(started, started + RUN_LAUNCH_GRACE_MS));
        assert!(past_launch_grace(started, started + RUN_LAUNCH_GRACE_MS + 1));
        // In the grace: a launch in flight (idle or no session yet, no turn).
        assert!(!session_ended(Some(SessionStatus::Idle), false, false));
        assert!(!session_ended(None, false, false));
        // After it: a launch that never ran is ended.
        assert!(session_ended(Some(SessionStatus::Idle), false, true));
        assert!(session_ended(None, false, true));
        // A chat that ran and is idle ended; a working one never did.
        assert!(session_ended(Some(SessionStatus::Idle), true, false));
        assert!(!session_ended(Some(SessionStatus::Working), false, true));
        assert!(!session_ended(Some(SessionStatus::AwaitingInput), true, true));
        assert!(session_ended(Some(SessionStatus::Errored), false, false));
    }
}
