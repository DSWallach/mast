//! `swap_worker` and the hard-cap drain: a worker moves to a successor on
//! another harness, model or account from a saved checkpoint, exactly once
//! however the request arrives (the tool, a repeat, the drain).

#![allow(clippy::disallowed_methods)] // spawn sites here are tests

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use mast_engine::{EngineCore, HarnessRegistry};
use mast_engine::agent_tools::AgentTokenLease;
use mast_harness::{Harness, HarnessError, RunControls};
use mast_proto::{
    AgentEvent, ChatConfig, CreateChatForWorkItemParams, CreateChatForWorkItemReply, DoneStatus, HarnessId,
    Model, ReasoningLevel, RunRequest, SandboxLevel, StandingRoleKind, WorkItemPrompt, derive_id, roles,
};
use mast_rpc::{RpcClient, methods};
use serde_json::{Value, json};
use tokio::sync::Notify;

const DEVICE: &str = "dev-a";
const SPACE: &str = "space-1";
const MANAGED_ITEM_OP: &str = "item-w";
const OPUS: &str = "claude-opus-5-5";

type Runs = Arc<Mutex<Vec<(HarnessId, Option<String>, String)>>>;

/// Records every run; with a gate, a run stays open until it is released.
struct Scripted {
    id: HarnessId,
    runs: Runs,
    gate: Option<Arc<Notify>>,
}

#[async_trait]
impl Harness for Scripted {
    fn id(&self) -> HarnessId { self.id }
    fn display_name(&self) -> &str { "Scripted" }
    fn reasoning_levels(&self) -> &[ReasoningLevel] { &[ReasoningLevel::Medium] }
    fn deterministic_turn_end(&self) -> bool { true }
    async fn models(&self) -> Result<Vec<Model>, HarnessError> { Ok(Vec::new()) }
    fn instruction_support(&self) -> mast_harness::InstructionSupport {
        mast_harness::InstructionSupport::Supported {
            channel: mast_harness::InstructionChannel::Test,
            replace_strategy: mast_harness::InstructionReplaceStrategy::RespawnResume,
            max_bytes: 64 * 1024,
        }
    }
    async fn run(
        &self, request: RunRequest, _controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        mast_harness::require_instruction_support(self.id, &self.instruction_support(), &request)?;
        self.runs.lock().unwrap().push((self.id, request.model.clone(), request.prompt.clone()));
        let first = futures::stream::iter([Ok(AgentEvent::TextDelta { text: "ok".into() })]);
        let gate = self.gate.clone().filter(|_| !request.prompt.contains("was swapped to this chat"));
        let done = futures::stream::once(async move {
            if let Some(gate) = gate {
                gate.notified().await;
            }
            Ok(AgentEvent::Done { status: DoneStatus::Completed, result: None, error: None, session_id: None })
        });
        Ok(first.chain(done).boxed())
    }
}

