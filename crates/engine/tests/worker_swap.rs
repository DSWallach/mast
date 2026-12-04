//! `swap_worker` and the hard-cap drain: a worker moves to a successor on
//! another harness, model or account from a saved checkpoint, exactly once
//! however the request arrives (the tool, a repeat, the drain).

#![allow(clippy::disallowed_methods)] // spawn sites here are tests

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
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
    quota: mast_engine::quota_probes::OfflineQuotaFixture,
}

/// A host with a Manager chat that holds the Manager role of the item `w`.
async fn host(gated: bool) -> (Rig, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let rig = boot(&root, gated, true).await;
    (rig, tmp)
}

/// A host whose successor turns pass the per-turn provider admission, which
/// reads the offline quota fixture.
async fn host_with_turn_gate() -> (Rig, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let rig = boot_with(&root, false, true, true).await;
    (rig, tmp)
}

async fn boot(root: &std::path::Path, gated: bool, first_boot: bool) -> Rig {
    boot_with(root, gated, first_boot, false).await
}

/// `turn_gate` keeps the per-turn provider admission, which reads the offline
/// quota fixture; the launch-time check stays off either way.
async fn boot_with(root: &std::path::Path, gated: bool, first_boot: bool, turn_gate: bool) -> Rig {
    crate::test_log();
    let (repo, data) = (root.join("repo"), root.join("data"));
    let runs: Runs = Arc::default();
    let gate = Arc::new(Notify::new());
    let registry = HarnessRegistry::new();
    for id in [HarnessId::ClaudeCode, HarnessId::Codex] {
        registry.register(Arc::new(Scripted { id, runs: runs.clone(), gate: gated.then(|| gate.clone()) }));
    }
    if first_boot {
        init_repo(&repo);
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("device-id"), DEVICE).unwrap();
    }
    let core = EngineCore::assemble(&data, Arc::new(registry), HarnessId::ClaudeCode, None).unwrap();
    // The scripted harnesses have no provider to read, so the launch gate would
    // hold every successor turn; admission has its own tests.
    if turn_gate { core.test_disable_launch_quota_gate(); } else { core.test_disable_quota_gate(); }
    let quota = core.offline_quota_fixture();
    let client = mast_rpc::memory_client(core.rpc_service());
    let item = derive_id(MANAGED_ITEM_OP, roles::ITEM);
    if first_boot {
        client.call(methods::MUTATE, json!({"op":"createSpace","spaceId":SPACE,"deviceId":DEVICE,"path":repo})).await.unwrap();
        // Seed the Manager without an automatic work item so its role defines its scope.
        core.workspace.create_chat("manager", Some(SPACE), Some(&core.device_id), None, None).unwrap();
        client.call(methods::WORK_OUTLINE_MUTATE,
            json!({"op":"createWorkItem","spaceId":SPACE,"title":"w","operationId":MANAGED_ITEM_OP})).await.unwrap();
        core.workspace.adopt_standing_role(StandingRoleKind::Manager, &item, "manager", &[]).unwrap();
    }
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
    Rig { core, client, runs, gate, root: root.to_path_buf(), manager_token, quota }
}

async fn restart(rig: Rig, gated: bool) -> Rig {
    let root = rig.root.clone();
    rig.core.shutdown().await;
    drop(rig);
    boot(&root, gated, false).await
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
        launch_role: None,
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

async fn replayed_swap(rig: &Rig, args: Value) -> Value {
    for _ in 0..300 {
        let reply = swap(rig, args.clone()).await.unwrap();
        if reply["replayed"] == true { return reply; }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("swap did not reach durable completion");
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

    let invalid = swap(&rig, json!({"chat": mine, "harness": "codex", "accountId": "unknown", "idempotencyKey": "s-unknown"})).await.unwrap_err();
    assert!(invalid.contains("unknown account"), "{invalid}");
    assert!(swap(&rig, json!({"chat": mine, "harness": "cursor", "idempotencyKey": "s-disabled"})).await.is_err());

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
    let source = rig.core.doc_host.open(&chat).unwrap();
    until("the running turn's streaming entry", || {
        source.doc().read_entries().unwrap().iter()
            .any(|entry| entry.status == Some(mast_doc::MessageStatus::Streaming))
    }).await;

    let reply = swap(&rig, json!({"chat": chat, "harness": "codex", "when": "now", "idempotencyKey": "now"})).await.unwrap();
    assert!(matches!(reply["status"].as_str(), Some("scheduled" | "swapped")), "{reply}");
    // The source harness is still gated. Only an interrupt can abort this turn.
    until("the source turn's durable aborted status", || {
        source.doc().read_entries().unwrap().iter()
            .any(|entry| entry.status == Some(mast_doc::MessageStatus::Aborted))
    }).await;
    // The boundary watcher can win the swap claim while the RPC is settling the interrupt.
    let prefix = format!("work-outline:worker-swap-request:{}:{chat}:first:", chat.len());
    let request = rig.core.workspace.ledger_find_prefix(&prefix).unwrap().expect("durable swap request");
    let terminal = format!("terminal:{request}");
    until("the durable swap completion", || rig.core.workspace.ledger_holds(&terminal)).await;
    let replay = swap(&rig, json!({"chat": chat, "idempotencyKey": "now"})).await.unwrap();
    assert_eq!(replay["status"], "swapped");
    assert_eq!(replay["replayed"], true);
    let successor = rig.core.workspace.handed_off_to(&chat).expect("durable hand-off");
    assert_eq!(replay["successorChatId"], successor.as_str());
    until("the successor's run", || !swapped_runs(&rig).is_empty()).await;
    assert_eq!(swapped_runs(&rig).len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_drain_moves_a_worker_at_its_turn_boundary_only_when_a_provider_has_room() {
    let (rig, _tmp) = host(false).await;
    rig.quota.set_reading(HarnessId::ClaudeCode, 0.9, 0.7);
    let unknown = worker(&rig, MANAGED_ITEM_OP, "launch-unknown", Some("manager"), HarnessId::ClaudeCode).await;
    until("the worker with unknown destination headroom", || rig.runs.lock().unwrap().len() == 1).await;
    settle().await;
    assert_eq!(children_of_manager(&rig), vec![unknown.clone()]);
    assert!(swapped_runs(&rig).is_empty(), "an unknown destination is not eligible");

    // Codex over its cap: still nowhere to go.
    rig.quota.set_reading(HarnessId::Codex, 0.8, 0.7);
    let stuck = worker(&rig, MANAGED_ITEM_OP, "launch-stuck", Some("manager"), HarnessId::ClaudeCode).await;
    until("the second worker's turn", || rig.runs.lock().unwrap().len() == 2).await;
    settle().await;
    assert_eq!(children_of_manager(&rig).len(), 2, "no provider has room");
    assert!(swapped_runs(&rig).is_empty());

    // Codex has room now; the next turn boundary drains the worker.
    rig.quota.set_reading(HarnessId::Codex, 0.1, 0.7);
    let retries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts = retries.clone();
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, _| {
        event == "credit_fallback_successor" && attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0
    })));
    let moved = worker(&rig, MANAGED_ITEM_OP, "launch-moved", Some("manager"), HarnessId::ClaudeCode).await;
    until("the drain's successor", || children_of_manager(&rig).len() == 4).await;
    settle().await;
    assert_eq!(children_of_manager(&rig).len(), 4, "one successor");
    let successor = children_of_manager(&rig).into_iter().find(|id| *id != stuck && *id != moved && *id != unknown).unwrap();
    assert_eq!(rig.core.workspace.chat_config(&successor).unwrap().harness, HarnessId::Codex);
    let runs = swapped_runs(&rig);
    assert_eq!(runs.len(), 1);
    assert!(retries.load(std::sync::atomic::Ordering::Relaxed) >= 2, "the idle drain recovered its first failure");
    assert!(runs[0].1.contains("hard usage cap"));

    // The record is shared: a manual swap of the drained chat returns the same successor.
    let again = replayed_swap(&rig, json!({"chat": moved, "harness": "codex", "idempotencyKey": "after-drain"})).await;
    assert_eq!(again["successorChatId"], successor.as_str());
    assert_eq!(again["replayed"], true);
}


#[tokio::test(flavor = "multi_thread")]
async fn an_acknowledged_after_turn_swap_recovers_on_a_fresh_host() {
    let (first, _tmp) = host(true).await;
    let chat = worker(&first, MANAGED_ITEM_OP, "launch-restart-pending", Some("manager"), HarnessId::ClaudeCode).await;
    until("the source turn", || first.core.sessions.turn_in_flight(&chat)).await;
    let args = json!({"chat": chat, "harness": "codex", "idempotencyKey": "restart-pending"});
    assert_eq!(swap(&first, args.clone()).await.unwrap()["status"], "scheduled");
    assert!(swapped_runs(&first).is_empty());

    let second = restart(first, false).await;
    until("the recovered successor", || !swapped_runs(&second).is_empty()).await;
    until("the finished hand-off", || second.core.workspace.handed_off_to(&chat).is_some()).await;
    settle().await;
    assert_eq!(swapped_runs(&second).len(), 1);
    assert_eq!(replayed_swap(&second, args).await["replayed"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_swap_recovers_after_the_durable_start_before_checkpoint_or_launch() {
    let (first, _tmp) = host(false).await;
    std::fs::write(first.root.join("repo/unfinished.txt"), "unfinished
").unwrap();
    let chat = worker(&first, MANAGED_ITEM_OP, "launch-restart-started", Some("manager"), HarnessId::ClaudeCode).await;
    until("the source turn", || first.runs.lock().unwrap().len() == 1).await;
    settle().await;
    let source = chat.clone();
    let claims = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = claims.clone();
    first.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, chat| {
        if event != "worker_swap_started" || chat != source.as_str() { return false; }
        seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        true
    })));
    let args = json!({"chat": chat, "harness": "codex", "idempotencyKey": "restart-started"});
    assert_eq!(swap(&first, args.clone()).await.unwrap()["status"], "scheduled");
    until("the durable start", || claims.load(std::sync::atomic::Ordering::Relaxed) > 0).await;
    assert_eq!(children_of_manager(&first), vec![chat.clone()]);
    assert!(mast_engine::task_checkpoint::list(&first.root.join("repo")).unwrap().is_empty());
    let queued = first.core.doc_host.queue_message(&chat, "queued during transfer", Vec::new()).unwrap();
    let source_doc = first.core.doc_host.open(&chat).unwrap();
    first.core.doc_host.drain_queue(&source_doc).await;
    assert!(source_doc.doc().read_queue().unwrap().iter().any(|row| row.id == queued));
    assert_eq!(first.runs.lock().unwrap().len(), 1, "the source's next turn waits");
    drop(source_doc);

    let second = restart(first, false).await;
    until("the resumed successor", || !swapped_runs(&second).is_empty()).await;
    until("the finished hand-off", || second.core.workspace.handed_off_to(&chat).is_some()).await;
    settle().await;
    assert_eq!(swapped_runs(&second).len(), 1);
    assert_eq!(mast_engine::task_checkpoint::list(&second.root.join("repo")).unwrap().len(), 1);
    assert_eq!(replayed_swap(&second, args).await["replayed"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_swap_replays_provenance_and_settlement_without_starting_another_successor() {
    for failpoint in ["worker_swap_provenance", "worker_swap_created"] {
        let (first, _tmp) = host(false).await;
        let chat = worker(&first, MANAGED_ITEM_OP, "launch-restart-final", Some("manager"), HarnessId::ClaudeCode).await;
        until("the source turn", || first.runs.lock().unwrap().len() == 1).await;
        settle().await;
        let source = chat.clone();
        first.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, chat| {
            event == failpoint && chat == source.as_str()
        })));
        let args = json!({"chat": chat, "harness": "codex", "idempotencyKey": "restart-final"});
        assert_eq!(swap(&first, args.clone()).await.unwrap()["status"], "scheduled");
        until("durable hand-off provenance", || first.core.workspace.handed_off_to(&chat).is_some()).await;
        let successor = first.core.workspace.handed_off_to(&chat).unwrap();
        assert_eq!(swapped_runs(&first).len(), 1);
        assert_eq!(swap(&first, args.clone()).await.unwrap()["status"], "scheduled");

        let second = restart(first, false).await;
        until("recovered settlement notice", || {
            second.core.doc_host.open(&chat).unwrap().doc().read_entries().unwrap().iter()
                .flat_map(|entry| &entry.parts)
                .any(|part| matches!(part, mast_doc::MessagePart::Text { text, .. } if text.contains(&successor) && text.contains("Continued in")))
        }).await;
        let reply = replayed_swap(&second, args).await;
        assert_eq!(reply["successorChatId"], successor.as_str());
        assert_eq!(reply["replayed"], true);
        assert!(swapped_runs(&second).is_empty());
        assert_eq!(children_of_manager(&second).len(), 2);
    }
}


#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_drain_stays_cancelled_on_a_fresh_host_and_allows_an_explicit_swap() {
    let (first, _tmp) = host(true).await;
    let chat = worker(&first, MANAGED_ITEM_OP, "launch-cancelled", Some("manager"), HarnessId::ClaudeCode).await;
    until("a running source", || first.core.sessions.turn_in_flight(&chat)).await;
    let source = chat.clone();
    let pending = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let parked = pending.clone();
    let allow_claim = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let allowed = allow_claim.clone();
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = cancelled.clone();
    first.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, chat| {
        if chat != source.as_str() { return false; }
        match event {
            "worker_swap_before_claim" => {
                parked.store(true, std::sync::atomic::Ordering::Relaxed);
                !allowed.load(std::sync::atomic::Ordering::Relaxed)
            }
            "worker_swap_cancelled" => {
                seen.store(true, std::sync::atomic::Ordering::Relaxed);
                true
            }
            _ => false,
        }
    })));
    first.quota.set_reading(HarnessId::ClaudeCode, 0.9, 0.7);
    first.quota.set_reading(HarnessId::Codex, 0.1, 0.7);
    first.gate.notify_one();
    until("the durable drain request", || pending.load(std::sync::atomic::Ordering::Relaxed)).await;
    // Losing eligibility at the boundary exercises cancellation without the
    // separate reset and admission policy.
    first.core.workspace.set_chat_archived(&chat, true).unwrap();
    allow_claim.store(true, std::sync::atomic::Ordering::Relaxed);
    until("durable cancellation", || cancelled.load(std::sync::atomic::Ordering::Relaxed)).await;

    let second = restart(first, false).await;
    assert!(second.core.workspace.chat(&chat).unwrap().unwrap().archived);
    assert!(second.core.workspace.set_chat_archived(&chat, false).unwrap());
    settle().await;
    assert_eq!(children_of_manager(&second), vec![chat.clone()]);
    assert!(swapped_runs(&second).is_empty());
    assert!(second.core.workspace.handed_off_to(&chat).is_none());
    assert!(mast_engine::task_checkpoint::list(&second.root.join("repo")).unwrap().is_empty());
    let args = json!({"chat": chat, "harness": "codex", "idempotencyKey": "after-cancelled-drain"});
    let reply = swap(&second, args).await.unwrap();
    assert_eq!(reply["status"], "swapped");
    assert_eq!(swapped_runs(&second).len(), 1);
}