fn init_repo(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    let git = |args: &[&str]| {
        let output = mast_harness::git_command()
            .args(["-c", "user.name=Zeron Test", "-c", "user.email=test@zeron.invalid",
                "-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main"])
            .args(args)
            .current_dir(path)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git runs");
        assert!(output.status.success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    std::fs::write(path.join("README"), "README\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "README"]);
}

struct Rig {
    core: EngineCore,
    client: RpcClient,
    runs: Runs,
    gate: Arc<Notify>,
    root: std::path::PathBuf,
    /// The Manager's run lease: a token is only valid while it is held.
    manager_token: AgentTokenLease,
}

/// A host with a Manager chat that holds the Manager role of the item `w`.
async fn host(gated: bool) -> (Rig, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let (repo, data) = (root.join("repo"), root.join("data"));
    let runs: Runs = Arc::default();
    let gate = Arc::new(Notify::new());
    let registry = HarnessRegistry::new();
    for id in [HarnessId::ClaudeCode, HarnessId::Codex] {
        registry.register(Arc::new(Scripted { id, runs: runs.clone(), gate: gated.then(|| gate.clone()) }));
    }
    init_repo(&repo);
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("device-id"), DEVICE).unwrap();
    let core = EngineCore::assemble(&data, Arc::new(registry), HarnessId::ClaudeCode, None).unwrap();
    let client = mast_rpc::memory_client(core.rpc_service());
    client.call(methods::MUTATE, json!({"op":"createSpace","spaceId":SPACE,"deviceId":DEVICE,"path":repo})).await.unwrap();
    // Seed the Manager without an automatic work item so its role defines its scope.
    core.workspace.create_chat("manager", Some(SPACE), Some(&core.device_id), None, None).unwrap();
    client.call(methods::WORK_OUTLINE_MUTATE,
        json!({"op":"createWorkItem","spaceId":SPACE,"title":"w","operationId":MANAGED_ITEM_OP})).await.unwrap();
    let item = derive_id(MANAGED_ITEM_OP, roles::ITEM);
    core.workspace.adopt_standing_role(StandingRoleKind::Manager, &item, "manager", &[]).unwrap();
    let manager_token = core.sessions.agent_tokens().mint("manager", "run-manager", SPACE, &core.device_id);
    let origin = client
        .call(
            mast_proto::agent_tools::AUTHENTICATE_METHOD,
            json!({"token": manager_token.token()}),
        )
        .await
        .expect("the Manager's run token authenticates");
    assert_eq!(origin["chatId"], "manager");
    assert_eq!(origin["managerScopeItemId"], item.as_str());
    (Rig { core, client, runs, gate, root, manager_token }, tmp)
}

async fn worker(
    rig: &Rig, item_op: &str, operation: &str, parent: Option<&str>, harness: HarnessId,
) -> String {
    let request = CreateChatForWorkItemParams {
        work_item_id: derive_id(item_op, roles::ITEM),
        initial_prompt: WorkItemPrompt { text: "do the task".into(), attachments: Vec::new() },
        config: Some(ChatConfig {
            approval_rules: false,
            harness,
            model: Some(OPUS.into()),
            reasoning: None,
            model_options: Default::default(),
            sandbox: SandboxLevel::WorkspaceWrite,
            auto_approve: false,
        }),
        execution_override: None,
        worktree_choice: None,
        operation_id: operation.into(),
        parent_chat_id: parent.map(str::to_owned),
        target_device_id: None,
        account_id: None,
        standing_role: None,
    };
    let reply: CreateChatForWorkItemReply = serde_json::from_value(
        rig.client.call(methods::CREATE_CHAT_FOR_WORK_ITEM, serde_json::to_value(request).unwrap()).await.unwrap(),
    ).unwrap();
    reply.chat_id
}

async fn swap(rig: &Rig, arguments: Value) -> Result<Value, String> {
    rig.client
        .call(mast_proto::agent_tools::TOOL_CALL_METHOD, json!({"token": rig.manager_token.token(), "tool": "swap_worker", "arguments": arguments}))
        .await
        .map_err(|error| error.to_string())
}

async fn until(what: &str, mut ready: impl FnMut() -> bool) {
    for _ in 0..300 {
        if ready() { return; }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

async fn settle() { tokio::time::sleep(Duration::from_millis(2500)).await; }

fn children_of_manager(rig: &Rig) -> Vec<String> {
    rig.core.workspace.read_chats().unwrap().into_iter()
        .filter(|chat| chat.parent_chat_id.as_deref() == Some("manager"))
        .map(|chat| chat.id)
        .collect()
}

fn swapped_runs(rig: &Rig) -> Vec<(HarnessId, String)> {
    rig.runs.lock().unwrap().iter()
        .filter(|(_, _, prompt)| prompt.contains("was swapped to this chat"))
        .map(|(harness, _, prompt)| (*harness, prompt.clone()))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_swap_saves_the_checkout_and_continues_on_the_other_harness_exactly_once() {
    let (rig, _tmp) = host(false).await;
    std::fs::write(rig.root.join("repo/unsaved.txt"), "unsaved\n").unwrap();
    let chat = worker(&rig, MANAGED_ITEM_OP, "launch-w", Some("manager"), HarnessId::ClaudeCode).await;
    until("the worker's first turn", || rig.runs.lock().unwrap().len() == 1).await;
    settle().await;

    let reply = swap(&rig, json!({"chat": chat, "harness": "codex", "reason": "try codex", "idempotencyKey": "swap-1"})).await.unwrap();
    assert_eq!(reply["status"], "swapped");
    assert_eq!(reply["replayed"], false);
    let successor = reply["successorChatId"].as_str().unwrap().to_owned();
    let config = rig.core.workspace.chat_config(&successor).unwrap();
    assert_eq!(config.harness, HarnessId::Codex);
    assert!(!rig.core.workspace.chat(&chat).unwrap().unwrap().archived, "the old chat is kept");
    assert_eq!(rig.core.workspace.chat(&successor).unwrap().unwrap().parent_chat_id.as_deref(), Some("manager"));

    let saved = mast_engine::task_checkpoint::list(&rig.root.join("repo")).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!((saved[0].meta.chat_id.as_str(), saved[0].meta.reason.as_str()), (chat.as_str(), "swap"));
    assert_eq!(reply["checkpoint"]["commit"], saved[0].commit.as_str());
    until("the successor's run", || !swapped_runs(&rig).is_empty()).await;
    let runs = swapped_runs(&rig);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].0, HarnessId::Codex);
    assert!(runs[0].1.contains(&saved[0].commit), "the prompt names the checkpoint");

    // A repeat, and a different request for the same chat, return the one successor.
    let again = swap(&rig, json!({"chat": chat, "harness": "codex", "idempotencyKey": "swap-1"})).await.unwrap();
    assert_eq!((again["successorChatId"].as_str(), again["replayed"].as_bool()), (Some(successor.as_str()), Some(true)));
    let other = swap(&rig, json!({"chat": chat, "model": "claude-sonnet-5-5", "idempotencyKey": "swap-2"})).await.unwrap();
    assert_eq!(other["successorChatId"], successor.as_str());
    settle().await;
    assert_eq!(swapped_runs(&rig).len(), 1);
    assert_eq!(children_of_manager(&rig).len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_swap_can_choose_the_model_and_is_refused_outside_the_callers_scope() {
    let (rig, _tmp) = host(false).await;
    let mine = worker(&rig, MANAGED_ITEM_OP, "launch-mine", Some("manager"), HarnessId::ClaudeCode).await;
    let other_item_op = "item-unmanaged";
    rig.client.call(methods::WORK_OUTLINE_MUTATE,
        json!({"op":"createWorkItem","spaceId":SPACE,"title":"Unmanaged","operationId":other_item_op})).await.unwrap();
    let stranger = worker(&rig, other_item_op, "launch-stranger", None, HarnessId::ClaudeCode).await;
    until("both first turns", || rig.runs.lock().unwrap().len() == 2).await;
    settle().await;

    let refused = swap(&rig, json!({"chat": stranger, "idempotencyKey": "s-stranger"})).await.unwrap_err();
    assert!(refused.contains("work-outline/unauthorized"), "{refused}");
    assert!(swap(&rig, json!({"chat": "manager", "idempotencyKey": "s-self"})).await.is_err());
    assert!(swap(&rig, json!({"chat": mine, "harness": "codex", "accountId": "a:b", "idempotencyKey": "s-bad"})).await.is_err());
    assert!(swap(&rig, json!({"chat": mine, "when": "later", "idempotencyKey": "s-when"})).await.is_err());

    let reply = swap(&rig, json!({"chat": mine, "model": "claude-sonnet-5-5", "idempotencyKey": "s-model"})).await.unwrap();
    let successor = reply["successorChatId"].as_str().unwrap();
    let config = rig.core.workspace.chat_config(successor).unwrap();
    assert_eq!((config.harness, config.model.as_deref()), (HarnessId::ClaudeCode, Some("claude-sonnet-5-5")));

    // A worker is not an orchestrator.
    let worker_lease = rig.core.sessions.agent_tokens().mint(&mine, "run-mine", SPACE, &rig.core.device_id);
    let refused = rig.client
        .call(mast_proto::agent_tools::TOOL_CALL_METHOD,
            json!({"token": worker_lease.token(), "tool": "swap_worker", "arguments": {"chat": stranger, "idempotencyKey": "s-worker"}}))
        .await.unwrap_err().to_string();
    assert!(refused.contains("agent-tools/forbidden"), "{refused}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_swap_waits_for_the_turn_to_end_unless_asked_to_interrupt() {
    let (rig, _tmp) = host(true).await;
    let chat = worker(&rig, MANAGED_ITEM_OP, "launch-w", Some("manager"), HarnessId::ClaudeCode).await;
    until("the running turn", || rig.core.sessions.turn_in_flight(&chat)).await;

    let scheduled = swap(&rig, json!({"chat": chat, "harness": "codex", "idempotencyKey": "after"})).await.unwrap();
    assert_eq!(scheduled["status"], "scheduled");
    settle().await;
    assert_eq!(children_of_manager(&rig), vec![chat.clone()], "the turn was not cut short");

    rig.gate.notify_one();
    until("the successor", || children_of_manager(&rig).len() == 2).await;
    until("the successor's run", || !swapped_runs(&rig).is_empty()).await;
    settle().await;
    assert_eq!(swapped_runs(&rig).len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn when_now_interrupts_the_running_turn_first() {
    let (rig, _tmp) = host(true).await;
    let chat = worker(&rig, MANAGED_ITEM_OP, "launch-w", Some("manager"), HarnessId::ClaudeCode).await;
    until("the running turn", || rig.core.sessions.turn_in_flight(&chat)).await;

    let reply = swap(&rig, json!({"chat": chat, "harness": "codex", "when": "now", "idempotencyKey": "now"})).await.unwrap();
    assert_eq!(reply["status"], "swapped");
    assert!(!rig.core.sessions.turn_in_flight(&chat), "the old turn was interrupted");
    until("the successor's run", || !swapped_runs(&rig).is_empty()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_drain_moves_a_worker_at_its_turn_boundary_only_when_a_provider_has_room() {
    let (rig, _tmp) = host(false).await;
    // Claude at its cap and Codex over its own: nowhere to go, so nothing moves.
    mast_engine::quota_probes::set_test_reading(HarnessId::ClaudeCode, Some((0.9, 0.7)));
    mast_engine::quota_probes::set_test_reading(HarnessId::Codex, Some((0.8, 0.7)));
    let stuck = worker(&rig, MANAGED_ITEM_OP, "launch-stuck", Some("manager"), HarnessId::ClaudeCode).await;
    until("the first turn", || rig.runs.lock().unwrap().len() == 1).await;
    settle().await;
    assert_eq!(children_of_manager(&rig), vec![stuck.clone()], "no provider has room");

    // Codex has room now; the next turn boundary drains the worker.
    mast_engine::quota_probes::set_test_reading(HarnessId::Codex, Some((0.1, 0.7)));
    let moved = worker(&rig, MANAGED_ITEM_OP, "launch-moved", Some("manager"), HarnessId::ClaudeCode).await;
    until("the drain's successor", || children_of_manager(&rig).len() == 3).await;
    settle().await;
    assert_eq!(children_of_manager(&rig).len(), 3, "one successor");
    let successor = children_of_manager(&rig).into_iter().find(|id| *id != stuck && *id != moved).unwrap();
    assert_eq!(rig.core.workspace.chat_config(&successor).unwrap().harness, HarnessId::Codex);
    let runs = swapped_runs(&rig);
    assert_eq!(runs.len(), 1);
    assert!(runs[0].1.contains("hard usage cap"));

    // The record is shared: a manual swap of the drained chat returns the same successor.
    let again = swap(&rig, json!({"chat": moved, "harness": "codex", "idempotencyKey": "after-drain"})).await.unwrap();
    assert_eq!(again["successorChatId"], successor.as_str());
    assert_eq!(again["replayed"], true);
}