fn run_position(rig: &Rig, needle: &str) -> Option<usize> {
    rig.runs.lock().unwrap().iter().position(|(_, _, prompt)| prompt.contains(needle))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dispatch_reservation_holds_the_swap_start_until_its_turn_has_run() {
    let (rig, _tmp) = host(false).await;
    let chat = worker(&rig, MANAGED_ITEM_OP, "launch-reserved", Some("manager"), HarnessId::ClaudeCode).await;
    until("the source turn", || rig.runs.lock().unwrap().len() == 1).await;
    settle().await;
    // The queue drain takes its row under a dispatch reservation. The hook
    // keeps it there, after the take and before the send.
    let source = chat.clone();
    let (reached, release) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    let (seen, open) = (reached.clone(), release.clone());
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, chat| {
        if event != "queued_delivery_crash_after_take" || chat != source.as_str() { return false; }
        seen.store(true, Relaxed);
        while !open.load(Relaxed) { std::thread::sleep(Duration::from_millis(10)); }
        false
    })));
    rig.core.doc_host.queue_message(&chat, "queued during the race", Vec::new()).unwrap();
    let (host, doc) = (rig.core.doc_host.clone(), rig.core.doc_host.open(&chat).unwrap());
    tokio::spawn(async move { host.drain_queue(&doc).await });
    until("the reserved dispatch", || reached.load(Relaxed)).await;

    let args = json!({"chat": chat, "harness": "codex", "idempotencyKey": "reserved"});
    assert_eq!(swap(&rig, args.clone()).await.unwrap()["status"], "scheduled");
    settle().await;
    assert!(swapped_runs(&rig).is_empty(), "the swap did not start under a reserved dispatch");
    assert_eq!(children_of_manager(&rig), vec![chat.clone()]);
    assert!(mast_engine::task_checkpoint::list(&rig.root.join("repo")).unwrap().is_empty());
    assert!(run_position(&rig, "queued during the race").is_none());

    // The queued turn runs on the source first; only then does the swap start.
    release.store(true, Relaxed);
    until("the swap after the queued turn", || !swapped_runs(&rig).is_empty()).await;
    settle().await;
    let (queued, swapped) = (run_position(&rig, "queued during the race"), run_position(&rig, "was swapped to this chat"));
    assert!(queued.is_some_and(|queued| queued < swapped.unwrap()), "{queued:?} {swapped:?}");
    assert_eq!(swapped_runs(&rig).len(), 1);
    // The source already took the row, so the swap's queue forward leaves it alone.
    let copies = rig.runs.lock().unwrap().iter().filter(|(_, _, prompt)| prompt.contains("queued during the race")).count();
    assert_eq!(copies, 1, "a row the source drain claimed is not forwarded as well");
    assert_eq!(replayed_swap(&rig, args).await["successorChatId"], rig.core.workspace.handed_off_to(&chat).unwrap().as_str());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_message_and_a_swap_racing_for_the_turn_boundary_never_both_start() {
    let (rig, _tmp) = host(true).await;
    let chat = worker(&rig, MANAGED_ITEM_OP, "launch-boundary", Some("manager"), HarnessId::ClaudeCode).await;
    until("the running turn", || rig.core.sessions.turn_in_flight(&chat)).await;
    rig.core.doc_host.queue_message(&chat, "queued at the boundary", Vec::new()).unwrap();
    let args = json!({"chat": chat, "harness": "codex", "idempotencyKey": "boundary"});
    assert_eq!(swap(&rig, args.clone()).await.unwrap()["status"], "scheduled");

    // The first turn ends: the queue drain and the swap both wake at the
    // boundary. If the queued turn wins, it is gated and holds the swap back
    // until it is released too.
    for _ in 0..300 {
        rig.gate.notify_one();
        if !swapped_runs(&rig).is_empty() { break; }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    settle().await;
    assert_eq!(swapped_runs(&rig).len(), 1);
    // A queued row the swap forwarded runs on the successor afterwards; only a
    // run on the source harness counts as the source starting a turn.
    let queued = rig.runs.lock().unwrap().iter()
        .position(|(harness, _, prompt)| *harness == HarnessId::ClaudeCode && prompt.contains("queued at the boundary"));
    let swapped = run_position(&rig, "was swapped to this chat").unwrap();
    assert!(queued.is_none_or(|queued| queued < swapped), "the source never starts a turn after the swap started: {queued:?} {swapped}; runs {:?}",
        rig.runs.lock().unwrap().iter().map(|(h, _, p)| (*h, p.chars().take(60).collect::<String>())).collect::<Vec<_>>());
    assert_eq!(replayed_swap(&rig, args).await["successorChatId"], rig.core.workspace.handed_off_to(&chat).unwrap().as_str());
}

/// Holds a swap of `chat` at its durable start (where the source can no longer
/// start a turn) until the returned flag is cleared.
fn hold_swap_at_start(rig: &Rig, chat: &str) -> (Arc<AtomicBool>, Arc<AtomicBool>) {
    let (reached, hold) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(true)));
    let (seen, held, source) = (reached.clone(), hold.clone(), chat.to_owned());
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, chat| {
        if event != "worker_swap_started" || chat != source.as_str() { return false; }
        seen.store(true, Relaxed);
        held.load(Relaxed)
    })));
    (reached, hold)
}

fn runs_with(rig: &Rig, harness: HarnessId, needle: &str) -> usize {
    rig.runs.lock().unwrap().iter().filter(|(ran, _, prompt)| *ran == harness && prompt.contains(needle)).count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_row_queued_on_a_worker_during_its_swap_follows_the_work_to_the_successor() {
    let (rig, _tmp) = host(false).await;
    let chat = worker(&rig, MANAGED_ITEM_OP, "launch-forward", Some("manager"), HarnessId::ClaudeCode).await;
    until("the source turn", || rig.runs.lock().unwrap().len() == 1).await;
    settle().await;
    let (reached, hold) = hold_swap_at_start(&rig, &chat);
    let args = json!({"chat": chat, "harness": "codex", "idempotencyKey": "forward"});
    assert_eq!(swap(&rig, args.clone()).await.unwrap()["status"], "scheduled");
    until("the durable start", || reached.load(Relaxed)).await;

    // Started: the source's drain keeps both rows queued until the swap is terminal.
    let queued = rig.core.doc_host.queue_message(&chat, "queued during the swap", Vec::new()).unwrap();
    rig.core.doc_host.hold_message(&chat, "held-during-swap", "Held note during the swap", "manager").await.unwrap();
    let source_doc = rig.core.doc_host.open(&chat).unwrap();
    rig.core.doc_host.drain_queue(&source_doc).await;
    let ids: Vec<String> = source_doc.doc().read_queue().unwrap().into_iter().map(|row| row.id).collect();
    assert!(ids.contains(&queued) && ids.contains(&"held-during-swap".to_owned()), "{ids:?}");

    hold.store(false, Relaxed);
    let successor = replayed_swap(&rig, args).await["successorChatId"].as_str().unwrap().to_owned();
    until("the forwarded row's run", || runs_with(&rig, HarnessId::Codex, "queued during the swap") > 0).await;
    settle().await;
    assert_eq!(runs_with(&rig, HarnessId::Codex, "queued during the swap"), 1, "forwarded once");
    assert_eq!(runs_with(&rig, HarnessId::ClaudeCode, "queued during the swap"), 0, "the swapped-out worker never runs it");
    let (forwarded, swapped) = (run_position(&rig, "queued during the swap").unwrap(), run_position(&rig, "was swapped to this chat").unwrap());
    assert!(swapped < forwarded, "behind the successor's first turn");
    assert!(source_doc.doc().read_queue().unwrap().is_empty(), "nothing is left on the swapped-out worker");

    // The held note moved still held: it started no turn of its own and the
    // source never saw it. It waits on the successor, or rode along its next turn.
    assert_eq!(runs_with(&rig, HarnessId::ClaudeCode, "Held note during the swap"), 0);
    let alone = rig.runs.lock().unwrap().iter()
        .filter(|(_, _, prompt)| prompt.contains("Held note during the swap") && !prompt.contains("queued during the swap"))
        .count();
    assert_eq!(alone, 0, "a held note starts no turn");
    let successor_doc = rig.core.doc_host.open(&successor).unwrap();
    let still_held = successor_doc.doc().read_queue().unwrap().into_iter().find(|row| row.id == "held-during-swap");
    match still_held {
        Some(row) => assert!(matches!(row.delivery_gate, Some(mast_doc::QueueDeliveryGate::HeldUntilWork { .. }))),
        None => assert!(successor_doc.doc().read_entries().unwrap().iter().any(|entry| entry.id == "held-during-swap"),
            "the held note reached the successor"),
    }

    // A later send to the swapped-out worker goes to its successor too.
    rig.core.doc_host.queue_message_from(&chat, Some("sent-after-swap"), "sent after the swap", Vec::new(), false, None,
        mast_proto::TurnOrigin::User).await.unwrap();
    until("the redirected send", || runs_with(&rig, HarnessId::Codex, "sent after the swap") > 0).await;
    assert_eq!(runs_with(&rig, HarnessId::ClaudeCode, "sent after the swap"), 0);
    let steer = mast_doc::SessionCommandPayload::Steer { prompt: "steer the old worker".into(), message_id: None };
    let refused = rig.core.doc_host.queue_user_command(&chat, None, steer, Vec::new(), None).await.unwrap_err();
    assert!(refused.to_string().contains(&format!("This worker was replaced by chat {successor}")), "{refused}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_swap_leaves_the_queue_on_the_worker_and_runs_it_there() {
    let (rig, _tmp) = host(false).await;
    let chat = worker(&rig, MANAGED_ITEM_OP, "launch-failed", Some("manager"), HarnessId::ClaudeCode).await;
    until("the source turn", || rig.runs.lock().unwrap().len() == 1).await;
    settle().await;
    let (reached, hold) = hold_swap_at_start(&rig, &chat);
    let args = json!({"chat": chat, "harness": "codex", "idempotencyKey": "failed"});
    assert_eq!(swap(&rig, args.clone()).await.unwrap()["status"], "scheduled");
    until("the durable start", || reached.load(Relaxed)).await;
    let queued = rig.core.doc_host.queue_message(&chat, "queued before a failed swap", Vec::new()).unwrap();

    // The worker loses eligibility after the start: the swap fails before any successor exists.
    rig.core.workspace.set_chat_archived(&chat, true).unwrap();
    hold.store(false, Relaxed);
    let mut failed = None;
    for _ in 0..300 {
        if let Err(error) = swap(&rig, args.clone()).await { failed = Some(error); break; }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(failed.is_some(), "the swap failed");
    assert_eq!(children_of_manager(&rig), vec![chat.clone()], "no successor");
    let source_doc = rig.core.doc_host.open(&chat).unwrap();
    // The failed swap's drain kick may already have revived the worker for it.
    assert!(source_doc.doc().read_queue().unwrap().iter().any(|row| row.id == queued)
        || runs_with(&rig, HarnessId::ClaudeCode, "queued before a failed swap") == 1, "the row stays with the worker");

    // Back in service, the worker runs its own row: the failed swap forwarded nothing.
    rig.core.workspace.set_chat_archived(&chat, false).unwrap();
    rig.core.doc_host.drain_queue(&source_doc).await;
    until("the row on the worker", || runs_with(&rig, HarnessId::ClaudeCode, "queued before a failed swap") > 0).await;
    settle().await;
    assert_eq!(runs_with(&rig, HarnessId::ClaudeCode, "queued before a failed swap"), 1);
    assert_eq!(runs_with(&rig, HarnessId::Codex, "queued before a failed swap"), 0);
    assert!(swapped_runs(&rig).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_started_swap_to_a_harness_that_went_over_cap_holds_its_successor_until_the_reading_drops() {
    let (rig, _tmp) = host_with_turn_gate().await;
    rig.quota.set_reading(HarnessId::ClaudeCode, 0.1, 0.7);
    rig.quota.set_reading(HarnessId::Codex, 0.1, 0.7);
    let chat = worker(&rig, MANAGED_ITEM_OP, "launch-over-cap", Some("manager"), HarnessId::ClaudeCode).await;
    until("the source turn", || rig.runs.lock().unwrap().len() == 1).await;
    settle().await;
    let source = chat.clone();
    let (started, park) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(true)));
    let (seen, parked) = (started.clone(), park.clone());
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, chat| {
        if event != "worker_swap_started" || chat != source.as_str() { return false; }
        seen.store(true, Relaxed);
        parked.load(Relaxed)
    })));
    let args = json!({"chat": chat, "harness": "codex", "idempotencyKey": "over-cap"});
    assert_eq!(swap(&rig, args.clone()).await.unwrap()["status"], "scheduled");
    until("the durable start", || started.load(Relaxed)).await;

    // The target went over its cap after the start, which cannot be undone.
    rig.quota.set_reading(HarnessId::Codex, 0.9, 0.7);
    park.store(false, Relaxed);
    settle().await;
    settle().await;
    assert!(swapped_runs(&rig).is_empty(), "the successor's turn is held while the target is over its cap");
    assert_eq!(rig.runs.lock().unwrap().len(), 1);
    assert_eq!(children_of_manager(&rig).len(), 2, "one successor, queued once however often the swap retries");
    // The source stays blocked: a message queued on it is not run.
    rig.core.doc_host.queue_message(&chat, "queued while held", Vec::new()).unwrap();
    let source_doc = rig.core.doc_host.open(&chat).unwrap();
    rig.core.doc_host.drain_queue(&source_doc).await;
    assert!(run_position(&rig, "queued while held").is_none());
    assert_eq!(swap(&rig, args.clone()).await.unwrap()["status"], "scheduled");

    rig.quota.set_reading(HarnessId::Codex, 0.1, 0.7);
    until("the successor's turn once the reading drops", || !swapped_runs(&rig).is_empty()).await;
    until("the finished hand-off", || rig.core.workspace.handed_off_to(&chat).is_some()).await;
    settle().await;
    assert_eq!(swapped_runs(&rig).len(), 1, "the successor's turn started once");
    assert_eq!(children_of_manager(&rig).len(), 2);
    assert_eq!(replayed_swap(&rig, args).await["replayed"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_swap_to_a_harness_already_over_its_cap_is_refused_before_it_claims_the_slot() {
    let (rig, _tmp) = host(false).await;
    let chat = worker(&rig, MANAGED_ITEM_OP, "launch-refused", Some("manager"), HarnessId::ClaudeCode).await;
    until("the source turn", || rig.runs.lock().unwrap().len() == 1).await;
    settle().await;
    rig.quota.set_reading(HarnessId::Codex, 0.9, 0.7);
    let args = json!({"chat": chat, "harness": "codex", "idempotencyKey": "refused"});
    let refused = swap(&rig, args.clone()).await.unwrap_err();
    assert!(refused.contains("usage cap"), "{refused}");
    settle().await;
    assert_eq!(children_of_manager(&rig), vec![chat.clone()]);
    assert!(swapped_runs(&rig).is_empty());
    assert!(mast_engine::task_checkpoint::list(&rig.root.join("repo")).unwrap().is_empty());

    // Nothing was recorded, so the slot is still free once the target has room.
    rig.quota.set_reading(HarnessId::Codex, 0.1, 0.7);
    let reply = swap(&rig, json!({"chat": chat, "harness": "codex", "idempotencyKey": "after-refusal"})).await.unwrap();
    assert_eq!(reply["status"], "swapped");
    assert_eq!(swapped_runs(&rig).len(), 1);
}
