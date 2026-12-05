//! Work Outline launch (Milestone 3 stage 2) against a real offline engine
//! with the instruction-aware mock harness and temp git repositories:
//! - `CreateChatForWorkItem` creates one Chat, assignment, binding, revision,
//!   application, command, and Run, and the queued pin is the delivered one
//!   (acceptance 10, 16);
//! - a crash after EACH workflow step, then a retry, still yields exactly one
//!   of each (acceptance 16);
//! - a bound Chat with a pruned worktree, a moved root, a re-cloned repository,
//!   or a resume from another folder blocks launch AND resume with an
//!   actionable error and never falls back (acceptance 14);
//! - child Chats inherit assignment, binding, and revision (acceptance 19);
//!   harness-native subagents never become Chats (acceptance 20);
//! - bound Chats cannot be retargeted (SetChatCwd, CreateChatWorktree, a Run
//!   carrying another cwd) and skip branch auto-rename; unbound Chats keep
//!   today's behavior.

#![allow(clippy::cloned_ref_to_slice_refs)] // assert_eq! against one-element array literals
#![allow(clippy::disallowed_methods)] // spawn sites here are tests/build scripts (post-mortem P3)
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use mast_doc::{
    KIND_INSTRUCTION_REVISION_APPLICATIONS, KIND_INSTRUCTION_REVISIONS,
    KIND_WORK_ITEM_CHAT_ASSIGNMENTS, MessageRole, SessionCommandEntry, SessionCommandPayload,
    SessionCommandStatus,
};
use mast_engine::execution_scope::ExecutionScopeService;
use mast_engine::orchestrator_wakes::WAKE_WINDOW_MS;
use mast_engine::work_outline_launch::{LaunchStep, WorkItemLaunchService};
use mast_engine::{EngineCore, HarnessRegistry};
use mast_harness::mock::InstructionMockHarness;
use mast_proto::{
    CreateChatForWorkItemParams, CreateChatForWorkItemReply, ExecutionRepositoryIdentity,
    HarnessId, RunRequest, SandboxLevel, WorkItemLaunchState, WorkItemPrompt, WorkOutlineError,
    WorkOutlineErrorCode, WorktreeChoice, derive_id, roles,
};
use mast_rpc::{RpcClient, methods};
use serde_json::{Value, json};

const DEVICE: &str = "dev-a";
const SPACE: &str = "space-1";

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn git(dir: &Path, args: &[&str]) -> String {
    let output = mast_harness::git_command()
        .args([
            "-c",
            "user.name=Zeron Test",
            "-c",
            "user.email=test@zeron.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn init_repo(path: &Path, file: &str) {
    std::fs::create_dir_all(path).unwrap();
    git(path, &["init", "-q"]);
    std::fs::write(path.join(file), format!("{file}\n")).unwrap();
    git(path, &["add", "."]);
    git(path, &["commit", "-q", "-m", file]);
}

struct Rig {
    _tmp: tempfile::TempDir,
    core: EngineCore,
    mock: InstructionMockHarness,
    client: RpcClient,
    root: PathBuf,
    repo: PathBuf,
    item: String,
}

fn outline_error(text: String) -> WorkOutlineError {
    text.find("work-outline/")
        .and_then(|at| WorkOutlineError::from_wire_message(&text[at..]))
        .unwrap_or_else(|| panic!("not a work outline error: {text}"))
}

async fn rig() -> Rig {
    rig_with(InstructionMockHarness::default(), true).await
}

#[tokio::test(flavor = "multi_thread")]
async fn worker_worktree_is_opt_in_and_avoids_branch_collisions() {
    let rig = rig().await;
    rig.client.call(methods::MUTATE, json!({"op":"createChat", "chatId":"parent",
        "spaceId":SPACE, "deviceId":DEVICE})).await.unwrap();
    let mut off = params(&rig, "worker-off", "off");
    off.parent_chat_id = Some("parent".into());
    let reply = launch(&rig, &off).await.unwrap();
    assert_eq!(rig.core.workspace.chat(&reply.chat_id).unwrap().unwrap().cwd.as_deref(), Some(&*rig.repo.to_string_lossy()));
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({"op":"setWorkerAutomation",
        "spaceId":SPACE, "workerWorktrees":true, "operationId":"enable-worker-worktrees"})).await.unwrap();
    let configured = rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({"op":"createWorkItem", "spaceId":SPACE,
        "title":"Configured", "operationId":"configured-item"})).await.unwrap();
    let configured_id = configured["workItemId"].as_str().unwrap();
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({"op":"configureExecution",
        "scope":{"type":"workItem", "workItemId":configured_id},
        "configuration":{"executionRoot":rig.repo.to_string_lossy(), "bindings":[], "schema":1},
        "operationId":"configure-item"})).await.unwrap();
    let mut explicit = params(&rig, "worker-configured", "configured");
    explicit.work_item_id = configured_id.into();
    explicit.parent_chat_id = Some("parent".into());
    let existing = launch(&rig, &explicit).await.unwrap();
    assert_eq!(rig.core.workspace.chat(&existing.chat_id).unwrap().unwrap().cwd.as_deref(), Some(&*rig.repo.to_string_lossy()));
    assert!(!rig.repo.join(".worktrees/workspace/configured").exists());
    git(&rig.repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(&rig.repo, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
    git(&rig.repo, &["checkout", "-b", "local-work"]);
    git(&rig.repo, &["branch", "-D", "main"]);
    git(&rig.repo, &["branch", "launch-me"]);
    let occupied = rig.repo.join(".worktrees/workspace/launch-me-2");
    std::fs::create_dir_all(&occupied).unwrap();
    std::fs::write(occupied.join("keep"), "untouched").unwrap();
    let mut on = params(&rig, "worker-on", "on");
    on.parent_chat_id = Some("parent".into());
    let reply = launch(&rig, &on).await.unwrap();
    let path = rig.repo.join(".worktrees/workspace/launch-me-3");
    assert_eq!(rig.core.workspace.chat(&reply.chat_id).unwrap().unwrap().cwd.as_deref(), Some(&*path.to_string_lossy()));
    assert_eq!(git(&path, &["branch", "--show-current"]), "work/launch-me-3");
    assert_eq!(rig.core.workspace.chat(&reply.chat_id).unwrap().unwrap().branch.as_deref(), Some("work/launch-me-3"));
    assert!(matches!(rig.core.workspace.chat_execution_binding(&reply.chat_id).unwrap().resolved.source_scope,
        mast_proto::work_outline_execution::ExecutionSourceScope::WorkItem { ref work_item_id } if work_item_id == &rig.item));
    assert_eq!(git(&path, &["rev-parse", "HEAD"]), git(&rig.repo, &["rev-parse", "refs/remotes/origin/main"]));
    assert_eq!(std::fs::read_to_string(occupied.join("keep")).unwrap(), "untouched");
    assert_eq!(launch(&rig, &on).await.unwrap().chat_id, reply.chat_id);
    let snapshot = mast_doc::materialize_work_outline(SPACE, &rig.core.workspace.work_outline_inputs(SPACE));
    assert!(snapshot.execution_configurations.iter().any(|config| config.work_item_id.as_deref() == Some(&rig.item)
        && config.configuration.as_ref().is_some_and(|config| config.execution_root == path.to_string_lossy())));
    // Once an item has a setup, a later worker reuses it rather than creating another worktree.
    let mut again = params(&rig, "worker-again", "again");
    again.parent_chat_id = Some("parent".into());
    let reply = launch(&rig, &again).await.unwrap();
    assert_eq!(rig.core.workspace.chat(&reply.chat_id).unwrap().unwrap().cwd.as_deref(), Some(&*path.to_string_lossy()));
    assert!(!rig.repo.join(".worktrees/workspace/launch-me-4").exists());
    rig.core.shutdown().await;
}

/// A rig whose mock declares `mock`'s support; `instructions` adds one
/// Space-root instruction (so every item has effective instructions).
async fn rig_with(mock: InstructionMockHarness, instructions: bool) -> Rig {
    rig_with_extra(mock, instructions, None).await
}

async fn rig_with_extra(mock: InstructionMockHarness, instructions: bool, extra: Option<Arc<dyn mast_harness::Harness>>) -> Rig {
    rig_with_harnesses(mock, instructions, extra.into_iter().collect()).await
}

async fn rig_with_harnesses(mock: InstructionMockHarness, instructions: bool, extras: Vec<Arc<dyn mast_harness::Harness>>) -> Rig {
    crate::test_log();
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init_repo(&repo, "README");
    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("device-id"), DEVICE).unwrap();
    let harnesses = HarnessRegistry::new();
    harnesses.register(Arc::new(mock.clone()));
    for extra in extras {
        harnesses.register(extra);
    }
    let core = EngineCore::assemble(&data, Arc::new(harnesses), HarnessId::Mock, None)
        .expect("engine core assembles");
    let client = mast_rpc::memory_client(core.rpc_service());
    client
        .call(
            methods::MUTATE,
            json!({ "op": "createSpace", "spaceId": SPACE, "deviceId": DEVICE,
                    "path": repo.to_string_lossy() }),
        )
        .await
        .unwrap();
    client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "createWorkItem", "spaceId": SPACE, "title": "Launch me",
                    "operationId": "op-item" }),
        )
        .await
        .unwrap();
    if instructions {
        add_space_instruction(&client, "op-instruction").await;
    }
    Rig {
        _tmp: tmp,
        core,
        mock,
        client,
        root,
        repo,
        item: derive_id("op-item", roles::ITEM),
    }
}

async fn add_space_instruction(client: &RpcClient, op: &str) {
    client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "createWorkItemInstruction", "spaceId": SPACE,
                    "scope": { "type": "spaceRoot" }, "text": "Run the tests first.",
                    "operationId": op }),
        )
        .await
        .unwrap();
}

fn params(rig: &Rig, op: &str, prompt: &str) -> CreateChatForWorkItemParams {
    CreateChatForWorkItemParams {
        work_item_id: rig.item.clone(),
        initial_prompt: WorkItemPrompt {
            text: prompt.into(),
            attachments: Vec::new(),
        },
        config: Some(mast_proto::ChatConfig { approval_rules: false,
            harness: HarnessId::Mock,
            model: None,
            reasoning: None,
            model_options: Default::default(),
            sandbox: SandboxLevel::WorkspaceWrite,
            auto_approve: true,
        }),
        execution_override: None,
        worktree_choice: None,
        operation_id: op.into(),
        parent_chat_id: None,
        target_device_id: None,
        account_id: None,
        standing_role: None,
        launch_role: None,
    }
}

async fn launch(
    rig: &Rig,
    params: &CreateChatForWorkItemParams,
) -> Result<CreateChatForWorkItemReply, WorkOutlineError> {
    rig.client
        .call(
            methods::CREATE_CHAT_FOR_WORK_ITEM,
            serde_json::to_value(params).unwrap(),
        )
        .await
        .map(|value| serde_json::from_value(value).expect("launch reply decodes"))
        .map_err(|e| outline_error(e.to_string()))
}

#[tokio::test]
async fn missing_agent_is_rejected_before_creating_a_chat() {
    let rig = rig_with(InstructionMockHarness::default(), false).await;
    let mut request = params(&rig, "missing-agent", "Hello");
    request.config.as_mut().unwrap().harness = HarnessId::Codex;
    let error = launch(&rig, &request).await.unwrap_err();
    assert_eq!(error.message, "agent not installed: codex");
    assert!(rig.core.workspace.chat(&derive_id("missing-agent", roles::CHAT)).unwrap().is_none());
}

#[tokio::test]
async fn signed_out_claude_launch_reaches_transcript() {
    const ISOLATED: &str = "MAST_TEST_FIRST_RUN_CLAUDE_ISOLATED";
    if std::env::var_os(ISOLATED).is_none() {
        let profile = tempfile::Builder::new().prefix("mast-first-run-").tempdir().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "work_outline_launch::signed_out_claude_launch_reaches_transcript"])
            .env(ISOLATED, "1")
            .env("HOME", profile.path())
            .env("MAST_DATA_DIR", profile.path().join("data"))
            .env("CLAUDE_CONFIG_DIR", profile.path().join("claude"))
            .env("CODEX_HOME", profile.path().join("codex"))
            .env("TMPDIR", std::env::temp_dir())
            .env("MAST_NO_LOGIN_SHELL", "1")
            .output().unwrap();
        assert!(String::from_utf8_lossy(&output.stdout).contains("test result: ok. 1 passed;"), "child did not run exactly one test: {}", String::from_utf8_lossy(&output.stdout));
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }

    let tmp = tempfile::Builder::new().prefix("mast-first-run-").tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init_repo(&repo, "README");
    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("device-id"), DEVICE).unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../harness/tests/fixtures/fake-claude.sh");
    let harness = mast_harness::ClaudeHarness::new().with_executable(fixture).with_account_home(root.join("claude"));
    let harnesses = HarnessRegistry::new();
    harnesses.register(Arc::new(harness));
    let core = EngineCore::assemble(&data, Arc::new(harnesses), HarnessId::ClaudeCode, None).unwrap();
    let client = mast_rpc::memory_client(core.rpc_service());
    client.call(methods::MUTATE, json!({"op":"createSpace", "spaceId":SPACE, "deviceId":DEVICE, "path":repo})).await.unwrap();
    client.call(methods::WORK_OUTLINE_MUTATE, json!({"op":"createWorkItem", "spaceId":SPACE, "title":"First launch", "operationId":"first-item"})).await.unwrap();
    let request = CreateChatForWorkItemParams {
        work_item_id: derive_id("first-item", roles::ITEM),
        initial_prompt: WorkItemPrompt { text: "scenario:signed-out".into(), attachments: Vec::new() },
        config: Some(mast_proto::ChatConfig { approval_rules: false, harness: HarnessId::ClaudeCode, model: None, reasoning: None, model_options: Default::default(), sandbox: SandboxLevel::WorkspaceWrite, auto_approve: true }),
        execution_override: None, worktree_choice: None, operation_id: "first-launch".into(), parent_chat_id: None, target_device_id: None, account_id: None, standing_role: None, launch_role: None,
    };
    let reply: CreateChatForWorkItemReply = serde_json::from_value(client.call(methods::CREATE_CHAT_FOR_WORK_ITEM, serde_json::to_value(request).unwrap()).await.unwrap()).unwrap();
    wait_for(|| core.doc_host.open(&reply.chat_id).ok().and_then(|handle| handle.doc().read_entries().ok()).is_some_and(|entries| entries.iter().any(|entry| entry.parts.iter().any(|part| matches!(part, mast_doc::MessagePart::Error { message, .. } if message == "Authentication failed — sign in to Claude again.")))), "Claude authentication error in transcript").await;
    core.shutdown().await;
}

#[tokio::test]
async fn codex_only_launch_spawns_selected_executable() {
    const ISOLATED: &str = "MAST_TEST_FIRST_RUN_CODEX_ISOLATED";
    if std::env::var_os(ISOLATED).is_none() {
        let profile = tempfile::Builder::new().prefix("mast-first-run-").tempdir().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "work_outline_launch::codex_only_launch_spawns_selected_executable"])
            .env(ISOLATED, "1")
            .env("HOME", profile.path())
            .env("MAST_DATA_DIR", profile.path().join("data"))
            .env("CLAUDE_CONFIG_DIR", profile.path().join("claude"))
            .env("CODEX_HOME", profile.path().join("codex"))
            .env("TMPDIR", std::env::temp_dir())
            .env("MAST_NO_LOGIN_SHELL", "1")
            .output().unwrap();
        assert!(String::from_utf8_lossy(&output.stdout).contains("test result: ok. 1 passed;"), "child did not run exactly one test: {}", String::from_utf8_lossy(&output.stdout));
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }
    let tmp = tempfile::Builder::new().prefix("mast-first-run-").tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init_repo(&repo, "README");
    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("device-id"), DEVICE).unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../harness/tests/fixtures/fake-codex.sh");
    let harness = mast_harness::CodexHarness::new().with_executable(fixture).with_account_home(root.join("codex"));
    let harnesses = HarnessRegistry::new();
    harnesses.register(Arc::new(harness));
    let core = EngineCore::assemble(&data, Arc::new(harnesses), HarnessId::Codex, None).unwrap();
    let client = mast_rpc::memory_client(core.rpc_service());
    client.call(methods::MUTATE, json!({"op":"createSpace", "spaceId":SPACE, "deviceId":DEVICE, "path":repo})).await.unwrap();
    client.call(methods::WORK_OUTLINE_MUTATE, json!({"op":"createWorkItem", "spaceId":SPACE, "title":"First launch", "operationId":"first-item"})).await.unwrap();
    let request = CreateChatForWorkItemParams {
        work_item_id: derive_id("first-item", roles::ITEM),
        initial_prompt: WorkItemPrompt { text: "scenario:publication".into(), attachments: Vec::new() },
        config: Some(mast_proto::ChatConfig { approval_rules: false, harness: HarnessId::Codex, model: None, reasoning: None, model_options: Default::default(), sandbox: SandboxLevel::WorkspaceWrite, auto_approve: true }),
        execution_override: None, worktree_choice: None, operation_id: "first-launch".into(), parent_chat_id: None, target_device_id: None, account_id: None, standing_role: None, launch_role: None,
    };
    let reply: CreateChatForWorkItemReply = serde_json::from_value(client.call(methods::CREATE_CHAT_FOR_WORK_ITEM, serde_json::to_value(request).unwrap()).await.unwrap()).unwrap();
    wait_for(|| core.doc_host.open(&reply.chat_id).ok().and_then(|handle| handle.doc().read_entries().ok()).is_some_and(|entries| entries.iter().any(|entry| entry.parts.iter().any(|part| matches!(part, mast_doc::MessagePart::Text { text, .. } if text.contains("Publication turn completed"))))), "fake Codex response in transcript").await;
    core.shutdown().await;
}

async fn continue_chat(rig: &Rig, chat: &str, op: &str, prompt: &str) -> Result<Value, String> {
    rig.client
        .call(
            methods::CONTINUE_CHAT_FOR_WORK_ITEM,
            json!({ "chatId": chat, "prompt": { "text": prompt }, "operationId": op }),
        )
        .await
        .map_err(|e| e.to_string())
}

async fn describe(rig: &Rig, path: &Path) -> ExecutionRepositoryIdentity {
    let value = rig
        .client
        .call(
            methods::DESCRIBE_EXECUTION_REPOSITORY,
            json!({ "path": path.to_string_lossy() }),
        )
        .await
        .expect("describe");
    serde_json::from_value(value).unwrap()
}

fn service(rig: &Rig) -> WorkItemLaunchService {
    WorkItemLaunchService::new(
        rig.core.workspace.clone(),
        rig.core.doc_host.clone(),
        rig.core.sessions.clone(),
        ExecutionScopeService::new(rig.core.workspace.clone(), rig.core.repos.clone()),
    )
}

async fn wait_for(mut predicate: impl FnMut() -> bool, what: &str) {
    // Only a failure bound: every caller waits on a condition, never a duration. It is
    // wide because a loaded run starves background tasks (the hand-off watcher retries on
    // a one-second tick) for well over the 15 s that once sufficed, and 60 s still timed
    // out on a loaded desktop (friction C22). MAST_TEST_WAIT_SCALE (a whole number,
    // default 1) multiplies the 120 s for slower machines.
    let scale = std::env::var("MAST_TEST_WAIT_SCALE").ok().and_then(|v| v.parse::<u64>().ok()).filter(|n| *n > 0).unwrap_or(1);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120 * scale);
    while !predicate() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A turn is in flight before the harness has received the prompt. Wait for
/// the mock itself before injecting usage or releasing a held turn.
async fn wait_for_prompt(rig: &Rig, text: &str, what: &str) {
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains(text)), what).await;
}

/// Turns whose prompt starts with `prefix` (auto-titling runs use other
/// prompts on the same mock).
fn turns_with(rig: &Rig, prefix: &str) -> Vec<mast_harness::mock::RecordedInstructionTurn> {
    rig.mock
        .turns()
        .into_iter()
        .filter(|t| t.prompt.starts_with(prefix))
        .collect()
}

fn run_cwd(rig: &Rig, turn: &mast_harness::mock::RecordedInstructionTurn) -> String {
    rig.mock.runs()[turn.run_index].cwd.clone()
}

async fn settle(rig: &Rig, chat: &str) {
    wait_for(
        || !rig.core.sessions.turn_in_flight(chat),
        "the turn to settle",
    )
    .await;
}

fn commands(rig: &Rig, chat: &str) -> Vec<SessionCommandEntry> {
    rig.core
        .doc_host
        .open(chat)
        .unwrap()
        .doc()
        .read_commands()
        .unwrap()
}

fn user_messages(rig: &Rig, chat: &str) -> usize {
    rig.core
        .doc_host
        .open(chat)
        .unwrap()
        .doc()
        .read_entries()
        .unwrap()
        .iter()
        .filter(|e| e.role == MessageRole::User)
        .count()
}

async fn wait_command(rig: &Rig, chat: &str, id: &str) -> SessionCommandEntry {
    wait_for(
        || {
            commands(rig, chat)
                .iter()
                .any(|c| c.id == id && c.status != SessionCommandStatus::Pending)
        },
        "the command to resolve",
    )
    .await;
    commands(rig, chat)
        .into_iter()
        .find(|c| c.id == id)
        .unwrap()
}

fn row_field(rig: &Rig, kind: &str, id: &str, field: &str) -> Option<Value> {
    rig.core
        .workspace
        .registry_row(kind, id)
        .filter(|row| !row.deleted)
        .and_then(|row| row.fields.get(field).cloned())
}

fn applications_of(rig: &Rig, chat: &str) -> Vec<mast_doc::RegistryRow> {
    rig.core
        .workspace
        .work_outline_inputs(SPACE)
        .applications
        .into_iter()
        .filter(|row| row.fields.get("chatId").and_then(Value::as_str) == Some(chat))
        .collect()
}

fn run_request(prompt: &str, cwd: &str) -> RunRequest {
    RunRequest {
        origin: Default::default(),
        scheduled_task: None, scheduled_notion_writes: None, approval_rules: false,
        prompt: prompt.into(),
        harness: Some(HarnessId::Mock),
        model: None,
        reasoning: None,
        model_options: Default::default(),
        cwd: cwd.into(),
        sandbox: SandboxLevel::WorkspaceWrite,
        auto_approve: true,
        attachments: Vec::new(),
        worktree: None,
        resume: None,
        fork_from: None,
        instructions: None,
    }
}

/// Queue a plain Run the way any device (or the Mast MCP `send`) does.
fn queue_run(rig: &Rig, chat: &str, prompt: &str, cwd: &str) -> String {
    rig.core
        .doc_host
        .queue_command(
            chat,
            SessionCommandPayload::Run {
                request: run_request(prompt, cwd),
                message_id: format!("msg-{prompt}"),
            },
        )
        .expect("queue run")
}

fn assert_rejected_with(entry: &SessionCommandEntry, code: &str) {
    assert_eq!(entry.status, SessionCommandStatus::Rejected, "{entry:?}");
    let resolution = entry.resolution.clone().unwrap_or_default();
    assert!(
        resolution.contains(&format!("execution-scope:{code}")),
        "expected {code}: {resolution}"
    );
}

// ---------------------------------------------------------------------------
// Acceptance 10 + 16: one of everything, pinned revision delivered
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn launch_creates_each_record_once_and_delivers_the_pinned_revision() {
    let rig = rig().await;
    let p = params(&rig, "op-launch", "launch one");
    let reply = launch(&rig, &p).await.expect("launch");
    assert_eq!(reply.chat_id, derive_id("op-launch", roles::CHAT));
    assert_eq!(reply.message_id, derive_id("op-launch", roles::MESSAGE));
    assert_eq!(reply.command_id, derive_id("op-launch", roles::COMMAND));
    assert_eq!(
        reply.revision_id.as_deref(),
        Some(&*derive_id("op-launch", roles::REVISION))
    );
    assert_eq!(
        reply.application_id.as_deref(),
        Some(&*derive_id("op-launch", roles::APPLICATION))
    );
    assert_eq!(reply.execution_root, rig.repo.to_string_lossy());
    let chat = reply.chat_id.clone();

    wait_for(
        || turns_with(&rig, "launch one").len() == 1,
        "the first turn",
    )
    .await;
    settle(&rig, &chat).await;
    let turn = &turns_with(&rig, "launch one")[0];
    // Acceptance 10: the revision captured at queue time is the delivered one.
    assert_eq!(turn.revision_id.as_deref(), reply.revision_id.as_deref());
    assert_eq!(run_cwd(&rig, turn), rig.repo.to_string_lossy());

    // Records.
    let row = rig.core.workspace.chat(&chat).unwrap().expect("chat row");
    assert_eq!(row.space_id.as_deref(), Some(SPACE));
    assert_eq!(row.cwd.as_deref(), Some(&*rig.repo.to_string_lossy()));
    assert_eq!(
        row_field(&rig, KIND_WORK_ITEM_CHAT_ASSIGNMENTS, &chat, "workItemId"),
        Some(json!(rig.item))
    );
    let binding = rig
        .core
        .workspace
        .chat_execution_binding(&chat)
        .expect("binding");
    assert_eq!(binding.operation_id.as_deref(), Some("op-launch"));
    assert_eq!(
        binding.resolved.configuration.execution_root,
        rig.repo.to_string_lossy()
    );
    assert!(
        rig.core
            .workspace
            .registry_row(
                KIND_INSTRUCTION_REVISIONS,
                reply.revision_id.as_deref().unwrap()
            )
            .is_some()
    );
    let applications = applications_of(&rig, &chat);
    assert_eq!(applications.len(), 1);
    assert_eq!(applications[0].fields["reason"], json!("launch"));
    assert_eq!(
        applications[0].fields["turnBoundary"],
        json!({ "messageId": reply.message_id })
    );
    let cmds = commands(&rig, &chat);
    assert_eq!(cmds.len(), 1);
    assert_eq!(cmds[0].id, reply.command_id);
    assert!(matches!(
        &cmds[0].payload,
        SessionCommandPayload::RunWithInstructions { instructions, .. }
            if Some(&instructions.revision_id) == reply.revision_id.as_ref()
    ));
    assert_eq!(user_messages(&rig, &chat), 1);

    // Replay: same reply, nothing new.
    let again = launch(&rig, &p).await.expect("replay");
    assert_eq!(again.chat_id, reply.chat_id);
    assert_eq!(again.revision_id, reply.revision_id);
    assert_eq!(again.state, WorkItemLaunchState::Started);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(turns_with(&rig, "launch one").len(), 1);
    assert_eq!(commands(&rig, &chat).len(), 1);
    assert_eq!(applications_of(&rig, &chat).len(), 1);

    // Same operation id, other inputs.
    let other = launch(&rig, &params(&rig, "op-launch", "launch other"))
        .await
        .expect_err("conflict");
    assert_eq!(other.code, WorkOutlineErrorCode::OperationConflict);

    // Continue: derived ids, retry-safe, pinned to the selected revision.
    let first = continue_chat(&rig, &chat, "op-continue", "launch next")
        .await
        .expect("continue");
    assert_eq!(
        first["messageId"],
        json!(derive_id("op-continue", roles::MESSAGE))
    );
    wait_for(
        || turns_with(&rig, "launch next").len() == 1,
        "the second turn",
    )
    .await;
    settle(&rig, &chat).await;
    let replay = continue_chat(&rig, &chat, "op-continue", "launch next")
        .await
        .expect("continue replay");
    assert_eq!(replay["commandId"], first["commandId"]);
    let conflict = continue_chat(&rig, &chat, "op-continue", "launch different")
        .await
        .expect_err("continue conflict");
    assert!(conflict.contains("operationConflict"), "{conflict}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let next = turns_with(&rig, "launch next");
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].revision_id.as_deref(), reply.revision_id.as_deref());
    assert_eq!(commands(&rig, &chat).len(), 2);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn crash_after_each_step_then_retry_yields_exactly_one_of_each() {
    let rig = rig().await;
    let launcher = service(&rig);
    let steps = [
        LaunchStep::Validated,
        LaunchStep::ChatCreated,
        LaunchStep::Assigned,
        LaunchStep::BindingCaptured,
        LaunchStep::RevisionCreated,
        LaunchStep::RevisionApplied,
        LaunchStep::TurnQueued,
    ];
    for (index, step) in steps.iter().enumerate() {
        let op = format!("op-crash-{index}");
        let prompt = format!("launch crash {index}");
        let p = params(&rig, &op, &prompt);
        launcher.inject_fault(Some(*step));
        let failed = launcher.create_chat_for_work_item(&p).await;
        assert!(failed.is_err(), "{step:?} must fail");
        let reply = launcher
            .create_chat_for_work_item(&p)
            .await
            .unwrap_or_else(|e| panic!("retry after {step:?}: {e}"));
        let chat = reply.chat_id.clone();
        wait_for(|| turns_with(&rig, &prompt).len() == 1, "the launched turn").await;
        settle(&rig, &chat).await;
        // A third call (another retry) changes nothing either.
        launcher.create_chat_for_work_item(&p).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert_eq!(turns_with(&rig, &prompt).len(), 1, "one Run after {step:?}");
        assert_eq!(commands(&rig, &chat).len(), 1, "one command after {step:?}");
        assert_eq!(user_messages(&rig, &chat), 1, "one message after {step:?}");
        assert_eq!(applications_of(&rig, &chat).len(), 1);
        let inputs = rig.core.workspace.work_outline_inputs(SPACE);
        assert_eq!(
            inputs.chats.iter().filter(|c| c.id == chat).count(),
            1,
            "one chat after {step:?}"
        );
        assert_eq!(
            inputs
                .chat_execution_bindings
                .iter()
                .filter(|row| row.id == chat)
                .count(),
            1
        );
        assert_eq!(
            row_field(&rig, KIND_WORK_ITEM_CHAT_ASSIGNMENTS, &chat, "workItemId"),
            Some(json!(rig.item))
        );
        assert_eq!(
            turns_with(&rig, &prompt)[0].revision_id.as_deref(),
            reply.revision_id.as_deref()
        );
    }
    // Totals: one per launch.
    let inputs = rig.core.workspace.work_outline_inputs(SPACE);
    assert_eq!(inputs.applications.len(), steps.len());
    assert_eq!(inputs.chat_execution_bindings.len(), steps.len());
    assert_eq!(
        inputs.assignments.iter().filter(|row| !row.deleted).count(),
        steps.len()
    );
    assert!(
        rig.core
            .workspace
            .registry_row(
                KIND_INSTRUCTION_REVISION_APPLICATIONS,
                &derive_id("op-crash-0", roles::APPLICATION)
            )
            .is_some()
    );
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// Acceptance 14: strict validation, no fallback
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn pruned_worktree_blocks_launch_and_resume() {
    let rig = rig().await;
    let mut p = params(&rig, "op-prune", "launch prune");
    p.worktree_choice = Some(WorktreeChoice::CreateNew {
        name: "prune me".into(),
    });
    let reply = launch(&rig, &p).await.expect("launch into a new worktree");
    let worktree = rig.repo.join(".worktrees/workspace/prune-me");
    assert_eq!(reply.execution_root, worktree.to_string_lossy());
    let chat = reply.chat_id.clone();
    wait_for(
        || turns_with(&rig, "launch prune").len() == 1,
        "the first turn",
    )
    .await;
    settle(&rig, &chat).await;
    assert_eq!(
        run_cwd(&rig, &turns_with(&rig, "launch prune")[0]),
        worktree.to_string_lossy()
    );
    // A retry reuses the worktree this operation created.
    launch(&rig, &p).await.expect("retry reuses the worktree");
    let identity = describe(&rig, &worktree).await;

    std::fs::remove_dir_all(&worktree).unwrap();

    // Resume through the work-item path: blocked up front.
    let error = continue_chat(&rig, &chat, "op-prune-next", "launch prune next")
        .await
        .expect_err("pruned worktree blocks continue");
    assert!(error.contains("execution-scope:worktreePruned"), "{error}");
    // Resume through a plain Run (any device, MCP send): rejected at drain,
    // no user message, no Run, no fallback.
    let id = queue_run(&rig, &chat, "launch prune raw", &rig.repo.to_string_lossy());
    assert_rejected_with(&wait_command(&rig, &chat, &id).await, "worktreePruned");
    assert_eq!(user_messages(&rig, &chat), 1);
    assert!(turns_with(&rig, "launch prune raw").is_empty());

    // A new launch selecting the pruned worktree is blocked before any write.
    let mut q = params(&rig, "op-prune-2", "launch prune two");
    q.worktree_choice = Some(WorktreeChoice::UseExisting {
        worktree_id: identity.checkout_id.clone(),
        worktree_path: worktree.to_string_lossy().into_owned(),
    });
    let error = launch(&rig, &q).await.expect_err("blocked");
    assert!(
        error.message.contains("execution-scope:worktreePruned"),
        "{error:?}"
    );
    assert!(
        rig.core
            .workspace
            .chat(&derive_id("op-prune-2", roles::CHAT))
            .unwrap()
            .is_none()
    );
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn moved_root_blocks_resume_and_never_falls_back() {
    let rig = rig().await;
    let reply = launch(&rig, &params(&rig, "op-move", "launch move"))
        .await
        .expect("launch");
    let chat = reply.chat_id.clone();
    wait_for(
        || turns_with(&rig, "launch move").len() == 1,
        "the first turn",
    )
    .await;
    settle(&rig, &chat).await;
    std::fs::rename(&rig.repo, rig.root.join("repo-moved")).unwrap();

    let error = continue_chat(&rig, &chat, "op-move-next", "launch move next")
        .await
        .expect_err("moved root blocks continue");
    assert!(error.contains("execution-scope:rootMissing"), "{error}");
    let id = queue_run(&rig, &chat, "launch move raw", "/tmp");
    assert_rejected_with(&wait_command(&rig, &chat, &id).await, "rootMissing");
    assert!(turns_with(&rig, "launch move raw").is_empty());
    // The Chat is never retargeted.
    let row = rig.core.workspace.chat(&chat).unwrap().unwrap();
    assert_eq!(row.cwd.as_deref(), Some(&*rig.repo.to_string_lossy()));

    // A fresh launch is blocked too, before any Chat exists.
    let error = launch(&rig, &params(&rig, "op-move-2", "launch move two"))
        .await
        .expect_err("blocked");
    assert!(
        error.message.contains("execution-scope:rootMissing"),
        "{error:?}"
    );
    assert!(
        rig.core
            .workspace
            .chat(&derive_id("op-move-2", roles::CHAT))
            .unwrap()
            .is_none()
    );
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn recloned_repository_fingerprint_mismatch_blocks_launch_and_resume() {
    let rig = rig().await;
    let other = rig.root.join("other");
    init_repo(&other, "first");
    let identity = describe(&rig, &other).await;
    let mut p = params(&rig, "op-clone", "launch clone");
    p.execution_override = Some(
        serde_json::from_value(json!({
            "configuration": {
                "executionRoot": other.to_string_lossy(),
                "bindings": [{
                    "repoId": identity.repo_id, "repoFingerprint": identity.repo_fingerprint,
                    "repoPath": identity.repo_path, "member": true, "primary": true,
                }],
                "schema": 1,
            }
        }))
        .unwrap(),
    );
    let reply = launch(&rig, &p).await.expect("launch with override");
    let chat = reply.chat_id.clone();
    wait_for(
        || turns_with(&rig, "launch clone").len() == 1,
        "the first turn",
    )
    .await;
    settle(&rig, &chat).await;
    // A turn start snapshots the checkout in the background, writing objects
    // into its `.git`, so let that finish before deleting the repository.
    let root = std::fs::canonicalize(&other).unwrap();
    wait_for(
        || rig.core.diff_sync.turn_snapshot(&chat, &root).is_some(),
        "the turn-start snapshot",
    )
    .await;

    std::fs::remove_dir_all(&other).unwrap();
    init_repo(&other, "second-history");

    let error = continue_chat(&rig, &chat, "op-clone-next", "launch clone next")
        .await
        .expect_err("re-cloned repository blocks continue");
    assert!(
        error.contains("execution-scope:repositoryIdentityMismatch"),
        "{error}"
    );
    let id = queue_run(&rig, &chat, "launch clone raw", &other.to_string_lossy());
    assert_rejected_with(
        &wait_command(&rig, &chat, &id).await,
        "repositoryIdentityMismatch",
    );
    assert!(turns_with(&rig, "launch clone raw").is_empty());

    let mut q = p.clone();
    q.operation_id = "op-clone-2".into();
    let error = launch(&rig, &q).await.expect_err("blocked");
    assert!(
        error
            .message
            .contains("execution-scope:repositoryIdentityMismatch"),
        "{error:?}"
    );
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn bound_resume_from_another_folder_is_an_error_not_a_fresh_session() {
    let rig = rig().await;
    let launcher = service(&rig);
    let p = params(&rig, "op-resume", "launch resume");
    // Everything but the Turn exists.
    launcher.inject_fault(Some(LaunchStep::RevisionApplied));
    assert!(launcher.create_chat_for_work_item(&p).await.is_err());
    let chat = derive_id("op-resume", roles::CHAT);
    // The Chat's stored native session ran somewhere else.
    rig.core
        .workspace
        .set_chat_harness_session(&chat, "native-elsewhere", "/somewhere/else");
    let reply = launcher
        .create_chat_for_work_item(&p)
        .await
        .expect("queued");
    let entry = wait_command(&rig, &chat, &reply.command_id).await;
    assert_rejected_with(&entry, "resumeRootMismatch");
    assert!(turns_with(&rig, "launch resume").is_empty());
    assert_eq!(user_messages(&rig, &chat), 0);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn offline_owner_blocks_a_fresh_launch() {
    let rig = rig().await;
    let remote_repo = rig.root.join("remote");
    init_repo(&remote_repo, "r");
    rig.client
        .call(
            methods::MUTATE,
            json!({ "op": "createSpace", "spaceId": "space-remote", "deviceId": "dev-b",
                    "path": remote_repo.to_string_lossy() }),
        )
        .await
        .unwrap();
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "createWorkItem", "spaceId": "space-remote", "title": "Remote",
                    "operationId": "op-remote-item" }),
        )
        .await
        .unwrap();
    let mut p = params(&rig, "op-remote", "launch remote");
    p.work_item_id = derive_id("op-remote-item", roles::ITEM);
    let error = launch(&rig, &p).await.expect_err("offline owner");
    assert!(
        error.message.contains("execution-scope:deviceOffline"),
        "{error:?}"
    );
    assert!(
        rig.core
            .workspace
            .chat(&derive_id("op-remote", roles::CHAT))
            .unwrap()
            .is_none()
    );
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// Retargeting, branch rename, unbound behavior
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn bound_chats_cannot_be_retargeted() {
    let rig = rig().await;
    let reply = launch(&rig, &params(&rig, "op-pin", "launch pin"))
        .await
        .expect("launch");
    let chat = reply.chat_id.clone();
    wait_for(
        || turns_with(&rig, "launch pin").len() == 1,
        "the first turn",
    )
    .await;
    settle(&rig, &chat).await;
    let elsewhere = rig.root.join("elsewhere");
    init_repo(&elsewhere, "e");

    let error = rig
        .client
        .call(
            methods::MUTATE,
            json!({ "op": "setChatCwd", "chatId": chat, "cwd": elsewhere.to_string_lossy() }),
        )
        .await
        .expect_err("SetChatCwd refuses");
    assert!(
        error
            .to_string()
            .contains("execution-scope:boundChatRetarget"),
        "{error}"
    );
    // Setting the root itself is harmless.
    rig.client
        .call(
            methods::MUTATE,
            json!({ "op": "setChatCwd", "chatId": chat, "cwd": rig.repo.to_string_lossy() }),
        )
        .await
        .expect("same root is allowed");
    let error = rig
        .client
        .call(
            methods::CREATE_CHAT_WORKTREE,
            json!({ "chatId": chat, "repoPath": rig.repo.to_string_lossy(), "name": "nope" }),
        )
        .await
        .expect_err("CreateChatWorktree refuses");
    assert!(
        error
            .to_string()
            .contains("execution-scope:boundChatRetarget"),
        "{error}"
    );
    assert!(!rig.repo.join(".worktrees/workspace/nope").exists());
    // A createChat replay with another cwd never moves an existing Chat.
    rig.client
        .call(
            methods::MUTATE,
            json!({ "op": "createChat", "chatId": chat, "spaceId": SPACE, "deviceId": DEVICE,
                    "cwd": elsewhere.to_string_lossy() }),
        )
        .await
        .unwrap();
    // The Mast MCP `send` shape: a Run built from another cwd still runs in
    // the bound root.
    let id = queue_run(&rig, &chat, "launch pin mcp", &elsewhere.to_string_lossy());
    let entry = wait_command(&rig, &chat, &id).await;
    assert_eq!(entry.status, SessionCommandStatus::Applied, "{entry:?}");
    wait_for(
        || turns_with(&rig, "launch pin mcp").len() == 1,
        "the MCP turn",
    )
    .await;
    assert_eq!(
        run_cwd(&rig, &turns_with(&rig, "launch pin mcp")[0]),
        rig.repo.to_string_lossy()
    );
    let row = rig.core.workspace.chat(&chat).unwrap().unwrap();
    assert_eq!(row.cwd.as_deref(), Some(&*rig.repo.to_string_lossy()));
    // A Run carrying a worktree directive is refused.
    let mut request = run_request("launch pin worktree", &rig.repo.to_string_lossy());
    request.worktree = Some(mast_proto::WorktreeSpec {
        repo_path: rig.repo.to_string_lossy().into_owned(),
        base: "main".into(),
        space_id: None,
    });
    let id = rig
        .core
        .doc_host
        .queue_command(
            &chat,
            SessionCommandPayload::Run {
                request,
                message_id: "msg-worktree".into(),
            },
        )
        .unwrap();
    assert_rejected_with(&wait_command(&rig, &chat, &id).await, "boundChatRetarget");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn branch_auto_rename_is_skipped_for_bound_chats() {
    let rig = rig().await;
    let repos = mast_engine::repos::Repos::with_worktrees_root(
        &rig.root.join("data"),
        DEVICE,
        rig.repo.join(".worktrees"),
    );
    let worktree = repos.create_worktree(&rig.repo, "main").await.expect("wt");
    assert!(worktree.branch.starts_with("mast/"));
    let wt_path = std::fs::canonicalize(&worktree.path).unwrap();
    let identity = describe(&rig, &wt_path).await;
    let mut p = params(&rig, "op-title", "launch title [hold]");
    p.worktree_choice = Some(WorktreeChoice::UseExisting {
        worktree_id: identity.checkout_id,
        worktree_path: wt_path.to_string_lossy().into_owned(),
    });
    let reply = launch(&rig, &p).await.expect("launch");
    let chat = reply.chat_id.clone();
    wait_for(
        || turns_with(&rig, "launch title").len() == 1,
        "the held turn",
    )
    .await;
    rig.core
        .workspace
        .set_chat_branch(&chat, &worktree.branch)
        .unwrap();
    rig.mock.release();
    wait_for(
        || {
            rig.core
                .workspace
                .chat(&chat)
                .ok()
                .flatten()
                .is_some_and(|c| c.title.as_deref().is_some_and(|t| !t.is_empty()))
        },
        "the auto title",
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let row = rig.core.workspace.chat(&chat).unwrap().unwrap();
    assert_eq!(row.branch.as_deref(), Some(worktree.branch.as_str()));
    assert_eq!(
        git(&wt_path, &["branch", "--show-current"]),
        worktree.branch
    );
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn unbound_chats_keep_todays_cwd_behavior() {
    let rig = rig().await;
    let elsewhere = rig.root.join("elsewhere");
    init_repo(&elsewhere, "e");
    rig.client
        .call(
            methods::MUTATE,
            json!({ "op": "createChat", "chatId": "plain", "spaceId": SPACE, "deviceId": DEVICE }),
        )
        .await
        .unwrap();
    rig.client
        .call(
            methods::MUTATE,
            json!({ "op": "setChatCwd", "chatId": "plain", "cwd": elsewhere.to_string_lossy() }),
        )
        .await
        .expect("unbound chats retarget freely");
    let id = queue_run(&rig, "plain", "plain run", &elsewhere.to_string_lossy());
    let entry = wait_command(&rig, "plain", &id).await;
    assert_eq!(entry.status, SessionCommandStatus::Applied, "{entry:?}");
    wait_for(
        || turns_with(&rig, "plain run").len() == 1,
        "the plain turn",
    )
    .await;
    assert_eq!(
        run_cwd(&rig, &turns_with(&rig, "plain run")[0]),
        elsewhere.to_string_lossy()
    );
    // Removing automatic ownership restores the unassociated boundary.
    assert!(rig.core.workspace.chat_assigned_work_item("plain", SPACE).is_some());
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({
        "op":"removeChatFromWorkItem", "chatId":"plain", "operationId":"remove-plain-item"
    })).await.unwrap();
    let error = continue_chat(&rig, "plain", "op-plain", "plain next")
        .await
        .expect_err("not a work-item chat");
    assert!(error.contains("work-outline/invalid"), "{error}");
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// Acceptance 19 (child Chats) and 20 (subagents)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn child_chats_inherit_assignment_binding_and_revision() {
    let rig = rig().await;
    let reply = launch(&rig, &params(&rig, "op-parent", "launch parent"))
        .await
        .expect("launch");
    let parent = reply.chat_id.clone();
    rig.client
        .call(
            methods::MUTATE,
            json!({ "op": "createChat", "chatId": "child-1", "spaceId": SPACE,
                    "deviceId": DEVICE, "parentChatId": parent }),
        )
        .await
        .unwrap();
    let child = rig.core.workspace.chat("child-1").unwrap().unwrap();
    assert_eq!(child.parent_chat_id.as_deref(), Some(parent.as_str()));
    assert_eq!(child.cwd.as_deref(), Some(&*rig.repo.to_string_lossy()));
    assert_eq!(
        row_field(
            &rig,
            KIND_WORK_ITEM_CHAT_ASSIGNMENTS,
            "child-1",
            "workItemId"
        ),
        Some(json!(rig.item))
    );
    let binding = rig
        .core
        .workspace
        .chat_execution_binding("child-1")
        .expect("inherited binding");
    assert_eq!(
        binding.resolved,
        rig.core
            .workspace
            .chat_execution_binding(&parent)
            .unwrap()
            .resolved
    );
    let applications = applications_of(&rig, "child-1");
    assert_eq!(applications.len(), 1);
    assert_eq!(applications[0].fields["reason"], json!("forkInherit"));
    assert_eq!(
        applications[0].fields["revisionId"],
        json!(reply.revision_id)
    );
    assert_eq!(
        rig.core
            .workspace
            .selected_instruction_revision("child-1")
            .map(|pin| pin.revision_id),
        reply.revision_id.clone()
    );
    // A retried create is a no-op.
    rig.client
        .call(
            methods::MUTATE,
            json!({ "op": "createChat", "chatId": "child-1", "spaceId": SPACE,
                    "deviceId": DEVICE, "parentChatId": parent }),
        )
        .await
        .unwrap();
    assert_eq!(applications_of(&rig, "child-1").len(), 1);

    // A child explicitly created in another folder keeps the assignment and
    // revision but not the binding.
    let elsewhere = rig.root.join("elsewhere");
    init_repo(&elsewhere, "e");
    rig.client
        .call(
            methods::MUTATE,
            json!({ "op": "createChat", "chatId": "child-2", "spaceId": SPACE,
                    "deviceId": DEVICE, "parentChatId": parent,
                    "cwd": elsewhere.to_string_lossy() }),
        )
        .await
        .unwrap();
    assert!(
        rig.core
            .workspace
            .chat_execution_binding("child-2")
            .is_none()
    );
    assert_eq!(
        row_field(
            &rig,
            KIND_WORK_ITEM_CHAT_ASSIGNMENTS,
            "child-2",
            "workItemId"
        ),
        Some(json!(rig.item))
    );
    assert_eq!(applications_of(&rig, "child-2").len(), 1);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn harness_native_subagents_are_not_promoted_to_chats() {
    let rig = rig().await;
    let before = rig.core.workspace.read_chats().unwrap().len();
    let reply = launch(&rig, &params(&rig, "op-sub", "launch sub [subagent]"))
        .await
        .expect("launch");
    let chat = reply.chat_id.clone();
    wait_for(|| turns_with(&rig, "launch sub").len() == 1, "the turn").await;
    settle(&rig, &chat).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let chats = rig.core.workspace.read_chats().unwrap();
    assert_eq!(chats.len(), before + 1, "only the launched Chat exists");
    assert!(
        chats
            .iter()
            .all(|c| c.parent_chat_id.as_deref() != Some(chat.as_str()))
    );
    let inputs = rig.core.workspace.work_outline_inputs(SPACE);
    assert_eq!(inputs.assignments.len(), 1);
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// Harnesses without instruction support; per-Chat worktree exceptions
// ---------------------------------------------------------------------------

fn unsupported_mock() -> InstructionMockHarness {
    InstructionMockHarness::new(mast_harness::InstructionSupport::Unsupported {
        reason: "no channel".into(),
        upgrade_hint: None,
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_instructions_launch_without_delivery_on_unsupported_harnesses() {
    let rig = rig_with(unsupported_mock(), false).await;
    let reply = launch(&rig, &params(&rig, "op-plain-launch", "launch plain"))
        .await
        .expect("launches without instructions");
    assert!(reply.revision_id.is_none() && reply.application_id.is_none());
    let chat = reply.chat_id.clone();
    wait_for(|| turns_with(&rig, "launch plain").len() == 1, "the turn").await;
    settle(&rig, &chat).await;
    assert!(turns_with(&rig, "launch plain")[0].revision_id.is_none());
    let cmds = commands(&rig, &chat);
    assert_eq!(cmds.len(), 1);
    assert!(matches!(cmds[0].payload, SessionCommandPayload::Run { .. }));
    assert_eq!(cmds[0].status, SessionCommandStatus::Applied);
    assert!(applications_of(&rig, &chat).is_empty());
    assert!(
        rig.core
            .workspace
            .registry_row(
                KIND_INSTRUCTION_REVISIONS,
                &derive_id("op-plain-launch", roles::REVISION)
            )
            .is_none()
    );
    assert!(
        rig.core
            .workspace
            .selected_instruction_revision(&chat)
            .is_none()
    );
    assert!(rig.core.workspace.chat_execution_binding(&chat).is_some());
    // A replay stays plain even after instructions appear.
    add_space_instruction(&rig.client, "op-later-instruction").await;
    let again = launch(&rig, &params(&rig, "op-plain-launch", "launch plain"))
        .await
        .expect("replay");
    assert!(again.revision_id.is_none());
    assert_eq!(commands(&rig, &chat).len(), 1);
    // Continue: no selection exists, so ingestion pins nothing.
    continue_chat(&rig, &chat, "op-plain-next", "launch plain next")
        .await
        .expect("continue");
    wait_for(
        || turns_with(&rig, "launch plain next").len() == 1,
        "the next turn",
    )
    .await;
    assert!(
        commands(&rig, &chat)
            .iter()
            .all(|c| matches!(c.payload, SessionCommandPayload::Run { .. }))
    );

    // Non-empty instructions now: a new launch is refused before anything is
    // written (no Chat, no ledger claim, no command).
    let error = launch(&rig, &params(&rig, "op-needs-delivery", "launch needs"))
        .await
        .expect_err("capability");
    assert_eq!(error.code, WorkOutlineErrorCode::Capability);
    let refused = derive_id("op-needs-delivery", roles::CHAT);
    assert!(rig.core.workspace.chat(&refused).unwrap().is_none());
    assert!(
        rig.core
            .workspace
            .chat_execution_binding(&refused)
            .is_none()
    );
    // Same operation id with other inputs is NOT a conflict: nothing was
    // claimed.
    let error = launch(&rig, &params(&rig, "op-needs-delivery", "launch needs 2"))
        .await
        .expect_err("still capability");
    assert_eq!(error.code, WorkOutlineErrorCode::Capability);
    assert!(turns_with(&rig, "launch needs").is_empty());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn per_chat_worktree_is_not_an_execution_exception_but_an_override_is() {
    let rig = rig().await;
    let mut p = params(&rig, "op-wt-exception", "launch wt");
    p.worktree_choice = Some(WorktreeChoice::CreateNew {
        name: "per chat".into(),
    });
    let worktree = launch(&rig, &p).await.expect("launch").chat_id;
    let other = rig.root.join("other");
    init_repo(&other, "o");
    let mut q = params(&rig, "op-override-exception", "launch override");
    q.execution_override = Some(
        serde_json::from_value(json!({
            "configuration": { "executionRoot": other.to_string_lossy(), "schema": 1 }
        }))
        .unwrap(),
    );
    let overridden = launch(&rig, &q).await.expect("launch").chat_id;
    let plain = launch(&rig, &params(&rig, "op-plain-exception", "launch same"))
        .await
        .expect("launch")
        .chat_id;
    let snapshot =
        mast_doc::materialize_work_outline(SPACE, &rig.core.workspace.work_outline_inputs(SPACE));
    let exception = |chat: &str| snapshot.chat_execution_binding(chat).unwrap().exception;
    assert!(
        !exception(&worktree),
        "a per-Chat worktree is the normal flow"
    );
    assert!(!exception(&plain));
    assert!(exception(&overridden), "an override is an exception");
    assert_eq!(
        snapshot.execution_exception_chats(&rig.item),
        std::slice::from_ref(&overridden)
    );
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// Review fix 2: a malformed binding is bound-and-invalid, never unbound
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn malformed_binding_rejects_every_gate_instead_of_reading_as_unbound() {
    let rig = rig().await;
    let reply = launch(&rig, &params(&rig, "op-bad", "launch bad"))
        .await
        .expect("launch");
    let chat = reply.chat_id.clone();
    wait_for(
        || turns_with(&rig, "launch bad").len() == 1,
        "the first turn",
    )
    .await;
    settle(&rig, &chat).await;
    // A newer build rewrites the binding in a shape this build cannot read.
    let mut row = rig
        .core
        .workspace
        .registry_row("chatExecutionBindings", &chat)
        .unwrap();
    row.fields.insert(
        "resolved".into(),
        json!({"schema": 2, "roots": ["/elsewhere"]}),
    );
    row.seq = 1_000_000;
    rig.core.workspace.apply_registry_rows(1_000_000, vec![row]);
    assert!(matches!(
        rig.core.workspace.chat_execution_binding_state(&chat),
        mast_proto::ChatExecutionBindingState::Malformed { .. }
    ));

    // Plain Run (any device, MCP send): rejected at drain, nothing written.
    let elsewhere = rig.root.join("elsewhere");
    init_repo(&elsewhere, "e");
    let messages = user_messages(&rig, &chat);
    let id = queue_run(&rig, &chat, "launch bad raw", &elsewhere.to_string_lossy());
    assert_rejected_with(&wait_command(&rig, &chat, &id).await, "configInvalid");
    assert_eq!(user_messages(&rig, &chat), messages);
    assert!(turns_with(&rig, "launch bad raw").is_empty());
    // Work-item continue.
    let error = continue_chat(&rig, &chat, "op-bad-next", "launch bad next")
        .await
        .expect_err("malformed binding blocks continue");
    assert!(error.contains("execution-scope:configInvalid"), "{error}");
    // Retarget and new worktree.
    let error = rig
        .client
        .call(
            methods::MUTATE,
            json!({ "op": "setChatCwd", "chatId": chat, "cwd": elsewhere.to_string_lossy() }),
        )
        .await
        .expect_err("SetChatCwd refuses");
    assert!(
        error.to_string().contains("execution-scope:configInvalid"),
        "{error}"
    );
    let error = rig
        .client
        .call(
            methods::CREATE_CHAT_WORKTREE,
            json!({ "chatId": chat, "repoPath": rig.repo.to_string_lossy(), "name": "nope" }),
        )
        .await
        .expect_err("CreateChatWorktree refuses");
    assert!(
        error.to_string().contains("execution-scope:configInvalid"),
        "{error}"
    );
    assert!(!rig.repo.join(".worktrees/workspace/nope").exists());
    // The relaunch of the same operation refuses too.
    let error = launch(&rig, &params(&rig, "op-bad", "launch bad"))
        .await
        .expect_err("relaunch refuses");
    assert!(
        error.message.contains("execution-scope:configInvalid"),
        "{error:?}"
    );
    // Validation by Chat reports it rather than "no binding".
    let value = rig
        .client
        .call(
            methods::VALIDATE_EXECUTION_CONFIGURATION,
            json!({ "chatId": chat }),
        )
        .await
        .expect("validation reply");
    assert_eq!(value["ok"], false, "{value}");
    assert_eq!(
        value["errors"][0]["error"]["code"], "configInvalid",
        "{value}"
    );
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// Review fix 1: HOME is never an execution root, and never remapped
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn home_directory_root_is_rejected_not_remapped_to_the_projectless_folder() {
    let rig = rig().await;
    let home = std::env::var("HOME").expect("HOME is set");
    // A launch override naming HOME is refused before any Chat exists.
    let mut p = params(&rig, "op-home", "launch home");
    p.execution_override = Some(
        serde_json::from_value(json!({
            "configuration": { "executionRoot": home, "bindings": [], "schema": 1 }
        }))
        .unwrap(),
    );
    let error = launch(&rig, &p).await.expect_err("HOME root is refused");
    assert!(
        error.message.contains("execution-scope:homeDirectoryRoot"),
        "{error:?}"
    );
    assert!(
        error
            .message
            .contains("Choose a project folder inside your home directory"),
        "{error:?}"
    );
    assert!(
        rig.core
            .workspace
            .chat(&derive_id("op-home", roles::CHAT))
            .unwrap()
            .is_none()
    );
    // A binding captured with HOME by an older build: a Run is rejected,
    // never run in the per-Chat projectless folder.
    rig.client
        .call(
            methods::MUTATE,
            json!({ "op": "createChat", "chatId": "home-chat", "spaceId": SPACE,
                    "deviceId": DEVICE, "cwd": home }),
        )
        .await
        .unwrap();
    let mut resolved = rig
        .core
        .workspace
        .resolve_execution(&mast_proto::ExecutionScope::Space {
            space_id: SPACE.into(),
        })
        .unwrap();
    resolved.configuration.execution_root = home.clone();
    resolved.configuration.bindings.clear();
    rig.core
        .workspace
        .capture_chat_execution_binding(
            "home-chat",
            &resolved,
            "op-home-capture",
            &mast_proto::WorkOutlineActor {
                kind: mast_proto::WorkOutlineActorKind::User,
                device_id: DEVICE.into(),
                chat_id: None,
                message_id: None,
            },
        )
        .unwrap();
    let id = queue_run(&rig, "home-chat", "home raw", &home);
    assert_rejected_with(
        &wait_command(&rig, "home-chat", &id).await,
        "homeDirectoryRoot",
    );
    assert!(turns_with(&rig, "home raw").is_empty());
    assert_eq!(user_messages(&rig, "home-chat"), 0);
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// Review fix 3: a bound Chat mid-turn at restart auto-resumes
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn bound_chat_mid_turn_at_restart_auto_resumes_in_its_root() {
    let rig = rig().await;
    let reply = launch(&rig, &params(&rig, "op-restart", "launch restart [hold]"))
        .await
        .expect("launch");
    let chat = reply.chat_id.clone();
    wait_for(
        || turns_with(&rig, "launch restart").len() == 1,
        "the held turn",
    )
    .await;
    assert!(rig.core.sessions.turn_in_flight(&chat));
    let Rig {
        _tmp,
        core,
        client,
        root,
        repo,
        ..
    } = rig;
    core.shutdown().await;
    drop(client);
    drop(core);

    // Relaunch over the same data dir: the boot recovery's auto-resume runs
    // through the execution gate, which must already be wired.
    let mock = InstructionMockHarness::default();
    let harnesses = HarnessRegistry::new();
    harnesses.register(Arc::new(mock.clone()));
    let core = EngineCore::assemble(
        &root.join("data"),
        Arc::new(harnesses),
        HarnessId::Mock,
        None,
    )
    .expect("engine core reassembles");
    wait_for(
        || {
            mock.turns()
                .iter()
                .any(|t| t.prompt.starts_with("launch restart"))
        },
        "the bound turn to auto-resume",
    )
    .await;
    let turn = mock
        .turns()
        .into_iter()
        .find(|t| t.prompt.starts_with("launch restart"))
        .unwrap();
    assert_eq!(mock.runs()[turn.run_index].cwd, repo.to_string_lossy());
    let rejected = core
        .doc_host
        .open(&chat)
        .unwrap()
        .doc()
        .read_commands()
        .unwrap()
        .into_iter()
        .any(|c| c.status == SessionCommandStatus::Rejected);
    assert!(!rejected);
    core.shutdown().await;
}

// ---------------------------------------------------------------------------
// Review fix 4: a plain Turn's resume check runs before any write
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn plain_run_resume_mismatch_writes_nothing_and_queue_promotion_does_not_duplicate() {
    // No instructions: the launch queues a plain Run.
    let rig = rig_with(InstructionMockHarness::default(), false).await;
    let launcher = service(&rig);
    let p = params(&rig, "op-plain-resume", "plain resume");
    launcher.inject_fault(Some(LaunchStep::BindingCaptured));
    assert!(launcher.create_chat_for_work_item(&p).await.is_err());
    launcher.inject_fault(None);
    let chat = derive_id("op-plain-resume", roles::CHAT);
    rig.core
        .workspace
        .set_chat_harness_session(&chat, "native-elsewhere", "/somewhere/else");

    // Queue promotion: the row is refused before any write and goes back to
    // the queue once; no user message lands, so a retry cannot duplicate.
    let queued = rig
        .core
        .doc_host
        .queue_message(&chat, "plain queued", Vec::new())
        .expect("queue");
    let queue = |rig: &Rig| {
        rig.core
            .doc_host
            .open(&chat)
            .unwrap()
            .doc()
            .read_queue()
            .unwrap()
    };
    let error = rig
        .core
        .doc_host
        .send_queued_now(&chat, &queued)
        .await
        .expect_err("promotion refused");
    assert!(
        error
            .to_string()
            .contains("execution-scope:resumeRootMismatch"),
        "{error}"
    );
    // A drain woken by the restore may retry (and refuse) it again; either
    // way the row settles back in the queue exactly once.
    wait_for(|| queue(&rig).len() == 1, "the row to return to the queue").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let rows = queue(&rig);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].id, queued);
    assert_eq!(user_messages(&rig, &chat), 0);
    assert!(turns_with(&rig, "plain queued").is_empty());

    // The launch's plain Run: rejected at drain with nothing written.
    let reply = launcher
        .create_chat_for_work_item(&p)
        .await
        .expect("queued");
    assert!(reply.revision_id.is_none(), "an instruction-free launch");
    let entry = wait_command(&rig, &chat, &reply.command_id).await;
    assert_rejected_with(&entry, "resumeRootMismatch");
    assert_eq!(user_messages(&rig, &chat), 0);
    assert!(turns_with(&rig, "plain resume").is_empty());
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// Review fix 5: a createNew retry never adopts a foreign worktree
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn create_new_retry_refuses_a_foreign_worktree_at_the_claimed_path() {
    let rig = rig().await;
    let launcher = service(&rig);
    let mut p = params(&rig, "op-foreign", "launch foreign");
    p.worktree_choice = Some(WorktreeChoice::CreateNew {
        name: "foreign".into(),
    });
    // The worktree is created, then the launch crashes.
    launcher.inject_fault(Some(LaunchStep::Validated));
    assert!(launcher.create_chat_for_work_item(&p).await.is_err());
    launcher.inject_fault(None);
    let worktree = rig.repo.join(".worktrees/workspace/foreign");
    assert!(worktree.is_dir());
    // Someone moves it away and puts another worktree of the same
    // repository at the same path (a different checkout identity).
    let moved = rig.root.join("foreign-moved");
    git(
        &rig.repo,
        &[
            "worktree",
            "move",
            &worktree.to_string_lossy(),
            &moved.to_string_lossy(),
        ],
    );
    git(
        &rig.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "intruder",
            &worktree.to_string_lossy(),
        ],
    );
    let error = launcher
        .create_chat_for_work_item(&p)
        .await
        .expect_err("the foreign worktree is not adopted");
    assert!(
        error.message.contains("is not the one this launch created"),
        "{error:?}"
    );
    assert!(
        rig.core
            .workspace
            .chat(&derive_id("op-foreign", roles::CHAT))
            .unwrap()
            .is_none()
    );
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// Review fix 7: continue never runs an unbound Chat in an empty cwd
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn continue_refuses_an_assigned_unbound_chat_without_a_folder() {
    let rig = rig().await;
    rig.client
        .call(
            methods::MUTATE,
            json!({ "op": "createChat", "chatId": "no-cwd", "spaceId": SPACE, "deviceId": DEVICE }),
        )
        .await
        .unwrap();
    // A row whose folder was cleared (an older client, a partial import).
    rig.core.workspace.set_chat_cwd("no-cwd", "").unwrap();
    assert!(
        rig.core
            .workspace
            .chat("no-cwd")
            .unwrap()
            .unwrap()
            .cwd
            .is_none_or(|cwd| cwd.is_empty()),
        "fixture: the Chat has no folder"
    );
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "assignChatToWorkItem", "chatId": "no-cwd", "workItemId": rig.item,
                    "operationId": "op-assign-no-cwd" }),
        )
        .await
        .unwrap();
    let error = continue_chat(&rig, "no-cwd", "op-no-cwd", "no cwd next")
        .await
        .expect_err("an empty cwd is refused");
    assert!(error.contains("work-outline/invalid"), "{error}");
    assert!(error.contains("no folder to run in"), "{error}");
    assert!(commands(&rig, "no-cwd").is_empty());
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// Review fix 8: a worktree choice needs the root to be that repo's checkout
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn worktree_choice_is_refused_when_the_root_is_not_the_repository_checkout() {
    let rig = rig().await;
    // Root = a parent folder holding the repository (not its checkout).
    let identity = describe(&rig, &rig.repo).await;
    let mut p = params(&rig, "op-wt-root", "launch wt root");
    p.execution_override = Some(
        serde_json::from_value(json!({
            "configuration": {
                "executionRoot": rig.root.to_string_lossy(),
                "bindings": [{
                    "repoId": identity.repo_id, "repoFingerprint": identity.repo_fingerprint,
                    "repoPath": identity.repo_path, "member": true, "primary": true,
                }],
                "schema": 1,
            }
        }))
        .unwrap(),
    );
    p.worktree_choice = Some(WorktreeChoice::CreateNew {
        name: "never".into(),
    });
    let error = launch(&rig, &p).await.expect_err("worktree choice refused");
    assert_eq!(error.code, WorkOutlineErrorCode::Invalid, "{error:?}");
    assert!(
        error
            .message
            .contains("execution root is the primary repository's checkout"),
        "{error:?}"
    );
    // Refused before any worktree or Chat exists.
    assert!(!rig.repo.join(".worktrees/workspace/never").exists());
    assert!(
        rig.core
            .workspace
            .chat(&derive_id("op-wt-root", roles::CHAT))
            .unwrap()
            .is_none()
    );
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// Review fix 6: diff-sync never serves a member checkout that is not bound
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn diff_sync_skips_a_member_path_whose_checkout_is_not_the_bound_one() {
    let rig = rig().await;
    let member = rig.repo.join(".worktrees/m/w");
    std::fs::create_dir_all(member.parent().unwrap()).unwrap();
    git(
        &rig.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "member",
            &member.to_string_lossy(),
        ],
    );
    let member = std::fs::canonicalize(&member).unwrap();
    let repo = describe(&rig, &rig.repo).await;
    let pinned = describe(&rig, &member).await;
    let mut p = params(&rig, "op-member", "launch member");
    p.execution_override = Some(
        serde_json::from_value(json!({
            "configuration": {
                "executionRoot": rig.repo.to_string_lossy(),
                "bindings": [{
                    "repoId": repo.repo_id, "repoFingerprint": repo.repo_fingerprint,
                    "repoPath": repo.repo_path, "member": true, "primary": true,
                    "worktreeId": pinned.checkout_id,
                    "worktreePath": member.to_string_lossy(),
                }],
                "schema": 1,
            }
        }))
        .unwrap(),
    );
    let reply = launch(&rig, &p).await.expect("launch");
    wait_for(
        || turns_with(&rig, "launch member").len() == 1,
        "the first turn",
    )
    .await;
    settle(&rig, &reply.chat_id).await;
    let has_diff = |id: &str| {
        rig.core
            .diff_sync
            .watch_diffs()
            .borrow()
            .iter()
            .any(|diff| diff.checkout_id == id)
    };
    // The bound member gets its own entry.
    rig.core.diff_sync.repair_now().await;
    wait_for(|| has_diff(&pinned.checkout_id), "the member diff").await;

    // Another checkout now sits at the member path.
    git(
        &rig.repo,
        &["worktree", "remove", "--force", &member.to_string_lossy()],
    );
    init_repo(&member, "foreign");
    let foreign = describe(&rig, &member).await;
    assert_ne!(foreign.checkout_id, pinned.checkout_id);
    rig.core.diff_sync.repair_now().await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        assert!(
            !has_diff(&foreign.checkout_id),
            "the foreign checkout must not get a member entry"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// A work item rooted at a nested repository (a submodule folder below the
// Space path) runs its Chat there, so the agent loads that folder's skills
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn item_rooted_at_a_nested_repository_runs_its_chat_there() {
    let rig = rig().await;
    // The Space folder is the superproject; `ui` is its own repository below
    // it (a submodule checkout), bound as a pinned, non-primary member.
    let ui = rig.repo.join("ui");
    init_repo(&ui, "package.json");
    let ui = std::fs::canonicalize(&ui).unwrap();
    let identity = describe(&rig, &ui).await;
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({
                "op": "configureExecution", "spaceId": SPACE,
                "scope": { "type": "workItem", "workItemId": rig.item },
                "configuration": {
                    "executionRoot": ui.to_string_lossy(),
                    "bindings": [{
                        "repoId": identity.repo_id,
                        "repoFingerprint": identity.repo_fingerprint,
                        "repoPath": identity.repo_path,
                        "member": true, "primary": false,
                        "worktreeId": identity.checkout_id,
                        "worktreePath": ui.to_string_lossy(),
                    }],
                    "schema": 1,
                },
                "operationId": "op-configure-ui",
            }),
        )
        .await
        .expect("configure the item at ui");

    let reply = launch(&rig, &params(&rig, "op-ui", "launch ui"))
        .await
        .expect("launch");
    assert_eq!(reply.execution_root, ui.to_string_lossy());
    let chat = reply.chat_id.clone();
    wait_for(
        || turns_with(&rig, "launch ui").len() == 1,
        "the first turn",
    )
    .await;
    settle(&rig, &chat).await;
    assert_eq!(
        run_cwd(&rig, &turns_with(&rig, "launch ui")[0]),
        ui.to_string_lossy(),
        "the agent runs in the submodule, not the Space folder"
    );
    let row = rig.core.workspace.chat(&chat).unwrap().expect("chat row");
    assert_eq!(
        row.cwd.as_deref(),
        Some(&*ui.to_string_lossy()),
        "the composer's `/` list discovers skills in the chat's cwd"
    );
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// Manager: lazy creation of a project's standing role chat
// ---------------------------------------------------------------------------

async fn mark_project(rig: &Rig) {
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "updateWorkItem", "workItemId": rig.item,
                    "changes": { "isProject": true }, "operationId": "op-mark-project" }),
        )
        .await
        .unwrap();
}

async fn set_coordination(rig: &Rig, operation_id: &str, coordination: Value) -> Result<Value, mast_rpc::RpcError> {
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({
        "op": "setProjectCoordination", "workItemId": rig.item,
        "coordination": coordination, "operationId": operation_id,
    })).await
}

#[tokio::test(flavor = "multi_thread")]
async fn coordination_replay_cannot_undo_a_newer_edit_after_restart() {
    let rig = rig().await;
    mark_project(&rig).await;
    let manager = json!({"kind": "manager", "delegate": true});
    let off = json!({"kind": "off"});
    let original = set_coordination(&rig, "coordination-first", manager.clone()).await.unwrap();
    assert_eq!(set_coordination(&rig, "coordination-first", manager.clone()).await.unwrap(), original);
    let rig = restarted(rig).await;
    assert_eq!(set_coordination(&rig, "coordination-first", manager.clone()).await.unwrap(), original);
    set_coordination(&rig, "coordination-newer", off.clone()).await.unwrap();
    let rig = restarted(rig).await;
    assert_eq!(set_coordination(&rig, "coordination-first", manager).await.unwrap(), original);
    assert_eq!(row_field(&rig, "workItems", &rig.item, "coordination"), Some(off));
    assert!(set_coordination(&rig, "coordination-first", json!({"kind": "coordinator"})).await.is_err());
    assert!(launch(&rig, &manager_params(&rig, "manager-while-off", "start")).await.is_err());
    assert!(manager_chat(&rig).is_none());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn coordination_cannot_displace_a_reserved_or_running_manager() {
    let rig = rig().await;
    mark_project(&rig).await;
    let manager = json!({"kind": "manager", "delegate": false});
    set_coordination(&rig, "enable-manager", manager.clone()).await.unwrap();
    let params = manager_params(&rig, "start-reserved-manager", "start");
    let service = rig.core.rpc_service();
    service.inject_launch_fault(Some(LaunchStep::RegistryPersisted));
    let failing = mast_rpc::memory_client(service);
    assert!(failing.call(methods::CREATE_CHAT_FOR_WORK_ITEM, serde_json::to_value(&params).unwrap()).await.is_err());
    assert!(set_coordination(&rig, "off-during-reservation", json!({"kind": "off"})).await.is_err());
    let chat = launch(&rig, &params).await.unwrap().chat_id;
    assert!(set_coordination(&rig, "switch-with-holder", json!({"kind": "coordinator"})).await.is_err());
    assert_eq!(manager_chat(&rig).as_deref(), Some(chat.as_str()));
    assert_eq!(row_field(&rig, "workItems", &rig.item, "coordination"), Some(manager));
    rig.core.shutdown().await;
}

fn manager_params(rig: &Rig, op: &str, prompt: &str) -> CreateChatForWorkItemParams {
    CreateChatForWorkItemParams {
        standing_role: Some(mast_proto::StandingRoleKind::Manager),
        ..params(rig, op, prompt)
    }
}

fn manager_chat(rig: &Rig) -> Option<String> {
    rig.core
        .workspace
        .standing_role_chat(mast_proto::StandingRoleKind::Manager, &rig.item)
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_context_threshold_starts_successor_with_project_status() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "auto-manager", "Start managing")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(source.as_str()), "Manager role").await;
    settle(&rig, &source).await;
    let draft = mast_proto::ScheduledTaskDraft {
        name: "Existing scheduled task".into(), prompt: "Continue scheduled work".into(),
        cwd: rig.repo.to_string_lossy().into_owned(), space_id: Some(SPACE.into()),
        config: params(&rig, "unused", "unused").config.unwrap(),
        schedule: mast_proto::TaskSchedule::Cron { expression: "0 8 * * 1-5".into(), timezone: "UTC".into() },
        enabled: false, grace_minutes: 360, cutover_confirmed: false, work_item_id: Some(rig.item.clone()),
        output: Default::default(), after_success: Default::default(), chat_mode: Default::default(), refresh: Default::default(), write_to_notion: None,
    };
    rig.core.scheduled_tasks.request(mast_proto::ScheduledTasksRequest::Save { id: "existing-task".into(), expected_revision: 0, draft, operation_id: "save-existing-task".into() }).await.unwrap();
    let lease = rig.core.sessions.agent_tokens().mint(&source, "status-run", SPACE, &rig.core.device_id);
    let sections = mast_proto::MANAGER_STATUS_SECTIONS.iter().map(|section| format!("## {section}\nproject continuity evidence\n\n")).collect::<String>();
    let content = format!("Updated: 2026-01-01 12:00\n\n{sections}");
    rig.client.call(mast_proto::agent_tools::TOOL_CALL_METHOD, json!({ "token": lease.token(), "tool": "artifact_publish", "arguments": {
        "title": "Manager status", "role": "manager-status", "content": content,
        "note": "checkpoint", "idempotencyKey": "auto-status"
    }})).await.unwrap();
    let result = rig.client.call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, json!({ "chatId": source, "prompt": { "text": "Trigger the handoff [hold]" }, "operationId": "auto-threshold-turn" })).await.unwrap();
    assert!(result["chatId"].is_string());
    wait_for(|| rig.core.sessions.turn_in_flight(&source), "threshold turn start").await;
    rig.core.workspace.create_chat_with_parent("pending-worker", Some(SPACE), None, None, None, Some(source.clone())).unwrap();
    rig.core.orchestrator_wakes.report_to_parent("pending-worker", "pending handoff wake").await.unwrap();
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    rig.mock.release();
    wait_for(|| manager_chat(&rig).is_some_and(|chat| chat != source), "automatic successor").await;
    let successor = manager_chat(&rig).unwrap();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("project continuity evidence")), "successor first turn with status").await;
    assert!(rig.core.workspace.chat(&source).unwrap().unwrap().archived);
    assert_eq!(rig.core.workspace.chat_assigned_work_item(&successor, SPACE).as_deref(), Some(rig.item.as_str()));
    // The transferred wake is held for one wake window, so it must not have reached the
    // successor yet. Then move the wake clock past the window instead of sleeping the
    // real 120 s and evaluate the successor. The hook exists only in debug builds and the
    // shift lasts for the rest of the test.
    assert!(!rig.mock.turns().iter().any(|turn| turn.prompt.contains("pending handoff wake")),
        "the transferred wake must stay held until the wake window elapses");
    const PAST_THE_WINDOW_MS: i64 = WAKE_WINDOW_MS + 1_000;
    rig.core.orchestrator_wakes.test_advance_clock(PAST_THE_WINDOW_MS);
    rig.core.orchestrator_wakes.evaluate(&successor, false).await;
    let wake_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while !rig.mock.turns().iter().any(|turn| turn.prompt.contains("pending handoff wake")) {
        assert!(tokio::time::Instant::now() < wake_deadline, "timed out waiting for transferred wake: {:?}", rig.core.orchestrator_wakes.status(&successor));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(rig.mock.turns().iter().filter(|turn| turn.prompt.contains("pending handoff wake")).count(), 1);
    rig.core.scheduled_tasks.request(mast_proto::ScheduledTasksRequest::RunNow { id: "existing-task".into(), operation_id: "run-existing-task".into() }).await.unwrap();
    rig.core.scheduled_tasks.tick(chrono::Utc::now().timestamp_millis()).await.unwrap();
    let snapshot = rig.core.scheduled_tasks.request(mast_proto::ScheduledTasksRequest::List).await.unwrap();
    let scheduled_chat = snapshot.runs.iter().find(|run| run.task_id == "existing-task").unwrap().chat_id.as_deref().unwrap();
    let scheduled = rig.core.workspace.chat(scheduled_chat).unwrap().unwrap();
    assert_eq!(scheduled.parent_chat_id.as_deref(), Some(successor.as_str()));
    assert_eq!(scheduled.config.as_ref().unwrap().harness, HarnessId::Mock);
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Continue scheduled work")), "scheduled task start").await;
    rig.core.scheduled_tasks.request(mast_proto::ScheduledTasksRequest::RunNow { id: "existing-task".into(), operation_id: "run-existing-task".into() }).await.unwrap();
    let replay = rig.core.scheduled_tasks.request(mast_proto::ScheduledTasksRequest::List).await.unwrap();
    assert_eq!(replay.runs.iter().filter(|run| run.task_id == "existing-task").count(), 1);
    assert_eq!(rig.core.workspace.chat(scheduled_chat).unwrap().unwrap().parent_chat_id.as_deref(), Some(successor.as_str()));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        rig.core.scheduled_tasks.tick(chrono::Utc::now().timestamp_millis()).await.unwrap();
        let snapshot = rig.core.scheduled_tasks.request(mast_proto::ScheduledTasksRequest::List).await.unwrap();
        if snapshot.runs.iter().any(|run| run.task_id == "existing-task" && run.state == mast_proto::ScheduledRunState::Completed) { break; }
        assert!(tokio::time::Instant::now() < deadline, "scheduled task did not complete");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let report = rig.core.orchestrator_wakes.report_to_parent(scheduled_chat, "scheduled task complete").await.unwrap();
    assert_eq!(report.parent_chat_id, successor);
    assert_eq!(report.delivery, "queuedForParent");
    rig.core.shutdown().await;
}

fn assistant_params(rig: &Rig, op: &str, prompt: &str) -> CreateChatForWorkItemParams {
    CreateChatForWorkItemParams {
        standing_role: Some(mast_proto::StandingRoleKind::Assistant),
        ..params(rig, op, prompt)
    }
}

fn assistant_chat(rig: &Rig) -> Option<String> {
    rig.core.workspace.standing_role_chat(mast_proto::StandingRoleKind::Assistant, &rig.item)
}

#[tokio::test(flavor = "multi_thread")]
async fn assistant_context_threshold_hands_off_and_moves_designation() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &assistant_params(&rig, "auto-assistant", "Start assisting")).await.unwrap().chat_id;
    wait_for(|| assistant_chat(&rig).as_deref() == Some(source.as_str()), "Assistant role").await;
    settle(&rig, &source).await;
    let source_chat = rig.core.workspace.chat(&source).unwrap().unwrap();
    let tokens = rig.core.sessions.agent_tokens();
    tokens.personal_assistant().set(&source_chat).unwrap();

    rig.mock.hold_matching(Some("At threshold"));
    continue_chat(&rig, &source, "assistant-at", "At threshold").await.unwrap();
    wait_for_prompt(&rig, "At threshold", "threshold turn").await;
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(80), Some(100)).unwrap();
    rig.mock.hold_matching(None);
    rig.mock.release();
    wait_for(|| assistant_chat(&rig).is_some_and(|chat| chat != source), "assistant successor").await;
    let successor = assistant_chat(&rig).unwrap();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("personal assistant role") && turn.prompt.contains(&source)),
        "successor first turn").await;
    assert!(rig.core.workspace.chat(&source).unwrap().unwrap().archived);
    assert_eq!(rig.core.workspace.chat_assigned_work_item(&successor, SPACE).as_deref(), Some(rig.item.as_str()));
    assert_eq!(tokens.personal_assistant().get().map(|assistant| assistant.chat_id), Some(successor.clone()));
    assert!(manager_chat(&rig).is_none_or(|chat| chat != successor));
    // Only one successor was started.
    assert_eq!(rig.mock.turns().iter().filter(|turn| turn.prompt.contains("personal assistant role")).count(), 1);
    assert!(checkpoint_records(&rig.root).is_empty(), "an Assistant is never asked for a status, so none is recorded");
    assert_eq!(status_nudges(&rig.mock), 0);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn assistant_below_context_threshold_keeps_its_role() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &assistant_params(&rig, "below-assistant", "Start assisting")).await.unwrap().chat_id;
    wait_for(|| assistant_chat(&rig).as_deref() == Some(source.as_str()), "Assistant role").await;
    settle(&rig, &source).await;
    rig.mock.hold_matching(Some("Below threshold"));
    continue_chat(&rig, &source, "assistant-below", "Below threshold").await.unwrap();
    wait_for_prompt(&rig, "Below threshold", "below-threshold turn").await;
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(79), Some(100)).unwrap();
    let evaluations = Evaluations::watch(&rig.core, &source);
    rig.mock.hold_matching(None);
    rig.mock.release();
    settle(&rig, &source).await;
    evaluations.wait_for_more_than(0, "the below-threshold turn to be judged").await;
    assert_eq!(assistant_chat(&rig).as_deref(), Some(source.as_str()));
    assert!(!checkpoint_records(&rig.root).contains_key(&source), "an Assistant is never asked for a status");
    assert_eq!(rig.mock.turns().iter().filter(|turn| turn.prompt.contains("personal assistant role")).count(), 0);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn assistant_handoff_resumes_after_restart_with_one_successor() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &assistant_params(&rig, "restart-assistant", "Start assisting")).await.unwrap().chat_id;
    wait_for(|| assistant_chat(&rig).as_deref() == Some(source.as_str()), "Assistant role").await;
    settle(&rig, &source).await;
    let source_chat = rig.core.workspace.chat(&source).unwrap().unwrap();
    let tokens = rig.core.sessions.agent_tokens();
    tokens.personal_assistant().set(&source_chat).unwrap();
    // The intent is saved, but no attempt may start before the restart.
    let block = Arc::new(AtomicBool::new(true));
    let blocking = block.clone();
    tokens.manager_status().set_test_hook(Some(Arc::new(move |event, _| {
        event == "automatic_handoff_attempt" && blocking.load(SeqCst)
    })));
    rig.mock.hold_matching(Some("Restart threshold"));
    continue_chat(&rig, &source, "assistant-restart-turn", "Restart threshold").await.unwrap();
    wait_for_prompt(&rig, "Restart threshold", "threshold turn").await;
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    rig.mock.hold_matching(None);
    rig.mock.release();
    let intents_path = rig.root.join("data/automatic-manager-handoffs.json");
    wait_for(|| std::fs::read_to_string(&intents_path).is_ok_and(|text| text.contains(&source)), "durable assistant intent").await;
    assert_eq!(assistant_chat(&rig).as_deref(), Some(source.as_str()));

    let Rig { _tmp, core, mock, client, root, item, .. } = rig;
    drop(tokens);
    drop(client);
    core.shutdown().await;
    drop(core);
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(mock.clone()));
    let restarted = EngineCore::assemble(&root.join("data"), Arc::new(registry), HarnessId::Mock, None).unwrap();
    wait_for(|| restarted.workspace.standing_role_chat(mast_proto::StandingRoleKind::Assistant, &item)
        .is_some_and(|chat| chat != source), "assistant successor after restart").await;
    let successor = restarted.workspace.standing_role_chat(mast_proto::StandingRoleKind::Assistant, &item).unwrap();
    let queue_state = || format!("successor {successor}: session {:?}, queue {:?}, commands {:?}, turns {:?}",
        restarted.sessions.session_status(&successor),
        restarted.doc_host.open(&successor).map(|handle| handle.doc().read_queue()),
        restarted.doc_host.open(&successor).map(|handle| handle.doc().read_commands()), mock.turns());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while !mock.turns().iter().any(|turn| turn.prompt.contains("personal assistant role") && turn.prompt.contains(&source)) {
        assert!(tokio::time::Instant::now() < deadline, "successor first turn after restart: {}", queue_state());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(restarted.workspace.chat(&source).unwrap().unwrap().archived);
    assert_eq!(restarted.sessions.agent_tokens().personal_assistant().get().map(|assistant| assistant.chat_id), Some(successor));
    assert_eq!(mock.turns().iter().filter(|turn| turn.prompt.contains("personal assistant role")).count(), 1);
    restarted.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_critical_context_without_status_keeps_predecessor_context() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "no-status-manager", "Initial project priority")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(source.as_str()), "Manager role").await;
    settle(&rig, &source).await;
    rig.mock.hold_matching(Some("Recent decision context"));
    rig.client.call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, json!({ "chatId": source, "prompt": { "text": "Recent decision context" }, "operationId": "no-status-turn" })).await.unwrap();
    wait_for_prompt(&rig, "Recent decision context", "threshold turn start").await;
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    rig.mock.hold_matching(None);
    rig.mock.release();
    wait_for(|| manager_chat(&rig).is_some_and(|chat| chat != source), "automatic successor without status").await;
    let successor = manager_chat(&rig).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while !rig.mock.turns().iter().any(|turn| turn.prompt.contains("Recent decision context") && turn.prompt.contains(&source)) {
        assert!(tokio::time::Instant::now() < deadline, "missing successor fallback context: {:?}", rig.mock.turns());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(rig.core.workspace.chat(&source).unwrap().unwrap().standing_role_successor.as_deref(), Some(successor.as_str()));
    let mut changed_config = rig.core.workspace.chat(&source).unwrap().unwrap().config.unwrap();
    changed_config.model = Some("changed-after-acceptance".into());
    rig.core.workspace.set_chat_config(&source, &changed_config).unwrap();
    let old_replay = rig.client.call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, json!({ "chatId": source, "prompt": { "text": "Recent decision context" }, "operationId": "no-status-turn" })).await.unwrap();
    assert_eq!(old_replay["chatId"], source, "a retry preserves the original accepted turn");
    assert!(rig.client.call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, json!({ "chatId": source, "prompt": { "text": "Recent decision context", "attachments": ["/tmp/changed.png"] }, "operationId": "no-status-turn" })).await.is_err(), "changed attachments conflict across handoff");
    let send = json!({ "chatId": source, "messageId": "after-handoff-user-message", "text": "Continue after rotation", "attachments": [], "holdForTurnEnd": true });
    rig.client.call(methods::QUEUE_MESSAGE, send.clone()).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while !rig.mock.turns().iter().any(|turn| turn.prompt.contains("Continue after rotation")) {
        assert!(tokio::time::Instant::now() < deadline, "post-handoff send stalled: source queue {:?}, successor queue {:?}, successor session {:?}", rig.core.doc_host.open(&source).unwrap().doc().read_queue(), rig.core.doc_host.open(&successor).unwrap().doc().read_queue(), rig.core.sessions.session_status(&successor));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    rig.client.call(methods::QUEUE_MESSAGE, send).await.unwrap();
    assert_eq!(rig.mock.turns().iter().filter(|turn| turn.prompt.contains("Continue after rotation")).count(), 1);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while rig.core.sessions.turn_in_flight(&successor) {
        assert!(tokio::time::Instant::now() < deadline, "successor did not settle: session {:?}, turns {:?}, queue {:?}", rig.core.sessions.session_status(&successor), rig.mock.turns(), rig.core.doc_host.open(&successor).unwrap().doc().read_queue());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let followup = json!({ "chatId": source, "prompt": { "text": "Idle follow-up after handoff" }, "operationId": "idle-after-handoff" });
    let reply = rig.client.call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, followup.clone()).await.unwrap();
    assert_eq!(reply["chatId"], successor);
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Idle follow-up after handoff")), "idle follow-up at successor").await;
    let mut successor_config = rig.core.workspace.chat(&successor).unwrap().unwrap().config.unwrap();
    successor_config.model = Some("changed-after-followup".into());
    rig.core.workspace.set_chat_config(&successor, &successor_config).unwrap();
    let replay = rig.client.call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, followup).await.unwrap();
    assert_eq!(replay["chatId"], successor);
    assert_eq!(rig.mock.turns().iter().filter(|turn| turn.prompt.contains("Idle follow-up after handoff")).count(), 1);
    let incomplete_id = derive_id("missing-continuation-command", roles::MESSAGE);
    rig.core.doc_host.open(&successor).unwrap().write_user_message(&incomplete_id, "Unverifiable prior input", chrono::Utc::now().timestamp_millis()).unwrap();
    assert!(rig.client.call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, json!({ "chatId": source, "prompt": { "text": "Unverifiable prior input" }, "operationId": "missing-continuation-command" })).await.is_err(), "a missing original command must not be replayed without input verification");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_eighty_percent_checkpoints_then_hands_off() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "checkpoint-manager", "Start managing")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(source.as_str()), "Manager role").await;
    settle(&rig, &source).await;
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = attempts.clone();
    let owner = source.clone();
    let tokens = rig.core.sessions.agent_tokens();
    tokens.manager_status().set_test_hook(Some(Arc::new(move |event, chat| {
        event == "queue" && chat == owner
            && seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0
    })));
    rig.mock.hold_matching(Some("Your last turn changed state"));
    rig.client.call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, json!({ "chatId": source, "prompt": { "text": "Threshold work [hold]" }, "operationId": "checkpoint-trigger" })).await.unwrap();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Threshold work [hold]")), "threshold turn").await;
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(80), Some(100)).unwrap();
    rig.mock.release();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Your last turn changed state")), "checkpoint turn").await;
    assert!(attempts.load(std::sync::atomic::Ordering::SeqCst) >= 2);
    tokens.manager_status().set_test_hook(None);
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
    let lease = rig.core.sessions.agent_tokens().mint(&source, "checkpoint-run", SPACE, &rig.core.device_id);
    let sections = mast_proto::MANAGER_STATUS_SECTIONS.iter().map(|section| format!("## {section}\ncheckpoint evidence\n\n")).collect::<String>();
    rig.client.call(mast_proto::agent_tools::TOOL_CALL_METHOD, json!({"token":lease.token(), "tool":"artifact_publish", "arguments": {
        "title":"Manager status", "role":"manager-status", "content":format!("Updated: 2026-01-01\n\n{sections}"), "note":"checkpoint", "idempotencyKey":"checkpoint-status"
    }})).await.unwrap();
    rig.mock.hold_matching(None);
    rig.mock.release();
    wait_for(|| manager_chat(&rig).is_some_and(|chat| chat != source), "successor after checkpoint").await;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("checkpoint evidence")), "successor status").await;
    rig.core.shutdown().await;
}

fn status_nudges(mock: &InstructionMockHarness) -> usize {
    mock.turns().iter().filter(|turn| turn.prompt.contains("Your last turn changed state")).count()
}

async fn publish_manager_status(core: &EngineCore, client: &RpcClient, source: &str, key: &str) {
    let lease = core.sessions.agent_tokens().mint(source, key, SPACE, &core.device_id);
    let sections = mast_proto::MANAGER_STATUS_SECTIONS.iter().map(|section| format!("## {section}\ncheckpoint evidence\n\n")).collect::<String>();
    client.call(mast_proto::agent_tools::TOOL_CALL_METHOD, json!({"token":lease.token(), "tool":"artifact_publish", "arguments": {
        "title":"Manager status", "role":"manager-status", "content":format!("Updated: 2026-01-01\n\n{sections}"), "note":key, "idempotencyKey":key
    }})).await.unwrap();
}

/// Counts the completions the hand-off watcher has judged not ready for
/// `chat`, so a test can wait for the watcher instead of sleeping before it
/// asserts that nothing happened.
#[derive(Clone)]
struct Evaluations(Arc<std::sync::atomic::AtomicUsize>);

impl Evaluations {
    fn watch(core: &EngineCore, chat: &str) -> Self {
        use std::sync::atomic::Ordering::SeqCst;
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (seen, owner) = (count.clone(), chat.to_owned());
        core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, chat| {
            if event == "manager_handoff_evaluated" && chat == owner {
                seen.fetch_add(1, SeqCst);
            }
            false
        })));
        Self(count)
    }

    fn count(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }

    async fn wait_for_more_than(&self, seen: usize, what: &str) {
        wait_for(|| self.count() > seen, what).await;
    }
}

/// A Manager at 80% context that has been asked for its status once and
/// whose checkpoint turn has finished without a status. The count of
/// completions the watcher has judged is returned with it.
async fn manager_asked_for_status(rig: &Rig, op: &str) -> (String, Evaluations) {
    mark_project(rig).await;
    let source = launch(rig, &manager_params(rig, op, "Start managing")).await.unwrap().chat_id;
    wait_for(|| manager_chat(rig).as_deref() == Some(source.as_str()), "Manager role").await;
    settle(rig, &source).await;
    rig.mock.hold_matching(Some("Threshold work"));
    continue_chat(rig, &source, &format!("{op}-trigger"), "Threshold work").await.unwrap();
    wait_for_prompt(rig, "Threshold work", "threshold turn").await;
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(80), Some(100)).unwrap();
    let evaluations = Evaluations::watch(&rig.core, &source);
    rig.mock.hold_matching(None);
    rig.mock.release();
    // The watcher judges the threshold turn first; the nudge is queued as part
    // of that judgement. Waiting on the judged event names the stage that stalls.
    evaluations.wait_for_more_than(0, "the threshold turn to be judged").await;
    wait_for(|| status_nudges(&rig.mock) == 1, "status request").await;
    settle(rig, &source).await;
    wait_for(|| checkpoint_records(&rig.root).contains_key(&source), "durable checkpoint").await;
    // The threshold turn and the checkpoint turn were both judged: the
    // watcher has seen the checkpoint turn finish without a status.
    evaluations.wait_for_more_than(1, "the checkpoint turn to be judged").await;
    assert_eq!(manager_chat(rig).as_deref(), Some(source.as_str()));
    (source, evaluations)
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_status_request_is_not_repeated_after_restart_and_still_hands_off() {
    let rig = rig().await;
    let (source, _) = manager_asked_for_status(&rig, "restart-checkpoint").await;

    let saved_turn = checkpoint_records(&rig.root)[&source]["turn"].as_str().unwrap().to_owned();

    let Rig { _tmp, core, mock, client, root, item, .. } = rig;
    drop(client);
    core.shutdown().await;
    drop(core);
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(mock.clone()));
    let restarted = EngineCore::assemble(&root.join("data"), Arc::new(registry), HarnessId::Mock, None).unwrap();
    let client = mast_rpc::memory_client(restarted.rpc_service());
    let role_chat = || restarted.workspace.standing_role_chat(mast_proto::StandingRoleKind::Manager, &item);
    let evaluations = Evaluations::watch(&restarted, &source);

    // A completed turn after the restart asks nothing more of the Manager.
    let judged = evaluations.count();
    client.call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, json!({ "chatId": source, "prompt": { "text": "Work after restart" }, "operationId": "after-restart" })).await.unwrap();
    wait_for(|| mock.turns().iter().any(|turn| turn.prompt.contains("Work after restart")), "turn after restart").await;
    wait_for(|| !restarted.sessions.turn_in_flight(&source), "turn after restart to settle").await;
    evaluations.wait_for_more_than(judged, "the turn after the restart to be judged").await;
    assert_eq!(status_nudges(&mock), 1, "a restart must not queue a second status request");
    assert_eq!(role_chat().as_deref(), Some(source.as_str()));

    // The saved baseline still lets a newer status hand the Manager off.
    publish_manager_status(&restarted, &client, &source, "restart-checkpoint-status").await;
    client.call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, json!({ "chatId": source, "prompt": { "text": "Publish turn" }, "operationId": "publish-after-restart" })).await.unwrap();
    wait_for(|| role_chat().is_some_and(|chat| chat != source), "successor after restart checkpoint").await;
    wait_for(|| mock.turns().iter().any(|turn| turn.prompt.contains("checkpoint evidence")), "successor status").await;
    assert_eq!(status_nudges(&mock), 1);
    // The mock numbers a run's steered turns afresh, so the turn that led to
    // the hand-off carries the id saved before the restart. The restored
    // record must not mistake it for the turn that asked for the status.
    assert_eq!(restarted.sessions.session_status(&source).unwrap().last_completed_turn.as_deref(), Some(saved_turn.as_str()));
    // The completed hand-off clears the record.
    wait_for(|| !checkpoint_records(&root).contains_key(&source), "checkpoint cleared").await;
    restarted.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_checkpoint_of_an_archived_chat_is_pruned_and_unknown_and_role_less_chats_are_kept() {
    let rig = rig().await;
    let (source, _) = manager_asked_for_status(&rig, "pruned-checkpoint").await;
    // A known chat that never held a role, as one whose role row has not
    // synced yet looks.
    let role_less = launch(&rig, &params(&rig, "role-less-checkpoint", "Plain chat")).await.unwrap().chat_id;
    assert!(rig.core.workspace.standing_role_of_chat(&role_less).is_none());
    let Rig { _tmp, core, mock, client, root, .. } = rig;
    drop(client);
    core.shutdown().await;
    drop(core);
    // A record whose chat the registry does not know yet, as before a sync.
    let mut records = checkpoint_records(&root);
    records.insert("not-synced-yet".into(), json!({ "turn": "t", "revision": 2 }));
    records.insert(role_less.clone(), json!({ "turn": "t", "revision": 2 }));
    std::fs::write(root.join("data/automatic-manager-checkpoints.json"), serde_json::to_vec(&records).unwrap()).unwrap();
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(mock.clone()));
    let restarted = EngineCore::assemble(&root.join("data"), Arc::new(registry), HarnessId::Mock, None).unwrap();

    restarted.workspace.set_chat_archived(&source, true).unwrap();
    wait_for(|| !checkpoint_records(&root).contains_key(&source), "archived chat's checkpoint pruned").await;
    assert!(checkpoint_records(&root).contains_key("not-synced-yet"), "an unknown chat keeps its record");
    assert!(checkpoint_records(&root).contains_key(&role_less), "a known chat without a role keeps its record");
    restarted.shutdown().await;
}

fn checkpoint_records(root: &Path) -> serde_json::Map<String, Value> {
    std::fs::read(root.join("data/automatic-manager-checkpoints.json")).ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// The thresholds are fractions of the chat's chosen limit, not of the window
/// the harness reports: 85 of a reported 1000 asks for nothing until the chat
/// is edited to a limit of 100, and the edit applies from the next turn.
#[tokio::test(flavor = "multi_thread")]
async fn manager_hand_off_threshold_follows_the_chats_context_limit() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "limit-threshold", "Start managing")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(source.as_str()), "Manager role").await;
    settle(&rig, &source).await;

    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(85), Some(1000)).unwrap();
    continue_chat(&rig, &source, "limit-native", "Work inside the native window").await.unwrap();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Work inside the native window")), "native turn").await;
    settle(&rig, &source).await;
    assert_eq!(status_nudges(&rig.mock), 0, "85 of a reported 1000 is under the threshold");

    let mut config = rig.core.workspace.chat_config(&source).unwrap();
    config.model_options.insert("contextWindow".into(), json!("100"));
    rig.core.workspace.set_chat_config(&source, &config).unwrap();
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(85), Some(1000)).unwrap();
    continue_chat(&rig, &source, "limit-chosen", "Work against the chosen limit").await.unwrap();
    wait_for(|| status_nudges(&rig.mock) == 1, "status request at 85% of the chosen limit").await;
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_checkpoint_is_dropped_when_context_falls_below_the_threshold() {
    let rig = rig().await;
    let (source, evaluations) = manager_asked_for_status(&rig, "falling-checkpoint").await;

    // A fresh harness session: a newer status no longer hands the Manager off.
    let doc = rig.core.doc_host.open(&source).unwrap();
    doc.doc().clear_context_usage().unwrap();
    doc.doc().update_context_usage(Some(40), Some(100)).unwrap();
    publish_manager_status(&rig.core, &rig.client, &source, "falling-checkpoint-status").await;
    let judged = evaluations.count();
    continue_chat(&rig, &source, "falling-low", "Work at low usage").await.unwrap();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Work at low usage")), "low usage turn").await;
    settle(&rig, &source).await;
    evaluations.wait_for_more_than(judged, "the low usage turn to be judged").await;
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()), "a stale checkpoint must not hand off a small context");
    assert!(!checkpoint_records(&rig.root).contains_key(&source));

    // Climbing again is asked about again.
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(85), Some(100)).unwrap();
    continue_chat(&rig, &source, "falling-high", "Work at high usage").await.unwrap();
    wait_for(|| status_nudges(&rig.mock) == 2, "second status request after the context fell").await;
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_manager_the_harness_compacted_after_the_status_request_hands_off_without_one() {
    let rig = rig().await;
    let (source, _) = manager_asked_for_status(&rig, "compacted-checkpoint").await;

    // The CLI compacted mid-turn: usage falls, the session's peak stays.
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(20), Some(100)).unwrap();
    continue_chat(&rig, &source, "compacted-low", "Work after compaction").await.unwrap();
    wait_for(|| manager_chat(&rig).is_some_and(|chat| chat != source), "successor after the compaction").await;
    // With no status published, the successor's prompt quotes the source's
    // transcript, request included: count only what the source's session was asked.
    let turns = rig.mock.turns();
    let runs = rig.mock.runs();
    let session = runs.iter().find(|run| run.prompt.contains("Start managing")).map(|run| run.session_id.clone()).unwrap();
    let asked = turns.iter()
        .filter(|turn| runs[turn.run_index].session_id == session)
        .filter(|turn| turn.prompt.contains("Your last turn changed state"))
        .count();
    assert_eq!(asked, 1, "no second status request");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resume_answered_with_a_fresh_session_drops_the_old_peak() {
    let rig = rig().await;
    let chat = settled_manager(&rig).await;
    let peak = || rig.core.doc_host.open(&chat).unwrap().doc().context_peak();
    let compacted = || {
        let doc = rig.core.doc_host.open(&chat).unwrap();
        // Below the status threshold, so the Manager is never asked or handed off.
        doc.doc().update_context_usage(Some(70), Some(100)).unwrap();
        doc.doc().update_context_usage(Some(20), Some(100)).unwrap();
    };

    // Resumed into the same session: the peak is still that session's.
    crash_turn(&rig, &chat, "[crash] same session").await;
    compacted();
    steer(&rig, &chat, "resumed same");
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("resumed same")), "the resumed turn").await;
    settle(&rig, &chat).await;
    let same = follow_up_run(&rig, "resumed same");
    assert_eq!(same.resume.as_deref(), Some(same.session_id.as_str()));
    assert_eq!(peak(), Some(70));

    // The harness fell back to a fresh session: nothing of the old one counts.
    crash_turn(&rig, &chat, "[crash] fresh session").await;
    rig.mock.set_fresh_on_resume(true);
    steer(&rig, &chat, "resumed fresh");
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("resumed fresh")), "the fresh turn").await;
    settle(&rig, &chat).await;
    let fresh = follow_up_run(&rig, "resumed fresh");
    assert!(fresh.resume.is_some_and(|resume| resume != fresh.session_id));
    assert_eq!(peak(), None);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_checkpoint_of_a_chat_that_lost_the_role_without_archiving_is_pruned() {
    let rig = rig().await;
    let (source, _) = manager_asked_for_status(&rig, "role-lost-checkpoint").await;
    // A manual hand-off that keeps the old chat: it never completes another
    // turn as the Manager, so nothing else would clear its record.
    let successor = launch(&rig, &params(&rig, "role-lost-successor", "Take over")).await.unwrap().chat_id;
    rig.core.workspace.rotate_standing_role_for_chat(&source, &successor).unwrap();
    rig.core.workspace.set_chat_archived(&source, false).unwrap();
    wait_for(|| !checkpoint_records(&rig.root).contains_key(&source), "record of the chat that lost the role pruned").await;
    assert!(!rig.core.workspace.chat(&source).unwrap().unwrap().archived);
    assert_eq!(manager_chat(&rig).as_deref(), Some(successor.as_str()));
    rig.core.shutdown().await;
}

/// The Manager's child is warm: a prompt sent while it is parked, or a message
/// sent during a turn, goes through its mailbox and marks the chat working at
/// once. A hand-off must not rotate the role while such a message is still
/// to run, and the message must run once.
#[tokio::test(flavor = "multi_thread")]
async fn manager_hand_off_waits_for_a_message_steered_into_its_live_turn() {
    let rig = rig().await;
    let (source, _) = manager_asked_for_status(&rig, "warm-steer-live").await;
    rig.mock.hold_matching(Some("Live work"));
    continue_chat(&rig, &source, "warm-live", "Live work").await.unwrap();
    wait_for_prompt(&rig, "Live work", "live turn").await;
    // A newer status is there, so the next completed turn hands off.
    publish_manager_status(&rig.core, &rig.client, &source, "warm-live-status").await;
    rig.client.call(methods::QUEUE_MESSAGE, json!({
        "chatId": source, "messageId": "warm-live-steer", "text": "Steered mid-turn",
        "attachments": [], "holdForTurnEnd": false,
    })).await.unwrap();
    rig.mock.hold_matching(None);
    rig.mock.release();

    wait_for(|| manager_chat(&rig).is_some_and(|chat| chat != source), "successor after the steered turn").await;
    let successor = manager_chat(&rig).unwrap();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("checkpoint evidence")), "successor status").await;
    let turns = rig.mock.turns();
    let steered = turns.iter().position(|turn| turn.prompt.contains("Steered mid-turn")).expect("the steered message ran");
    let successor_turn = turns.iter().position(|turn| turn.prompt.contains("checkpoint evidence")).unwrap();
    assert!(steered < successor_turn, "the hand-off came before the steered message ran: {turns:?}");
    let live = turns.iter().position(|turn| turn.prompt.contains("Live work")).unwrap();
    assert_eq!(turns[steered].run_index, turns[live].run_index, "the steered message ran on the Manager's own run");
    assert_ne!(turns[steered].run_index, turns[successor_turn].run_index);
    settle(&rig, &successor).await;
    assert_eq!(rig.mock.turns().iter().filter(|turn| turn.prompt.contains("Steered mid-turn")).count(), 1);
    assert!(rig.core.doc_host.open(&source).unwrap().doc().read_queue().unwrap().is_empty());
    rig.core.shutdown().await;
}

/// A message reaches the Manager's warm child after the hand-off intent was
/// saved but before the attempt starts. Whoever runs it, it runs once, and
/// one successor is started.
#[tokio::test(flavor = "multi_thread")]
async fn message_sent_after_the_hand_off_intent_is_saved_runs_once() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

    let rig = rig().await;
    let (source, _) = manager_asked_for_status(&rig, "warm-steer-intent").await;
    let block = Arc::new(AtomicBool::new(true));
    let blocking = block.clone();
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, _| {
        event == "automatic_handoff_attempt" && blocking.load(SeqCst)
    })));
    // Cleared on any exit, so a failed assert cannot leave the hook blocking.
    struct ClearHook(Arc<mast_engine::agent_tools::AgentTokens>);
    impl Drop for ClearHook {
        fn drop(&mut self) { self.0.manager_status().set_test_hook(None); }
    }
    let _clear_hook = ClearHook(rig.core.sessions.agent_tokens());
    publish_manager_status(&rig.core, &rig.client, &source, "warm-intent-status").await;
    continue_chat(&rig, &source, "warm-intent-publish", "Publish turn").await.unwrap();
    let intents_path = rig.root.join("data/automatic-manager-handoffs.json");
    wait_for(|| std::fs::read_to_string(&intents_path).is_ok_and(|text| text.contains(&source)), "durable hand-off intent").await;
    settle(&rig, &source).await;
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()), "the blocked attempt has not moved the role off the source");

    rig.client.call(methods::QUEUE_MESSAGE, json!({
        "chatId": source, "messageId": "after-intent-steer", "text": "Sent after the intent",
        "attachments": [], "holdForTurnEnd": false,
    })).await.unwrap();
    block.store(false, SeqCst);
    wait_for(|| manager_chat(&rig).is_some_and(|chat| chat != source), "successor").await;
    let successor = manager_chat(&rig).unwrap();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("checkpoint evidence")), "successor status").await;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Sent after the intent")), "the message to run").await;
    settle(&rig, &source).await;
    settle(&rig, &successor).await;
    wait_for(|| rig.core.doc_host.open(&source).unwrap().doc().read_queue().unwrap().is_empty(), "the source queue to empty").await;
    let turns = rig.mock.turns();
    assert_eq!(turns.iter().filter(|turn| turn.prompt.contains("Sent after the intent")).count(), 1, "{turns:?}");
    assert_eq!(turns.iter().filter(|turn| turn.prompt.contains("checkpoint evidence")).count(), 1);
    rig.core.shutdown().await;
}

#[tokio::test]
async fn automatic_handoff_resumes_frozen_intent_after_transfer_and_restart() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "retry-source", "Start managing")).await.unwrap().chat_id;
    settle(&rig, &source).await;
    rig.core.workspace.change_sidebar_pin(&mast_proto::SidebarPinChange::Pin {
        session_id: source.clone(),
        after: None,
        before: None,
    }).unwrap();
    rig.core.workspace.create_chat_with_parent(
        "retry-worker", Some(SPACE), Some(DEVICE), None, None, Some(source.clone()),
    ).unwrap();
    rig.core.workspace.rename_chat("retry-worker", "Original worker title").unwrap();
    let tokens = rig.core.sessions.agent_tokens();
    tokens.admin().grant(&source, SPACE, None, true);
    let attempts = Arc::new(AtomicUsize::new(0));
    let owner = source.clone();
    tokens.manager_status().set_test_hook(Some(Arc::new(move |event, chat| {
        event == "automatic_handoff_attempt" && chat == owner && attempts.fetch_add(1, SeqCst) > 0
    })));
    rig.core.test_inject_work_item_launch_fault(LaunchStep::WorkersTransferred);

    let threshold = "Original status source turn";
    rig.mock.hold_matching(Some(threshold));
    continue_chat(&rig, &source, "retry-first-turn", threshold).await.unwrap();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains(threshold)), "threshold turn").await;
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    rig.mock.hold_matching(None);
    rig.mock.release();
    wait_for(|| rig.core.workspace.part_done_hand_off_from(&source).is_some(), "durable worker transfer").await;
    let pending = rig.core.workspace.part_done_hand_off_from(&source).unwrap();
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
    assert_eq!(rig.core.workspace.chat("retry-worker").unwrap().unwrap().parent_chat_id.as_deref(), Some(pending.to_chat_id.as_str()));

    // Inputs and role grants can change before the recovery attempt. The
    // successor must still use the original prepared launch and owner.
    rig.core.workspace.rename_chat("retry-worker", "Later worker title").unwrap();
    let intervening_grant = tokens.admin().grant(&source, SPACE, None, false);
    let later_turn = "New source input after transfer with a new operation";
    continue_chat(&rig, &source, "retry-later-turn", later_turn).await.unwrap();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains(later_turn)), "later source turn").await;
    settle(&rig, &source).await;
    assert_eq!(rig.core.workspace.part_done_hand_off_from(&source).unwrap(), pending);
    let report_text = "Hold this report until the exact successor has started";
    let report = rig.core.orchestrator_wakes.report_to_parent("retry-worker", report_text).await.unwrap();
    assert_eq!(report.parent_chat_id, pending.to_chat_id);
    assert_eq!(report.delivery, "queuedForParent");
    let event = rig.core.orchestrator_wakes.status(&pending.to_chat_id).held.into_iter()
        .find(|event| event.report.as_deref() == Some(report_text)).unwrap();

    let Rig { _tmp, core, mock, client, root, item, .. } = rig;
    drop(tokens);
    drop(client);
    core.shutdown().await;
    drop(core);
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(mock.clone()));
    let restarted = EngineCore::assemble(&root.join("data"), Arc::new(registry), HarnessId::Mock, None).unwrap();
    // This test uses a current-thread executor. Install the retry pause
    // before the engine's first spawned task can be polled.
    let (watcher, resume) = restarted.test_start_paused_manager_watcher();
    let client = mast_rpc::memory_client(restarted.rpc_service());
    let deliver = || client.call(methods::WAKE_DELIVER_NOW, json!({ "chatId": pending.to_chat_id }));
    let successor = restarted.doc_host.open(&pending.to_chat_id).unwrap();
    let starts_before = mock.turns().len();
    assert!(restarted.orchestrator_wakes.status(&pending.to_chat_id).held.iter().any(|held| held.id == event.id));

    deliver().await.unwrap();
    let assert_held = || {
        assert!(restarted.orchestrator_wakes.status(&pending.to_chat_id).held.iter().any(|held| held.id == event.id),
            "the worker report must stay held until the automatic handoff commits");
        assert!(!restarted.sessions.has_live_run(&pending.to_chat_id));
        assert_eq!(mock.turns().len(), starts_before);
        assert!(successor.doc().read_queue().unwrap().is_empty());
        let wake_path = root.join("data/orchestrator-wake-events.json");
        let wakes: serde_json::Value = serde_json::from_slice(&std::fs::read(wake_path).unwrap()).unwrap();
        let record = wakes["orchestrators"][&pending.to_chat_id].as_array().unwrap().iter()
            .find(|entry| entry["event"]["id"] == event.id).unwrap();
        assert!(record["message_id"].is_null());
        assert_eq!(record["delivered"], false);
    };
    assert_held();
    restarted.orchestrator_wakes.test_advance_clock(121_000);
    restarted.orchestrator_wakes.evaluate(&pending.to_chat_id, false).await;
    assert_held();

    mock.hold_matching(Some("coordinator hand-off"));
    resume.send(()).unwrap();
    wait_for(|| restarted.workspace.standing_role_chat(mast_proto::StandingRoleKind::Manager, &item).as_deref()
        == Some(pending.to_chat_id.as_str()), "original successor after restart").await;
    let preferences = restarted.workspace.sidebar_preferences_snapshot();
    assert_eq!(preferences.pinned_session_ids, [pending.to_chat_id.clone()]);
    assert!(preferences.local_handoffs.iter().any(|handoff| {
        handoff.source == source && handoff.successor == pending.to_chat_id && handoff.automatic
    }));
    wait_for(|| mock.turns().iter().any(|turn| turn.prompt.contains("coordinator hand-off")),
        "the original successor's first harness start").await;
    let successors = mock.turns().into_iter().filter(|turn| turn.prompt.contains("coordinator hand-off")).collect::<Vec<_>>();
    assert_eq!(successors.len(), 1);
    assert!(successors[0].prompt.contains("Original worker title"));
    assert!(!successors[0].prompt.contains("Later worker title"));
    assert!(!successors[0].prompt.contains(later_turn));
    let tokens = restarted.sessions.agent_tokens();
    assert_eq!(tokens.admin().live(&source), Some(intervening_grant));
    assert!(tokens.admin().live(&pending.to_chat_id).is_none());
    assert!(restarted.workspace.chat(&source).unwrap().unwrap().archived);
    assert_eq!(mock.turns().len(), starts_before + 1);
    assert!(mock.turns().iter().all(|turn| !turn.prompt.contains(report_text)));
    mock.hold_matching(None);
    mock.release();
    wait_for(|| restarted.sessions.session_status(&pending.to_chat_id).is_some_and(|status|
        status.status == mast_proto::SessionStatus::Idle), "successor first turn to settle").await;
    deliver().await.unwrap();
    wait_for(|| mock.turns().iter().any(|turn| turn.prompt.contains(report_text)), "released wake to start").await;
    deliver().await.unwrap();
    let turns = mock.turns();
    assert_eq!(turns.len(), starts_before + 2);
    assert!(turns[starts_before].prompt.contains("coordinator hand-off"));
    assert!(turns[starts_before + 1].prompt.contains(report_text));
    watcher.cancel();
    restarted.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn automatic_handoff_retries_rejected_first_turn_on_same_successor() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "rejected-source", "Start managing")).await.unwrap().chat_id;
    settle(&rig, &source).await;
    let reject = Arc::new(AtomicBool::new(true));
    let rejecting = reject.clone();
    let tokens = rig.core.sessions.agent_tokens();
    tokens.manager_status().set_test_hook(Some(Arc::new(move |event, _| {
        event == "automatic_handoff_turn_reject" && rejecting.load(SeqCst)
    })));
    let threshold = "Threshold with a rejected successor";
    rig.mock.hold_matching(Some(threshold));
    continue_chat(&rig, &source, "rejected-trigger", threshold).await.unwrap();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains(threshold)), "rejection threshold").await;
    let handle = rig.core.doc_host.open(&source).unwrap();
    handle.doc().update_context_usage(Some(92), Some(100)).unwrap();
    rig.mock.hold_matching(None);
    rig.mock.release();
    wait_for(|| handle.doc().read_entries().unwrap().iter().any(|entry| entry.parts.iter()
        .any(|part| matches!(part, mast_doc::MessagePart::Text { text, .. } if text.contains("first turn was rejected")))),
        "visible rejected successor notice").await;
    let pending = rig.core.workspace.part_done_hand_off_from(&source).unwrap();
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
    reject.store(false, SeqCst);
    wait_for(|| manager_chat(&rig).as_deref() == Some(pending.to_chat_id.as_str()), "same successor to take the role").await;
    tokens.manager_status().set_test_hook(None);
    let successor = rig.core.doc_host.open(&pending.to_chat_id).unwrap();
    let commands = successor.doc().read_commands().unwrap();
    assert!(commands.iter().any(|command| command.status == mast_doc::SessionCommandStatus::Rejected));
    assert!(commands.iter().any(|command| command.status == mast_doc::SessionCommandStatus::Applied));
    let logical_message = derive_id(&pending.operation_id, roles::MESSAGE);
    assert_eq!(successor.doc().read_entries().unwrap().iter().filter(|entry| entry.id == logical_message).count(), 1);
    // The role commits when the successor's command is applied; the harness
    // records the turn once the spawned driver starts it.
    let hand_off_turns = || rig.mock.turns().iter().filter(|turn| turn.prompt.contains("coordinator hand-off")).count();
    wait_for(|| hand_off_turns() >= 1, "the successor's hand-off turn to start").await;
    assert_eq!(hand_off_turns(), 1);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn automatic_handoff_parks_when_a_manual_handoff_changes_the_owner() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "parked-intent-source", "Start managing")).await.unwrap().chat_id;
    settle(&rig, &source).await;
    let tokens = rig.core.sessions.agent_tokens();
    tokens.manager_status().set_test_hook(Some(Arc::new(|event, _| event == "automatic_handoff_attempt")));
    let threshold = "Prepare the automatic intent";
    rig.mock.hold_matching(Some(threshold));
    continue_chat(&rig, &source, "parked-intent-trigger", threshold).await.unwrap();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains(threshold)), "prepared threshold turn").await;
    let handle = rig.core.doc_host.open(&source).unwrap();
    handle.doc().update_context_usage(Some(92), Some(100)).unwrap();
    rig.mock.hold_matching(None);
    rig.mock.release();
    let intents_path = rig.root.join("data/automatic-manager-handoffs.json");
    wait_for(|| intents_path.is_file(), "on-disk automatic intent before reservation").await;

    let operation = "manual-operation-after-intent";
    rig.client.call(methods::HAND_OFF_ORCHESTRATOR, json!({
        "chatId": source, "summary": "Choose the manual successor", "operationId": operation, "archive": true
    })).await.unwrap();
    let manual = derive_id(operation, roles::CHAT);
    wait_for(|| manager_chat(&rig).as_deref() == Some(manual.as_str()), "manual successor").await;
    tokens.manager_status().set_test_hook(None);
    wait_for(|| handle.doc().read_entries().unwrap().iter().any(|entry| entry.parts.iter()
        .any(|part| matches!(part, mast_doc::MessagePart::Text { text, .. } if text.contains("Automatic handoff paused")))),
        "stale automatic intent to park visibly").await;
    assert_eq!(manager_chat(&rig).as_deref(), Some(manual.as_str()));
    // The source no longer owns the role, so the parked intent can never
    // finish. The watcher parks it, then clears it on its next pass.
    wait_for(|| std::fs::read(&intents_path).ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<serde_json::Value>>(&bytes).ok())
        .is_some_and(|intents| intents.is_empty()),
        "stale parked intent cleared once the source lost the role").await;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("coordinator hand-off")),
        "manual successor to start its handoff turn").await;
    assert_eq!(rig.mock.turns().iter().filter(|turn| turn.prompt.contains("coordinator hand-off")).count(), 1);
    rig.core.shutdown().await;
}

/// A Manager (with one Worker) whose automatic hand-off failed right after
/// `fault`: the role is reserved for the successor and the Worker moved to
/// it. The first attempt runs; later ones wait while `permits` is 0, each
/// permit letting one more through.
async fn interrupted_automatic_handoff(
    rig: &Rig, tag: &str, fault: LaunchStep, parent: Option<&str>,
) -> (String, String, mast_proto::PendingStandingHandOff, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

    let source = launch(rig, &manager_params(rig, &format!("{tag}-source"), "Start managing")).await.unwrap().chat_id;
    settle(rig, &source).await;
    if let Some(parent) = parent {
        rig.core.workspace.create_chat_with_parent(parent, Some(SPACE), Some(DEVICE), None, None, None).unwrap();
        assert!(rig.core.workspace.set_chat_parent(&source, Some(parent), "test", 1).unwrap());
    }
    let worker = format!("{tag}-worker");
    rig.core.workspace.create_chat_with_parent(&worker, Some(SPACE), Some(DEVICE), None, None, Some(source.clone())).unwrap();
    let permits = Arc::new(AtomicUsize::new(0));
    let first = Arc::new(AtomicBool::new(true));
    let (gate, owner) = (permits.clone(), source.clone());
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, chat| {
        if event != "automatic_handoff_attempt" || chat != owner || first.swap(false, SeqCst) {
            return false;
        }
        gate.try_update(SeqCst, SeqCst, |left| left.checked_sub(1)).is_err()
    })));
    rig.core.test_inject_work_item_launch_fault(fault);
    let threshold = format!("Threshold turn for {tag}");
    rig.mock.hold_matching(Some(threshold.as_str()));
    continue_chat(rig, &source, &format!("{tag}-trigger"), &threshold).await.unwrap();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains(&threshold)), "threshold turn").await;
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    rig.mock.hold_matching(None);
    rig.mock.release();
    wait_for(|| rig.core.workspace.part_done_hand_off_from(&source).is_some(), "the reserved, part-done hand-off").await;
    let pending = rig.core.workspace.part_done_hand_off_from(&source).unwrap();
    assert_eq!(manager_chat(rig).as_deref(), Some(source.as_str()));
    assert_eq!(rig.core.workspace.chat(&worker).unwrap().unwrap().parent_chat_id.as_deref(), Some(pending.to_chat_id.as_str()));
    (source, worker, pending, permits)
}

fn saved_intents(rig: &Rig) -> Vec<Value> {
    std::fs::read(rig.root.join("data/automatic-manager-handoffs.json")).ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<Value>>(&bytes).ok())
        .unwrap_or_default()
}

fn transcript_has(rig: &Rig, chat: &str, needle: &str) -> bool {
    rig.core.doc_host.open(chat).unwrap().doc().read_entries().unwrap().iter().any(|entry| entry.parts.iter()
        .any(|part| matches!(part, mast_doc::MessagePart::Text { text, .. } if text.contains(needle))))
}

// Regression (07c92b4e): the 1 s settle race. The successor's first turn
// started more than 1 s after it was queued, so the launch returned Queued;
// the retry waited for a quiet source, and the user kept the old Manager busy,
// so the commit never ran and the successor worked without the scope.
#[tokio::test(flavor = "multi_thread")]
async fn automatic_handoff_gives_the_scope_to_a_successor_that_started_after_the_settle() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "late-start-source", "Start managing")).await.unwrap().chat_id;
    settle(&rig, &source).await;
    let worker = "late-start-worker";
    rig.core.workspace.create_chat_with_parent(worker, Some(SPACE), Some(DEVICE), None, None, Some(source.clone())).unwrap();
    // Every chat but the source dispatches late while `late` is set.
    let late = Arc::new(AtomicBool::new(true));
    let (holding, owner) = (late.clone(), source.clone());
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, chat| {
        event == "hold_command_drain" && chat != owner && holding.load(SeqCst)
    })));
    let threshold = "Threshold turn for the late successor";
    rig.mock.hold_matching(Some(threshold));
    continue_chat(&rig, &source, "late-start-trigger", threshold).await.unwrap();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains(threshold)), "threshold turn").await;
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    rig.mock.hold_matching(None);
    rig.mock.release();
    wait_for(|| rig.core.workspace.part_done_hand_off_from(&source).is_some(), "the reserved, part-done hand-off").await;
    let successor = rig.core.workspace.part_done_hand_off_from(&source).unwrap().to_chat_id;
    // Past the launch's 1 s settle: it has returned Queued without committing.
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
    // The user keeps the old Manager busy, as on the real desktop, and queues
    // one more message behind its running turn.
    let busy = "The user keeps talking to the old Manager";
    rig.mock.hold_matching(Some(busy));
    continue_chat(&rig, &source, "late-start-busy", busy).await.unwrap();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains(busy)), "busy source turn").await;
    let queued = "Queued behind the old Manager's busy turn";
    rig.client.call(methods::QUEUE_MESSAGE, json!({
        "chatId": source, "messageId": "late-start-queued", "text": queued, "attachments": [], "holdForTurnEnd": true,
    })).await.unwrap();
    // Let any retry begun before the source got busy finish its settle.
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
    // Now the successor's first turn starts, well after it was queued.
    late.store(false, SeqCst);
    rig.core.doc_host.kick_drains();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("coordinator hand-off")),
        "the successor's late first turn").await;
    // The wait for the busy source is bounded: the scope moves anyway.
    wait_for(|| manager_chat(&rig).as_deref() == Some(successor.as_str()), "the started successor to take the role").await;
    let source_row = rig.core.workspace.chat(&source).unwrap().unwrap();
    assert!(source_row.archived, "the source is retired in the commit itself");
    assert!(rig.core.workspace.part_done_hand_off_from(&source).is_none());
    assert_eq!(rig.core.workspace.chat(worker).unwrap().unwrap().parent_chat_id.as_deref(), Some(successor.as_str()));
    publish_manager_status(&rig.core, &rig.client, &successor, "late-start-successor-status").await;
    rig.mock.hold_matching(None);
    rig.mock.release();
    // Sent to the busy source just before the commit: forwarded to the
    // successor, which answers it once; the source neither loses nor runs it.
    wait_for(|| transcript_has(&rig, &successor, queued), "the queued message to reach the successor").await;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains(queued)), "the successor to run it").await;
    settle(&rig, &successor).await;
    assert_eq!(rig.mock.turns().iter().filter(|turn| turn.prompt.contains(queued)).count(), 1);
    assert!(rig.core.doc_host.open(&source).unwrap().doc().read_queue().unwrap().is_empty());
    wait_for(|| saved_intents(&rig).is_empty(), "the intent to clear").await;
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(None);
    rig.core.shutdown().await;
}

/// A Manager under `old_parent`, whose automatic hand-off stopped after
/// moving its Worker, restarted with the intent parked.
async fn restart_with_parked_intent(rig: Rig) -> Rig {
    let Rig { _tmp, core, mock, client, root, repo, item } = rig;
    drop(client);
    core.shutdown().await;
    drop(core);
    let path = root.join("data/automatic-manager-handoffs.json");
    let mut intents: Vec<Value> = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(intents.len(), 1);
    intents[0]["parked"] = json!(true);
    std::fs::write(&path, serde_json::to_vec(&intents).unwrap()).unwrap();
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(mock.clone()));
    let core = EngineCore::assemble(&root.join("data"), Arc::new(registry), HarnessId::Mock, None).unwrap();
    let client = mast_rpc::memory_client(core.rpc_service());
    Rig { _tmp, core, mock, client, root, repo, item }
}

// Regression (07c92b4e): a parked intent whose successor moved with its
// source's parent (that parent handed off) failed forever on the parent check
// of the launch it froze.
#[tokio::test(flavor = "multi_thread")]
async fn parked_automatic_handoff_resumes_after_its_parent_handed_off() {
    let rig = rig().await;
    mark_project(&rig).await;
    let (source, worker, pending, _permits) =
        interrupted_automatic_handoff(&rig, "moved-successor", LaunchStep::WorkersTransferred, Some("moved-old-parent")).await;
    let successor = pending.to_chat_id.clone();
    assert_eq!(rig.core.workspace.chat(&successor).unwrap().unwrap().parent_chat_id.as_deref(), Some("moved-old-parent"));
    // The Manager's parent hands off: its children (the Manager and the
    // reserved successor) move to the new parent.
    rig.core.workspace.create_chat_with_parent("moved-new-parent", Some(SPACE), Some(DEVICE), None, None, None).unwrap();
    rig.core.workspace.hand_off_chat_children("moved-old-parent", "moved-new-parent", "moved-old-parent", 2).unwrap();
    rig.core.workspace.set_chat_archived("moved-old-parent", true).unwrap();
    assert_eq!(rig.core.workspace.chat(&successor).unwrap().unwrap().parent_chat_id.as_deref(), Some("moved-new-parent"));

    let rig = restart_with_parked_intent(rig).await;
    wait_for(|| manager_chat(&rig).as_deref() == Some(successor.as_str()), "the parked intent to resume").await;
    assert!(rig.core.workspace.chat(&source).unwrap().unwrap().archived);
    assert_eq!(rig.core.workspace.chat(&successor).unwrap().unwrap().parent_chat_id.as_deref(), Some("moved-new-parent"));
    assert_eq!(rig.core.workspace.chat(&worker).unwrap().unwrap().parent_chat_id.as_deref(), Some(successor.as_str()));
    publish_manager_status(&rig.core, &rig.client, &successor, "moved-successor-status").await;
    wait_for(|| saved_intents(&rig).is_empty(), "the intent to clear").await;
    rig.core.shutdown().await;
}

// The parent re-derived at resume is the only move accepted: a successor put
// under an unrelated chat is refused, and the parked intent is then cancelled
// whole instead of left holding the role.
#[tokio::test(flavor = "multi_thread")]
async fn parked_automatic_handoff_refuses_a_successor_moved_elsewhere() {
    let rig = rig().await;
    mark_project(&rig).await;
    let (source, worker, pending, _permits) =
        interrupted_automatic_handoff(&rig, "stray-successor", LaunchStep::WorkersTransferred, Some("stray-parent")).await;
    let successor = pending.to_chat_id.clone();
    rig.core.workspace.create_chat_with_parent("stray-elsewhere", Some(SPACE), Some(DEVICE), None, None, None).unwrap();
    assert!(rig.core.workspace.set_chat_parent(&successor, Some("stray-elsewhere"), "test", 2).unwrap());

    let rig = restart_with_parked_intent(rig).await;
    wait_for(|| transcript_has(&rig, &source, "was cancelled"), "the refused intent to be cancelled").await;
    assert!(transcript_has(&rig, &source, &format!("Chat {source} holds the Manager role")));
    assert!(transcript_has(&rig, &source, "another parent"));
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
    assert!(!rig.core.workspace.chat(&source).unwrap().unwrap().archived);
    assert!(rig.core.workspace.chat(&successor).unwrap().unwrap().archived);
    assert_eq!(rig.core.workspace.chat(&worker).unwrap().unwrap().parent_chat_id.as_deref(), Some(source.as_str()));
    wait_for(|| saved_intents(&rig).is_empty(), "the intent to clear").await;
    rig.core.shutdown().await;
}

// Regression (07c92b4e): a parked intent that cannot finish (its successor was
// archived) held the role reservation forever and blocked every hand-off.
#[tokio::test(flavor = "multi_thread")]
async fn parked_automatic_handoff_that_cannot_finish_is_cancelled_visibly() {
    use std::sync::atomic::Ordering::SeqCst;

    let rig = rig().await;
    mark_project(&rig).await;
    let (source, worker, pending, permits) =
        interrupted_automatic_handoff(&rig, "dead-successor", LaunchStep::WorkersTransferred, None).await;
    let successor = pending.to_chat_id.clone();
    rig.core.workspace.set_chat_archived(&successor, true).unwrap();
    permits.store(usize::MAX, SeqCst);
    wait_for(|| transcript_has(&rig, &source, "was cancelled"), "a visible cancellation notice").await;
    assert!(transcript_has(&rig, &source, "Automatic handoff paused"));
    assert!(transcript_has(&rig, &source, &format!("Chat {source} holds the Manager role")));
    wait_for(|| saved_intents(&rig).is_empty(), "the intent to clear").await;
    // Whole: the source keeps the role with no reservation and its Worker.
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
    let role = rig.core.workspace.standing_role_of_chat(&source).unwrap();
    assert!(rig.core.workspace.pending_standing_hand_off(role.role, &role.scope_item_id).is_none());
    assert!(rig.core.workspace.part_done_hand_off_from(&source).is_none());
    assert!(!rig.core.workspace.chat(&source).unwrap().unwrap().archived);
    assert!(rig.core.workspace.chat(&successor).unwrap().unwrap().archived);
    assert_eq!(rig.core.workspace.chat(&worker).unwrap().unwrap().parent_chat_id.as_deref(), Some(source.as_str()));
    publish_manager_status(&rig.core, &rig.client, &source, "dead-successor-source-status").await;
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(None);
    // And it can hand off again.
    let next = hand_off_by_hand(&rig, &source, "dead-successor-next").await;
    assert_eq!(rig.core.workspace.chat(&worker).unwrap().unwrap().parent_chat_id.as_deref(), Some(next.as_str()));
    wait_for(|| rig.core.workspace.chat(&source).unwrap().unwrap().archived, "the source to be retired").await;
    rig.core.shutdown().await;
}

// Regression (07c92b4e): the user's manual hand-off was refused while a parked
// automatic intent held the reservation.
#[tokio::test(flavor = "multi_thread")]
async fn manual_handoff_replaces_a_parked_automatic_handoff() {
    use std::sync::atomic::Ordering::SeqCst;

    let rig = rig().await;
    mark_project(&rig).await;
    let (source, worker, pending, permits) =
        interrupted_automatic_handoff(&rig, "replaced-intent", LaunchStep::WorkersTransferred, None).await;
    let automatic = pending.to_chat_id.clone();
    // One more attempt: it conflicts and parks, and the watcher is held off
    // the retry so only the manual hand-off can act on the parked intent.
    rig.core.workspace.set_chat_archived(&automatic, true).unwrap();
    permits.store(1, SeqCst);
    wait_for(|| saved_intents(&rig).first().is_some_and(|intent| intent["parked"] == json!(true)), "the intent to park").await;
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));

    let manual = hand_off_by_hand(&rig, &source, "replaced-intent-manual").await;
    assert_ne!(manual, automatic);
    assert!(transcript_has(&rig, &source, &format!("a manual hand-off to chat {manual} replaced it")));
    assert!(saved_intents(&rig).is_empty());
    assert_eq!(rig.core.workspace.chat(&worker).unwrap().unwrap().parent_chat_id.as_deref(), Some(manual.as_str()));
    wait_for(|| rig.core.workspace.chat(&source).unwrap().unwrap().archived, "the source to be retired").await;
    publish_manager_status(&rig.core, &rig.client, &manual, "replaced-intent-status").await;
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(None);
    rig.core.shutdown().await;
}

// The refusal path: a manual hand-off during an automatic one still in flight
// is refused and changes nothing; the automatic one then finishes whole.
#[tokio::test(flavor = "multi_thread")]
async fn manual_handoff_refused_during_a_live_automatic_handoff_leaves_no_half_state() {
    use std::sync::atomic::Ordering::SeqCst;

    let rig = rig().await;
    mark_project(&rig).await;
    let (source, worker, pending, permits) =
        interrupted_automatic_handoff(&rig, "refused-manual", LaunchStep::WorkersTransferred, None).await;
    let operation = "refused-manual-op";
    let refused = rig.client.call(methods::HAND_OFF_ORCHESTRATOR, json!({
        "chatId": source, "summary": "Continue managing", "archive": true, "operationId": operation,
    })).await.unwrap_err();
    assert!(refused.to_string().contains("already in progress"), "{refused}");
    assert!(rig.core.workspace.chat(&derive_id(operation, roles::CHAT)).unwrap().is_none());
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
    assert_eq!(rig.core.workspace.part_done_hand_off_from(&source), Some(pending.clone()));
    assert!(!rig.core.workspace.chat(&source).unwrap().unwrap().archived);
    assert_eq!(rig.core.workspace.chat(&worker).unwrap().unwrap().parent_chat_id.as_deref(), Some(pending.to_chat_id.as_str()));
    assert!(saved_intents(&rig).first().is_some_and(|intent| intent["parked"] != json!(true)));
    permits.store(usize::MAX, SeqCst);
    wait_for(|| manager_chat(&rig).as_deref() == Some(pending.to_chat_id.as_str()), "the automatic hand-off to finish").await;
    wait_for(|| rig.core.workspace.chat(&source).unwrap().unwrap().archived, "the source to be retired").await;
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(None);
    rig.core.shutdown().await;
}

// C42: an automatic hand-off whose successor was archived (not yet parked)
// can never finish; a manual hand-off replaces it instead of conflicting.
#[tokio::test(flavor = "multi_thread")]
async fn manual_handoff_replaces_an_automatic_handoff_whose_successor_is_dead() {
    let rig = rig().await;
    mark_project(&rig).await;
    let (source, worker, pending, _permits) =
        interrupted_automatic_handoff(&rig, "dead-auto", LaunchStep::WorkersTransferred, None).await;
    let automatic = pending.to_chat_id.clone();
    rig.core.workspace.set_chat_archived(&automatic, true).unwrap();
    assert!(saved_intents(&rig).first().is_some_and(|intent| intent["parked"] != json!(true)));

    let manual = hand_off_by_hand(&rig, &source, "dead-auto-manual").await;
    assert_ne!(manual, automatic);
    assert!(transcript_has(&rig, &source, &format!("a manual hand-off to chat {manual} replaced it")));
    assert_eq!(rig.core.workspace.chat(&worker).unwrap().unwrap().parent_chat_id.as_deref(), Some(manual.as_str()));
    wait_for(|| rig.core.workspace.chat(&source).unwrap().unwrap().archived, "the source to be retired").await;
    publish_manager_status(&rig.core, &rig.client, &manual, "dead-auto-status").await;
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(None);
    rig.core.shutdown().await;
}

// C42: a manual hand-off that failed, and whose reserved successor was then
// archived, is retried with a new key: a fresh attempt starts, the old
// reservation is released and the Workers follow the new successor.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_manual_handoff_is_retried_with_a_new_key() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "failed-manual-manager", "Start managing")).await.unwrap().chat_id;
    settle(&rig, &source).await;
    let worker = "failed-manual-worker";
    rig.core.workspace.create_chat_with_parent(worker, Some(SPACE), Some(DEVICE), None, None, Some(source.clone())).unwrap();
    let failed_op = "failed-manual-first";
    rig.core.test_inject_work_item_launch_fault(LaunchStep::WorkersTransferred);
    assert!(rig.client.call(methods::HAND_OFF_ORCHESTRATOR, json!({
        "chatId": source, "summary": "First attempt", "operationId": failed_op, "archive": true,
    })).await.is_err());
    let failed = derive_id(failed_op, roles::CHAT);
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
    // The reserved successor is gone for good (the user archived it).
    if rig.core.workspace.chat(&failed).unwrap().is_some() {
        rig.core.workspace.set_chat_archived(&failed, true).unwrap();
    }

    let fresh = hand_off_by_hand(&rig, &source, "failed-manual-second").await;
    assert_ne!(fresh, failed);
    assert_eq!(fresh, derive_id("failed-manual-second", roles::CHAT));
    assert_eq!(rig.core.workspace.chat(worker).unwrap().unwrap().parent_chat_id.as_deref(), Some(fresh.as_str()));
    let role = rig.core.workspace.standing_role_of_chat(&fresh).unwrap();
    assert!(rig.core.workspace.pending_standing_hand_off(role.role, &role.scope_item_id).is_none());
    wait_for(|| rig.core.workspace.chat(&source).unwrap().unwrap().archived, "the source to be retired").await;
    rig.core.shutdown().await;
}

// C42: the Hand Off dialog retries with the same key while its inputs are
// unchanged. Once the reserved successor of that key is archived, the same
// key recovers with a fresh attempt instead of reporting the dead one, and a
// later retry with that key replays the new successor.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_manual_handoff_is_retried_with_the_same_key() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "same-key-manager", "Start managing")).await.unwrap().chat_id;
    settle(&rig, &source).await;
    let worker = "same-key-worker";
    rig.core.workspace.create_chat_with_parent(worker, Some(SPACE), Some(DEVICE), None, None, Some(source.clone())).unwrap();
    let op = "same-key-handoff";
    rig.core.test_inject_work_item_launch_fault(LaunchStep::WorkersTransferred);
    assert!(rig.client.call(methods::HAND_OFF_ORCHESTRATOR, json!({
        "chatId": source, "summary": "Continue managing", "operationId": op, "archive": true,
    })).await.is_err());
    let failed = derive_id(op, roles::CHAT);
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
    if rig.core.workspace.chat(&failed).unwrap().is_some() {
        rig.core.workspace.set_chat_archived(&failed, true).unwrap();
    }

    let fresh = hand_off_by_hand(&rig, &source, op).await;
    assert_ne!(fresh, failed, "the dead successor is never reported as the result");
    assert!(!rig.core.workspace.chat(&fresh).unwrap().unwrap().archived);
    assert_eq!(rig.core.workspace.chat(worker).unwrap().unwrap().parent_chat_id.as_deref(), Some(fresh.as_str()));
    let role = rig.core.workspace.standing_role_of_chat(&fresh).unwrap();
    assert!(rig.core.workspace.pending_standing_hand_off(role.role, &role.scope_item_id).is_none());

    // The same key again replays the new successor and starts nothing.
    let count = chat_count(&rig);
    let replay = rig.client.call(methods::HAND_OFF_ORCHESTRATOR, json!({
        "chatId": source, "summary": "Continue managing", "operationId": op, "archive": true,
    })).await.unwrap();
    assert_eq!(replay["chatId"], fresh.as_str());
    assert_eq!(chat_count(&rig), count);
    rig.core.shutdown().await;
}

// The agent tool path of the test above: once the same key's fresh attempt
// took the role, the handed-off source may still replay that key, and gets
// the recovery successor; any other call is refused.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_hand_off_retried_after_its_successor_died_replays_the_recovery_successor() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "agent-same-key-manager", "Start managing")).await.unwrap().chat_id;
    settle(&rig, &source).await;
    let key = "agent-same-key";
    let lease = rig.core.sessions.agent_tokens().mint(&source, key, SPACE, &rig.core.device_id);
    let args = json!({ "summary": "Continue managing", "idempotencyKey": key });
    rig.core.test_inject_work_item_launch_fault(LaunchStep::WorkersTransferred);
    assert!(call_tool(&rig, lease.token(), "hand_off_orchestrator", args.clone()).await.is_err());
    let failed = derive_id(&mast_proto::agent_tools::operation_id(&source, key), roles::CHAT);
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
    if rig.core.workspace.chat(&failed).unwrap().is_some() {
        rig.core.workspace.set_chat_archived(&failed, true).unwrap();
    }

    let reply = call_tool(&rig, lease.token(), "hand_off_orchestrator", args.clone()).await.unwrap();
    let fresh = reply["chatId"].as_str().unwrap().to_owned();
    assert_ne!(fresh, failed, "a fresh attempt makes the successor");
    wait_for(|| manager_chat(&rig).as_deref() == Some(fresh.as_str()), "the recovery successor to hold the role").await;
    settle(&rig, &fresh).await;
    assert_eq!(rig.core.workspace.superseded_by(&source).as_deref(), Some(fresh.as_str()));

    let count = chat_count(&rig);
    let replay = call_tool(&rig, lease.token(), "hand_off_orchestrator", args).await.expect("the same key replays");
    assert_eq!(replay["chatId"], fresh.as_str());
    assert_eq!(chat_count(&rig), count, "nothing new starts");
    let refused = call_tool(&rig, lease.token(), "hand_off_orchestrator",
        json!({ "summary": "Again", "idempotencyKey": "agent-other-key" })).await.unwrap_err();
    assert!(refused.contains("handed off"), "{refused}");
    rig.core.shutdown().await;
}

// C42: a hand-off of a chat another hand-off already replaced returns the
// chat that holds the work now, with a message, instead of a conflict, and
// starts nothing. The original key still replays its own result.
#[tokio::test(flavor = "multi_thread")]
async fn a_handoff_of_an_already_replaced_chat_returns_its_successor() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "replaced-source-manager", "Start managing")).await.unwrap().chat_id;
    settle(&rig, &source).await;
    let successor = hand_off_by_hand(&rig, &source, "replaced-source-first").await;
    let count = chat_count(&rig);

    let reply = rig.client.call(methods::HAND_OFF_ORCHESTRATOR, json!({
        "chatId": source, "summary": "Again", "operationId": "replaced-source-second", "archive": true,
    })).await.unwrap();
    assert_eq!(reply["chatId"], successor.as_str());
    let detail = reply["detail"].as_str().unwrap();
    assert!(detail.contains(&format!("Chat {source} was already handed off: chat {successor}")), "{detail}");
    assert!(detail.contains("holds the manager role"), "{detail}");
    assert!(detail.contains("Nothing new was started"), "{detail}");
    assert!(rig.core.workspace.chat(&derive_id("replaced-source-second", roles::CHAT)).unwrap().is_none());
    assert_eq!(chat_count(&rig), count);

    let replay = rig.client.call(methods::HAND_OFF_ORCHESTRATOR, json!({
        "chatId": source, "summary": "Continue managing", "operationId": "replaced-source-first", "archive": true,
    })).await.unwrap();
    assert_eq!(replay["chatId"], successor.as_str());
    assert_eq!(replay["messageId"], derive_id("replaced-source-first", roles::MESSAGE));
    assert_eq!(manager_chat(&rig).as_deref(), Some(successor.as_str()));
    rig.core.shutdown().await;
}

async fn overflow_encoded_handoff_revision(rig: &Rig) {
    use mast_doc::registry::work_outline::KIND_WORK_ITEM_INSTRUCTIONS;

    let effective_entries = || {
        mast_doc::materialize_work_outline(SPACE, &rig.core.workspace.work_outline_inputs(SPACE))
            .effective_instructions(&rig.item)
            .revision_entries()
    };
    let total_chars = |entries: &[mast_proto::InstructionRevisionEntry]| {
        entries
            .iter()
            .map(|entry| entry.text.chars().count())
            .sum::<usize>()
    };
    let baseline_chars = total_chars(&effective_entries());
    let historical = [("op-big-1", 3_600), ("op-big-2", 1_400)];
    for (operation, size) in historical {
        add_item_instruction(rig, operation, "Valid before the historical peer edit").await;
        let id = derive_id(operation, roles::INSTRUCTION);
        let mut row = rig
            .core
            .workspace
            .registry_row(KIND_WORK_ITEM_INSTRUCTIONS, &id)
            .unwrap();
        let mut clock = row.clocks["text"].splitn(3, "-");
        let millis = clock.next().unwrap().parse::<i64>().unwrap();
        let counter = clock.next().unwrap().parse::<u32>().unwrap();
        row.clocks.insert(
            "text".into(),
            mast_doc::registry::encode_hlc(millis, counter + 1, "historical-peer"),
        );
        row.fields.insert("text".into(), json!(r#"""#.repeat(size)));
        assert!(rig.core.workspace.apply_registry_rows(0, vec![row]));
    }
    for n in 0..8 {
        rig.client.call(methods::PROPOSE_DIRECTIVE, json!({
            "spaceId": SPACE, "scope": {"scope": "spaceRoot"}, "kind": "rule",
            "topic": format!("historical.handoff.{n}"), "text": format!("Rule {n} {}", "a".repeat(330)),
            "operationId": format!("historical-handoff-directive-{n}"),
        })).await.unwrap();
    }
    let effective = effective_entries();
    assert_eq!(
        total_chars(&effective),
        baseline_chars + historical.iter().map(|(_, size)| *size).sum::<usize>()
    );
    let role = rig
        .core
        .workspace
        .standing_role(mast_proto::StandingRoleKind::Manager, &rig.item)
        .unwrap();
    let entries = mast_proto::stack_manager_role_entry(effective, Some(&role));
    assert!(
        total_chars(&entries) <= mast_proto::work_outline::limits::MAX_EFFECTIVE_INSTRUCTION_CHARS
    );
    mast_proto::build_revision_body(entries).expect("the otherwise identical v1 envelope fits");
}

async fn restart_manager_handoff_rig(rig: Rig) -> Rig {
    let Rig {
        _tmp,
        core,
        mock,
        client,
        root,
        repo,
        item,
    } = rig;
    drop(client);
    core.shutdown().await;
    drop(core);
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(mock.clone()));
    let core = EngineCore::assemble(
        &root.join("data"),
        Arc::new(registry),
        HarnessId::Mock,
        None,
    )
    .unwrap();
    let client = mast_rpc::memory_client(core.rpc_service());
    Rig {
        _tmp,
        core,
        mock,
        client,
        root,
        repo,
        item,
    }
}

#[tokio::test]
async fn manager_handoff_recovers_legacy_transferred_workers_without_a_saved_turn() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(
        &rig,
        &manager_params(&rig, "legacy-manager", "Start managing"),
    )
    .await
    .unwrap()
    .chat_id;
    settle(&rig, &source).await;
    let operation = "legacy-manual-reservation";
    let successor = derive_id(operation, roles::CHAT);
    for worker in ["legacy-worker", "legacy-reviewer"] {
        rig.core
            .workspace
            .create_chat_with_parent(
                worker,
                Some(SPACE),
                Some(DEVICE),
                None,
                None,
                Some(source.clone()),
            )
            .unwrap();
    }
    rig.core
        .test_inject_work_item_launch_fault(LaunchStep::BindingCaptured);
    let first = rig.client.call(methods::HAND_OFF_ORCHESTRATOR, json!({
        "chatId": source, "summary": "Lost original summary", "operationId": operation, "archive": false,
    })).await;
    assert!(first.is_err());
    let original_config = rig.core.workspace.chat_config(&successor).unwrap();
    let original_binding = rig
        .core
        .workspace
        .chat_execution_binding(&successor)
        .unwrap();
    // The installed format could persist reparenting before the revision and
    // command. Recreate its on-disk boundary using the production wake path.
    rig.core
        .orchestrator_wakes
        .hand_off_orchestrator(&source, &successor, &source)
        .await
        .unwrap();
    rig.core.workspace.persist_registry_now().unwrap();
    assert!(commands(&rig, &successor).is_empty());
    let saved = rig.core.workspace.part_done_hand_off_from(&source).unwrap();
    let report_text = "Legacy report held for the original successor";
    let report = rig
        .core
        .orchestrator_wakes
        .report_to_parent("legacy-reviewer", report_text)
        .await
        .unwrap();
    assert_eq!(report.parent_chat_id, successor);
    assert_eq!(report.delivery, "queuedForParent");

    let rig = restart_manager_handoff_rig(rig).await;
    wait_for(
        || {
            rig.core
                .doc_host
                .open(&source)
                .unwrap()
                .doc()
                .read_entries()
                .unwrap()
                .iter()
                .any(|entry| {
                    entry.parts.iter().any(|part| {
                        matches!(part, mast_doc::MessagePart::Text { text, .. }
            if text.contains(operation) && text.contains("first turn was not saved"))
                    })
                })
        },
        "recovery instructions on the original Manager",
    )
    .await;
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
    let tokens = rig.core.sessions.agent_tokens();
    let successor_lease = tokens.mint(&successor, "legacy-successor", SPACE, DEVICE);
    assert!(
        call_tool(&rig, successor_lease.token(), "work_queue_read", json!({}))
            .await
            .is_err()
    );
    assert!(tokens.admin().live(&successor).is_none());

    // The 92% automatic entry point must identify the saved manual operation
    // even if it captures a different prompt for the same source.
    continue_role_at_context(
        &rig,
        &source,
        "legacy-competing-automatic",
        "Competing automatic attempt",
        92,
    )
    .await;
    wait_for(|| rig.core.doc_host.open(&source).unwrap().doc().read_entries().unwrap().iter()
        .any(|entry| entry.parts.iter().any(|part| matches!(part, mast_doc::MessagePart::Text { text, .. }
            if text.contains("Automatic handoff paused") && text.contains(operation) && text.contains(successor.as_str())))),
        "automatic conflict names the original operation").await;

    overflow_encoded_handoff_revision(&rig).await;
    let retry = json!({
        "chatId": source, "summary": "Recover the saved worker transfer", "operationId": "legacy-reopened-dialog", "archive": true,
    });
    let blocked = rig
        .client
        .call(methods::HAND_OFF_ORCHESTRATOR, retry.clone())
        .await
        .unwrap_err();
    let blocked = outline_error(blocked.to_string());
    assert_eq!(
        blocked.code,
        WorkOutlineErrorCode::LimitExceeded,
        "{blocked:?}"
    );
    assert!(blocked.message.contains("14000") && blocked.message.contains("after encoding"), "{blocked:?}");
    assert_eq!(
        rig.core.workspace.part_done_hand_off_from(&source),
        Some(saved)
    );
    assert!(commands(&rig, &successor).is_empty());
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({
                "op": "archiveWorkItemInstruction",
                "instructionId": derive_id("op-big-2", roles::INSTRUCTION),
                "operationId": "shorten-legacy-manager-instructions",
            }),
        )
        .await
        .unwrap();

    let expected_count = chat_count(&rig);
    let reply = rig
        .client
        .call(methods::HAND_OFF_ORCHESTRATOR, retry.clone())
        .await
        .unwrap();
    assert_eq!(reply["chatId"], successor);
    assert_eq!(reply["messageId"], derive_id(operation, roles::MESSAGE));
    let replay = rig
        .client
        .call(methods::HAND_OFF_ORCHESTRATOR, retry)
        .await
        .unwrap();
    assert_eq!(replay["chatId"], successor);
    assert_eq!(replay["messageId"], reply["messageId"]);
    assert_eq!(chat_count(&rig), expected_count);
    assert_eq!(manager_chat(&rig).as_deref(), Some(successor.as_str()));
    assert_eq!(
        rig.core.workspace.superseded_by(&source).as_deref(),
        Some(successor.as_str())
    );
    assert!(
        !rig.core.workspace.chat(&source).unwrap().unwrap().archived,
        "the original archive choice wins"
    );
    assert_eq!(
        rig.core.workspace.chat_config(&successor).unwrap(),
        original_config
    );
    assert_eq!(
        rig.core
            .workspace
            .chat_execution_binding(&successor)
            .unwrap(),
        original_binding
    );
    for worker in ["legacy-worker", "legacy-reviewer"] {
        assert_eq!(
            rig.core
                .workspace
                .chat(worker)
                .unwrap()
                .unwrap()
                .parent_chat_id
                .as_deref(),
            Some(successor.as_str())
        );
    }
    call_tool(&rig, successor_lease.token(), "work_queue_read", json!({}))
        .await
        .unwrap();
    let source_lease = tokens.mint(&source, "legacy-predecessor", SPACE, DEVICE);
    assert!(
        call_tool(&rig, source_lease.token(), "work_queue_read", json!({}))
            .await
            .is_err()
    );
    wait_for(
        || mock_turns_with(&rig.mock, "Recover the saved worker transfer") == 1,
        "first recovered turn",
    )
    .await;
    settle(&rig, &successor).await;
    rig.client
        .call(methods::WAKE_DELIVER_NOW, json!({ "chatId": successor }))
        .await
        .unwrap();
    wait_for(
        || mock_turns_with(&rig.mock, report_text) == 1,
        "the moved report",
    )
    .await;
    assert_eq!(mock_turns_with(&rig.mock, "coordinator hand-off"), 1);
    rig.core.shutdown().await;
}

#[tokio::test]
async fn manager_handoff_recovers_a_durable_manual_first_turn_after_restart() {
    for step in [LaunchStep::TurnQueued, LaunchStep::WorkersTransferred] {
        let rig = rig().await;
        mark_project(&rig).await;
        let source = launch(
            &rig,
            &manager_params(&rig, "journal-manager", "Start managing"),
        )
        .await
        .unwrap()
        .chat_id;
        settle(&rig, &source).await;
        rig.core
            .workspace
            .create_chat_with_parent(
                "journal-worker",
                Some(SPACE),
                Some(DEVICE),
                None,
                None,
                Some(source.clone()),
            )
            .unwrap();
        rig.core
            .doc_host
            .hold_message(
                &source,
                "journal-held-row",
                "Preserve this queued instruction",
                "peer-chat",
            )
            .await
            .unwrap();
        rig.core.doc_host.persist_chat_now(&source).unwrap();
        let operation = "journal-manual-reservation";
        let successor = derive_id(operation, roles::CHAT);
        let request = json!({
            "chatId": source, "summary": "Continue from the durable journal", "operationId": operation, "archive": true,
        });
        rig.core.test_inject_work_item_launch_fault(step);
        assert!(
            rig.client
                .call(methods::HAND_OFF_ORCHESTRATOR, request.clone())
                .await
                .is_err()
        );
        assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
        assert_eq!(
            rig.core
                .workspace
                .part_done_hand_off_from(&source)
                .is_some(),
            step == LaunchStep::WorkersTransferred
        );
        assert_eq!(commands(&rig, &successor).len(), 1);
        assert_eq!(mock_turns_with(&rig.mock, "coordinator hand-off"), 0);
        let expected_count = chat_count(&rig);
        let rig = restart_manager_handoff_rig(rig).await;
        wait_for(
            || manager_chat(&rig).as_deref() == Some(successor.as_str()),
            "startup commits the saved role transfer",
        )
        .await;
        let replay = rig
            .client
            .call(methods::HAND_OFF_ORCHESTRATOR, request)
            .await
            .unwrap();
        assert_eq!(replay["chatId"], successor);
        assert_eq!(replay["messageId"], derive_id(operation, roles::MESSAGE));
        wait_for(
            || mock_turns_with(&rig.mock, "Continue from the durable journal") == 1,
            "first turn after startup recovery",
        )
        .await;
        settle(&rig, &successor).await;
        assert_eq!(mock_turns_with(&rig.mock, "coordinator hand-off"), 1);
        wait_for(
            || held_queue_ids(&rig, &successor) == ["journal-held-row"],
            "queued instruction moved to the successor exactly once",
        )
        .await;
        assert!(held_queue_ids(&rig, &source).is_empty());
        assert_eq!(chat_count(&rig), expected_count);
        assert!(rig.core.workspace.chat(&source).unwrap().unwrap().archived);
        assert_eq!(
            rig.core
                .workspace
                .chat("journal-worker")
                .unwrap()
                .unwrap()
                .parent_chat_id
                .as_deref(),
            Some(successor.as_str())
        );
        rig.core.shutdown().await;
    }
}

#[tokio::test]
async fn reopened_manager_handoff_alias_survives_restart_before_rpc_reply() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(
        &rig,
        &manager_params(&rig, "alias-manager", "Start managing"),
    )
    .await
    .unwrap()
    .chat_id;
    settle(&rig, &source).await;
    let operation = "alias-original-operation";
    let successor = derive_id(operation, roles::CHAT);
    let worker = "alias-worker";
    rig.core
        .workspace
        .create_chat_with_parent(
            worker,
            Some(SPACE),
            Some(DEVICE),
            None,
            None,
            Some(source.clone()),
        )
        .unwrap();
    rig.core
        .test_inject_work_item_launch_fault(LaunchStep::WorkersTransferred);
    assert!(rig.client.call(methods::HAND_OFF_ORCHESTRATOR, json!({
        "chatId": source, "summary": "Original command for alias restart", "operationId": operation, "archive": true,
    })).await.is_err());
    let report = "One held report across alias restart";
    assert_eq!(
        rig.core
            .orchestrator_wakes
            .report_to_parent(worker, report)
            .await
            .unwrap()
            .parent_chat_id,
        successor
    );
    let expected_count = chat_count(&rig);
    let reopened = json!({
        "chatId": source, "summary": "Reopened summary is unused", "operationId": "alias-reopened-dialog", "archive": false,
    });
    rig.core
        .test_inject_work_item_launch_fault(LaunchStep::ManagerRecoveryClaimed);
    assert!(
        rig.client
            .call(methods::HAND_OFF_ORCHESTRATOR, reopened.clone())
            .await
            .is_err()
    );
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
    assert_eq!(mock_turns_with(&rig.mock, "coordinator hand-off"), 0);

    let rig = restart_manager_handoff_rig(rig).await;
    wait_for(
        || manager_chat(&rig).as_deref() == Some(successor.as_str()),
        "startup commits the original operation",
    )
    .await;
    let reply = rig
        .client
        .call(methods::HAND_OFF_ORCHESTRATOR, reopened)
        .await
        .unwrap();
    assert_eq!(reply["chatId"], successor);
    assert_eq!(reply["messageId"], derive_id(operation, roles::MESSAGE));
    wait_for(
        || mock_turns_with(&rig.mock, "Original command for alias restart") == 1,
        "saved command runs once",
    )
    .await;
    settle(&rig, &successor).await;
    rig.client
        .call(methods::WAKE_DELIVER_NOW, json!({"chatId": successor}))
        .await
        .unwrap();
    wait_for(
        || mock_turns_with(&rig.mock, report) == 1,
        "held report delivered",
    )
    .await;
    settle(&rig, &successor).await;
    assert_eq!(mock_turns_with(&rig.mock, "coordinator hand-off"), 1);
    assert_eq!(mock_turns_with(&rig.mock, "Reopened summary is unused"), 0);
    assert_eq!(mock_turns_with(&rig.mock, report), 1);
    assert_eq!(chat_count(&rig), expected_count);
    assert_eq!(
        rig.core
            .workspace
            .chat(worker)
            .unwrap()
            .unwrap()
            .parent_chat_id
            .as_deref(),
        Some(successor.as_str())
    );
    rig.core.shutdown().await;
}

#[tokio::test]
async fn automatic_manager_replays_saved_command_after_directives_change_and_restart() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(
        &rig,
        &manager_params(&rig, "frozen-command-manager", "Start managing"),
    )
    .await
    .unwrap()
    .chat_id;
    settle(&rig, &source).await;
    let add_rule = |text: &str, topic: &str, operation: &str| {
        rig.client.call(
            methods::PROPOSE_DIRECTIVE,
            json!({
                "spaceId": SPACE, "scope": {"scope": "spaceRoot"}, "kind": "rule",
                "topic": topic, "text": text, "operationId": operation,
            }),
        )
    };
    let original_rule = "Keep the original handoff directive";
    let later_rule = "Use this later directive only on later turns";
    add_rule(original_rule, "frozen.original", "frozen-original")
        .await
        .unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempt_count = attempts.clone();
    let owner = source.clone();
    rig.core
        .sessions
        .agent_tokens()
        .manager_status()
        .set_test_hook(Some(Arc::new(move |event, chat| {
            (event == "hold_command_drain" && chat != owner)
                || (event == "automatic_handoff_attempt"
                    && chat == owner
                    && attempt_count.fetch_add(1, SeqCst) > 0)
        })));
    rig.core
        .test_inject_work_item_launch_fault(LaunchStep::TurnQueued);
    let (_, mut events) = rig.core.sessions.subscribe(&source, 0).unwrap();
    let threshold = "Reach automatic threshold for frozen command";
    // Keep the mock control out of the prompt so it cannot be replayed as history.
    rig.mock.hold_matching(Some(threshold));
    continue_chat(
        &rig,
        &source,
        "frozen-command-threshold",
        &format!("{threshold} [ack:frozen-command-threshold]"),
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let event = events.recv().await.expect("the Manager event stream");
            if matches!(event.event, mast_proto::AgentEvent::TextDelta { text } if text == "ack frozen-command-threshold") {
                break;
            }
        }
    }).await.expect("the threshold turn reached the harness");
    rig.core
        .doc_host
        .open(&source)
        .unwrap()
        .doc()
        .update_context_usage(Some(92), Some(100))
        .unwrap();
    rig.mock.hold_matching(None);
    rig.mock.release();
    wait_for(
        || {
            attempts.load(SeqCst) >= 2
                && rig
                    .core
                    .workspace
                    .part_done_hand_off_from(&source)
                    .is_some_and(|pending| !commands(&rig, &pending.to_chat_id).is_empty())
        },
        "automatic first command saved before transcript landing",
    )
    .await;
    let pending = rig.core.workspace.part_done_hand_off_from(&source).unwrap();
    let successor = &pending.to_chat_id;
    let message = derive_id(&pending.operation_id, roles::MESSAGE);
    let (saved, landed) = rig
        .core
        .doc_host
        .message_command_state(successor, &message)
        .unwrap();
    let saved = saved.unwrap().payload;
    assert!(!landed);
    assert_eq!(mock_turns_with(&rig.mock, "coordinator hand-off"), 0);
    let revision = rig
        .core
        .workspace
        .hand_off_directive_revision(successor)
        .unwrap();
    add_rule(later_rule, "frozen.later", "frozen-later")
        .await
        .unwrap();
    let expected_count = chat_count(&rig);

    let rig = restart_manager_handoff_rig(rig).await;
    // Make the watcher replay before dispatch rather than letting the
    // saved command land independently on startup.
    let replay_attempts = Arc::new(AtomicUsize::new(0));
    let replay_seen = replay_attempts.clone();
    let held_successor = successor.to_owned();
    rig.core
        .sessions
        .agent_tokens()
        .manager_status()
        .set_test_hook(Some(Arc::new(move |event, chat| {
            if event == "automatic_handoff_attempt" && chat == source {
                return replay_seen.fetch_add(1, SeqCst) > 0;
            }
            event == "hold_command_drain" && chat == held_successor
        })));
    wait_for(
        || replay_attempts.load(SeqCst) >= 2,
        "saved command replay stays queued until dispatch",
    )
    .await;
    assert!(
        !rig.core
            .doc_host
            .message_command_state(successor, &message)
            .unwrap()
            .1
    );
    assert_eq!(
        rig.core
            .workspace
            .hand_off_directive_revision(successor)
            .as_ref(),
        Some(&revision)
    );
    rig.core
        .sessions
        .agent_tokens()
        .manager_status()
        .set_test_hook(None);
    rig.core.doc_host.kick_drains();
    wait_for(
        || manager_chat(&rig).as_deref() == Some(successor.as_str()),
        "commit automatic role to saved successor",
    )
    .await;
    wait_for(
        || mock_turns_with(&rig.mock, "coordinator hand-off") == 1,
        "one delivery of frozen command",
    )
    .await;
    settle(&rig, successor).await;
    let (landed_command, landed) = rig
        .core
        .doc_host
        .message_command_state(successor, &message)
        .unwrap();
    assert!(landed);
    assert_eq!(landed_command.unwrap().payload, saved);
    assert_eq!(
        rig.core
            .workspace
            .hand_off_directive_revision(successor)
            .as_ref(),
        Some(&revision)
    );
    let turns = rig.mock.turns();
    let first = turns
        .iter()
        .find(|turn| turn.prompt.contains("coordinator hand-off"))
        .unwrap();
    assert!(first.prompt.contains(original_rule));
    assert!(!first.prompt.contains(later_rule));
    assert_eq!(mock_turns_with(&rig.mock, "coordinator hand-off"), 1);
    assert_eq!(chat_count(&rig), expected_count);
    rig.core.shutdown().await;
}

#[tokio::test]
async fn manager_handoff_checks_instruction_budget_before_reserving_or_moving_workers() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(
        &rig,
        &manager_params(&rig, "budget-manager", "Start managing"),
    )
    .await
    .unwrap()
    .chat_id;
    settle(&rig, &source).await;
    rig.core
        .workspace
        .create_chat_with_parent(
            "budget-worker",
            Some(SPACE),
            Some(DEVICE),
            None,
            None,
            Some(source.clone()),
        )
        .unwrap();
    let (_, mut events) = rig.core.sessions.subscribe(&source, 0).unwrap();
    continue_chat(
        &rig,
        &source,
        "budget-threshold",
        "Reach the handoff threshold [ack:budget-threshold] [hold]",
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let event = events.recv().await.expect("the Manager event stream");
            if matches!(event.event, mast_proto::AgentEvent::TextDelta { text } if text == "ack budget-threshold") {
                break;
            }
        }
    }).await.expect("the threshold turn reached the harness");
    overflow_encoded_handoff_revision(&rig).await;
    rig.core
        .orchestrator_wakes
        .note_user_activity(&source, Some(true))
        .await;
    let wake_text = "Keep this worker report held during overflow";
    let report = rig
        .core
        .orchestrator_wakes
        .report_to_parent("budget-worker", wake_text)
        .await
        .unwrap();
    assert_eq!(report.parent_chat_id, source);
    assert_eq!(report.delivery, "queuedForParent");
    let held_event = rig
        .core
        .orchestrator_wakes
        .status(&source)
        .held
        .into_iter()
        .find(|event| event.report.as_deref() == Some(wake_text))
        .unwrap();
    let original_count = chat_count(&rig);
    let failed = rig.client.call(methods::HAND_OFF_ORCHESTRATOR, json!({
        "chatId": source, "summary": "Continue", "operationId": "budget-manual", "archive": true,
    })).await.unwrap_err();
    let rejected = outline_error(failed.to_string());
    assert_eq!(rejected.code, WorkOutlineErrorCode::LimitExceeded);
    assert!(
        rejected.message.contains("14000") && rejected.message.contains("after encoding"),
        "{rejected:?}"
    );
    assert!(
        !rig.core
            .workspace
            .ledger_holds("handOffLaunchRole:budget-manual:standing")
    );
    assert!(
        rig.core
            .workspace
            .instruction_revision(&derive_id("budget-manual", roles::REVISION))
            .is_none()
    );
    assert_eq!(chat_count(&rig), original_count);
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
    assert!(
        rig.core
            .orchestrator_wakes
            .status(&source)
            .held
            .iter()
            .any(|event| event.id == held_event.id)
    );
    assert!(
        rig.core
            .workspace
            .pending_standing_hand_off(mast_proto::StandingRoleKind::Manager, &rig.item)
            .is_none()
    );
    assert_eq!(
        rig.core
            .workspace
            .chat("budget-worker")
            .unwrap()
            .unwrap()
            .parent_chat_id
            .as_deref(),
        Some(source.as_str())
    );
    rig.core
        .doc_host
        .open(&source)
        .unwrap()
        .doc()
        .update_context_usage(Some(92), Some(100))
        .unwrap();
    rig.mock.release();
    let mut blocked_operation = None;
    wait_for(
        || {
            let entries = rig
                .core
                .doc_host
                .open(&source)
                .unwrap()
                .doc()
                .read_entries()
                .unwrap();
            blocked_operation = entries
                .iter()
                .flat_map(|entry| &entry.parts)
                .find_map(|part| {
                    let mast_doc::MessagePart::Text { text, .. } = part else {
                        return None;
                    };
                    let (operation, _) = text
                        .split_once("Automatic handoff ")?
                        .1
                        .split_once(" to chat ")?;
                    (text.contains("could not finish") && text.contains("14000"))
                        .then(|| operation.to_owned())
                });
            blocked_operation.is_some()
        },
        "automatic handoff reports the instruction budget",
    )
    .await;
    let operation = blocked_operation.unwrap();
    let successor = derive_id(&operation, roles::CHAT);
    assert_eq!(chat_count(&rig), original_count);
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
    assert!(
        rig.core
            .orchestrator_wakes
            .status(&source)
            .held
            .iter()
            .any(|event| event.id == held_event.id)
    );
    assert!(
        rig.core
            .workspace
            .pending_standing_hand_off(mast_proto::StandingRoleKind::Manager, &rig.item)
            .is_none()
    );
    assert!(
        rig.core
            .workspace
            .instruction_revision(&derive_id(&operation, roles::REVISION))
            .is_none()
    );
    assert_eq!(
        rig.core
            .workspace
            .chat("budget-worker")
            .unwrap()
            .unwrap()
            .parent_chat_id
            .as_deref(),
        Some(source.as_str())
    );
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({
                "op": "archiveWorkItemInstruction",
                "instructionId": derive_id("op-big-2", roles::INSTRUCTION),
                "operationId": "shorten-automatic-manager-instructions",
            }),
        )
        .await
        .unwrap();
    wait_for(
        || manager_chat(&rig).as_deref() == Some(successor.as_str()),
        "the original automatic operation resumes when its instructions fit",
    )
    .await;
    assert_eq!(chat_count(&rig), original_count + 1);
    let revision_id = derive_id(&operation, roles::REVISION);
    assert!(
        rig.core
            .workspace
            .instruction_revision(&revision_id)
            .unwrap()
            .body
            .directives
            .is_some()
    );
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_defers_handoff_until_queued_user_message_runs() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "queued-manager", "Start managing")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(source.as_str()), "Manager role").await;
    settle(&rig, &source).await;
    rig.mock.hold_matching(Some("Active turn"));
    rig.client.call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, json!({ "chatId": source, "prompt": { "text": "Active turn" }, "operationId": "queued-active" })).await.unwrap();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Active turn")), "active turn").await;
    rig.client.call(methods::QUEUE_MESSAGE, json!({ "chatId": source, "messageId": "queued-user-decision", "text": "Queued user decision", "attachments": [], "holdForTurnEnd": true })).await.unwrap();
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    rig.mock.hold_matching(Some("Queued user decision"));
    rig.mock.release();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Queued user decision")), "queued user message dispatched").await;
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()), "handoff must wait for queued input");
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    rig.mock.hold_matching(None);
    rig.mock.release();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while !manager_chat(&rig).is_some_and(|chat| chat != source) {
        let handle = rig.core.doc_host.open(&source).unwrap();
        assert!(tokio::time::Instant::now() < deadline, "handoff deferred: session {:?}, turns {:?}, queue {:?}, commands {:?}, usage {:?}", rig.core.sessions.session_status(&source), rig.mock.turns(), handle.doc().read_queue(), handle.doc().read_commands(), handle.doc().context_usage());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Queued user decision") && turn.prompt.contains(&source)), "successor receives queued decision context").await;
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_user_send_during_rotation_reaches_successor_once() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "during-manager", "Start managing")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(source.as_str()), "Manager role").await;
    settle(&rig, &source).await;
    rig.mock.hold_matching(Some("Threshold work for rotation"));
    rig.client.call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, json!({ "chatId": source, "prompt": { "text": "Threshold work for rotation" }, "operationId": "during-threshold" })).await.unwrap();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Threshold work for rotation")), "threshold turn").await;
    let launch_guard = rig.core.test_work_item_launch_guard().await;
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    rig.mock.hold_matching(None);
    rig.mock.release();
    let handle = rig.core.doc_host.open(&source).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if tokio::time::timeout(Duration::from_millis(150), handle.test_queue_drain_guard()).await.is_err() { break; }
        assert!(tokio::time::Instant::now() < deadline, "handoff did not acquire the source queue gate");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
    let send = rig.client.call(methods::QUEUE_MESSAGE, json!({ "chatId": source, "messageId": "during-rotation-user-message", "text": "Decision during rotation", "attachments": [], "holdForTurnEnd": true }));
    tokio::pin!(send);
    assert!(tokio::time::timeout(Duration::from_millis(150), &mut send).await.is_err(), "send must wait for rotation");
    drop(launch_guard);
    send.await.expect("send after rotation");
    wait_for(|| manager_chat(&rig).is_some_and(|chat| chat != source), "automatic successor").await;
    let successor = manager_chat(&rig).unwrap();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Decision during rotation")), "user message at successor").await;
    wait_for(|| rig.core.doc_host.open(&successor).unwrap().doc().read_entries().unwrap().iter().any(|entry| entry.id == "during-rotation-user-message"), "user message recorded in successor").await;
    assert_eq!(rig.mock.turns().iter().filter(|turn| turn.prompt.contains("Decision during rotation")).count(), 1);
    assert!(rig.core.doc_host.open(&source).unwrap().doc().read_queue().unwrap().iter().all(|row| row.id != "during-rotation-user-message"));
    assert_ne!(source, successor);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn completion_during_deferred_timer_pass_is_not_consumed() {
    let rig = rig().await;
    mark_project(&rig).await;
    let (watcher, selected, resume) = rig.core.test_start_timer_paused_manager_watcher();
    tokio::time::timeout(Duration::from_secs(5), selected).await.unwrap().unwrap();
    rig.mock.hold_matching(Some("Completion during timer selection"));
    let source = launch(&rig, &manager_params(&rig, "timer-race-manager", "Completion during timer selection")).await.unwrap().chat_id;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt == "Completion during timer selection"), "first turn").await;
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    rig.mock.hold_matching(None);
    rig.mock.release();
    wait_for(|| rig.core.sessions.session_status(&source).is_some_and(|session| session.status == mast_proto::SessionStatus::Idle && session.last_completed_turn.is_some()), "completion during timer pass").await;
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
    resume.send(()).unwrap();
    wait_for(|| manager_chat(&rig).is_some_and(|chat| chat != source), "handoff after deferred-only pass").await;
    watcher.cancel();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn existing_completed_chat_hands_off_after_manager_adoption() {
    let rig = rig().await;
    mark_project(&rig).await;
    rig.mock.hold_matching(Some("Before Manager adoption"));
    let source = launch(&rig, &params(&rig, "adopted-manager", "Before Manager adoption")).await.unwrap().chat_id;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt == "Before Manager adoption"), "existing chat first turn").await;
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    rig.mock.hold_matching(None);
    rig.mock.release();
    settle(&rig, &source).await;
    tokio::time::sleep(Duration::from_millis(1250)).await;
    assert_eq!(manager_chat(&rig), None);
    rig.core.workspace.adopt_standing_role(mast_proto::StandingRoleKind::Manager, &rig.item, &source, &[]).unwrap();
    wait_for(|| manager_chat(&rig).is_some_and(|chat| chat != source), "handoff after role-only adoption").await;
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn busy_manager_queue_does_not_stall_other_manager_handoff() {
    let rig = rig().await;
    mark_project(&rig).await;
    rig.mock.hold_matching(Some("Busy manager A"));
    let source_a = launch(&rig, &manager_params(&rig, "busy-manager-a", "Busy manager A")).await.unwrap().chat_id;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt == "Busy manager A"), "A first turn").await;
    rig.core.doc_host.open(&source_a).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    let a_handle = rig.core.doc_host.open(&source_a).unwrap();
    let a_guard = a_handle.test_queue_drain_guard().await;
    rig.mock.hold_matching(None);
    rig.mock.release();
    settle(&rig, &source_a).await;
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({ "op": "createWorkItem", "spaceId": SPACE, "title": "Another project", "operationId": "busy-project-b" })).await.unwrap();
    let project_b = derive_id("busy-project-b", roles::ITEM);
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({ "op": "updateWorkItem", "workItemId": project_b, "changes": { "isProject": true }, "operationId": "busy-mark-b" })).await.unwrap();
    rig.mock.hold_matching(Some("Manager B turn"));
    let mut b = manager_params(&rig, "busy-manager-b", "Manager B turn");
    b.work_item_id = project_b.clone();
    let source_b = launch(&rig, &b).await.unwrap().chat_id;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt == "Manager B turn"), "B first turn").await;
    rig.core.doc_host.open(&source_b).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    rig.mock.hold_matching(None);
    rig.mock.release();
    wait_for(|| rig.core.workspace.standing_role_chat(mast_proto::StandingRoleKind::Manager, &project_b).is_some_and(|chat| chat != source_b), "B handoff while A queue is locked").await;
    drop(a_guard);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_non_manager_does_not_block_handoff_watcher() {
    let rig = rig().await;
    mark_project(&rig).await;
    let worker = launch(&rig, &params(&rig, "ordinary-worker", "Ordinary worker [hold]")).await.unwrap().chat_id;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt == "Ordinary worker [hold]"), "worker turn").await;
    let worker_handle = rig.core.doc_host.open(&worker).unwrap();
    let worker_guard = worker_handle.test_queue_drain_guard().await;
    rig.mock.release();
    wait_for(|| rig.core.sessions.session_status(&worker).is_some_and(|session| session.status == mast_proto::SessionStatus::Idle && session.last_completed_turn.is_some()), "worker completion").await;
    tokio::time::sleep(Duration::from_millis(1250)).await;
    rig.mock.hold_matching(Some("Manager after ordinary worker"));
    let source = launch(&rig, &manager_params(&rig, "after-worker-manager", "Manager after ordinary worker")).await.unwrap().chat_id;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt == "Manager after ordinary worker"), "Manager turn").await;
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    rig.mock.hold_matching(None);
    rig.mock.release();
    wait_for(|| manager_chat(&rig).is_some_and(|chat| chat != source), "Manager handoff while worker lock is held").await;
    drop(worker_guard);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn first_completion_before_watcher_task_starts_still_hands_off() {
    let rig = rig().await;
    mark_project(&rig).await;
    let (watcher, resume) = rig.core.test_start_paused_manager_watcher();
    rig.mock.hold_matching(Some("First delayed-watcher turn"));
    let source = launch(&rig, &manager_params(&rig, "delayed-watcher-manager", "First delayed-watcher turn")).await.unwrap().chat_id;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt == "First delayed-watcher turn"), "first turn").await;
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    rig.mock.hold_matching(None);
    rig.mock.release();
    wait_for(|| rig.core.sessions.session_status(&source).is_some_and(|session| session.status == mast_proto::SessionStatus::Idle && session.last_completed_turn.is_some()), "first completion before watcher starts").await;
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
    let handle = rig.core.doc_host.open(&source).unwrap();
    let mut blocked = mast_doc::QueuedMessage::new("blocked-row", "Waiting for review", DEVICE);
    blocked.delivery_gate = Some(mast_doc::QueueDeliveryGate::ReviewRequired { previous_lease_id: "lease".into(), owner_device_id: DEVICE.into(), since_ms: 0, base_text_hash: "hash".into() });
    handle.doc().push_queued(&blocked).unwrap();
    resume.send(()).unwrap();
    tokio::time::sleep(Duration::from_millis(1250)).await;
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()), "queued input defers handoff");
    handle.doc().remove_queued("blocked-row").unwrap();
    wait_for(|| manager_chat(&rig).is_some_and(|chat| chat != source), "handoff after delayed watcher start").await;
    watcher.cancel();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn coalesced_first_completion_still_triggers_manager_handoff() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source_a = launch(&rig, &manager_params(&rig, "coalesced-a", "Start Manager A")).await.unwrap().chat_id;
    settle(&rig, &source_a).await;
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({ "op": "createWorkItem", "spaceId": SPACE, "title": "Second project", "operationId": "coalesced-project-b" })).await.unwrap();
    let project_b = derive_id("coalesced-project-b", roles::ITEM);
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({ "op": "updateWorkItem", "workItemId": project_b, "changes": { "isProject": true }, "operationId": "coalesced-mark-b" })).await.unwrap();
    rig.mock.hold_matching(Some("First B turn"));
    let mut b = manager_params(&rig, "coalesced-b", "First B turn");
    b.work_item_id = project_b.clone();
    let source_b = launch(&rig, &b).await.unwrap().chat_id;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("First B turn")), "B first turn").await;
    rig.core.doc_host.open(&source_b).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    let launch_guard = rig.core.test_work_item_launch_guard().await;
    rig.core.doc_host.open(&source_a).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    rig.client.call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, json!({ "chatId": source_a, "prompt": { "text": "Trigger A handoff" }, "operationId": "coalesced-trigger-a" })).await.unwrap();
    let a_handle = rig.core.doc_host.open(&source_a).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if tokio::time::timeout(Duration::from_millis(150), a_handle.test_queue_drain_guard()).await.is_err() { break; }
        assert!(tokio::time::Instant::now() < deadline, "A handoff did not acquire source gate");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    rig.mock.hold_matching(None);
    rig.mock.release();
    wait_for(|| rig.core.sessions.session_status(&source_b).is_some_and(|session| session.status == mast_proto::SessionStatus::Idle && session.last_completed_turn.is_some()), "B first turn completion while watcher is blocked").await;
    assert_eq!(rig.core.workspace.standing_role_chat(mast_proto::StandingRoleKind::Manager, &project_b).as_deref(), Some(source_b.as_str()));
    drop(launch_guard);
    wait_for(|| rig.core.workspace.standing_role_chat(mast_proto::StandingRoleKind::Manager, &project_b).is_some_and(|chat| chat != source_b), "B successor without another user turn").await;
    assert_eq!(rig.mock.turns().iter().filter(|turn| turn.prompt == "First B turn").count(), 1);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_continue_during_manager_rotation_reaches_successor() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "idle-race-manager", "Start managing")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(source.as_str()), "Manager role").await;
    settle(&rig, &source).await;
    rig.mock.hold_matching(Some("Threshold for idle continuation"));
    rig.client.call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, json!({ "chatId": source, "prompt": { "text": "Threshold for idle continuation" }, "operationId": "idle-race-trigger" })).await.unwrap();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Threshold for idle continuation")), "threshold turn").await;
    let launch_guard = rig.core.test_work_item_launch_guard().await;
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    rig.mock.hold_matching(None);
    rig.mock.release();
    let handle = rig.core.doc_host.open(&source).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if tokio::time::timeout(Duration::from_millis(150), handle.test_queue_drain_guard()).await.is_err() { break; }
        assert!(tokio::time::Instant::now() < deadline, "handoff did not acquire source gate");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let followup = json!({ "chatId": source, "prompt": { "text": "Idle request during rotation" }, "operationId": "idle-race-followup" });
    let send = rig.client.call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, followup.clone());
    let duplicate = rig.client.call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, followup.clone());
    tokio::pin!(send);
    tokio::pin!(duplicate);
    assert!(tokio::time::timeout(Duration::from_millis(150), &mut send).await.is_err());
    assert!(tokio::time::timeout(Duration::from_millis(150), &mut duplicate).await.is_err());
    drop(launch_guard);
    let (reply, duplicate) = tokio::join!(send, duplicate);
    let reply = reply.unwrap();
    let duplicate = duplicate.unwrap();
    let successor = manager_chat(&rig).unwrap();
    assert_ne!(source, successor);
    assert_eq!(reply["chatId"], successor);
    assert_eq!(duplicate["chatId"], successor);
    assert_eq!(reply["commandId"], duplicate["commandId"]);
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Idle request during rotation")), "successor follow-up").await;
    let replay = rig.client.call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, followup).await.unwrap();
    assert_eq!(replay["chatId"], successor);
    assert_eq!(rig.mock.turns().iter().filter(|turn| turn.prompt.contains("Idle request during rotation")).count(), 1);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn scheduled_start_during_manager_rotation_uses_successor_parent() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "scheduled-race-manager", "Start managing")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(source.as_str()), "Manager role").await;
    settle(&rig, &source).await;
    let draft = mast_proto::ScheduledTaskDraft {
        name: "Scheduled during handoff".into(), prompt: "Execute scheduled rotation task".into(),
        cwd: rig.repo.to_string_lossy().into_owned(), space_id: Some(SPACE.into()),
        config: params(&rig, "unused", "unused").config.unwrap(),
        schedule: mast_proto::TaskSchedule::Cron { expression: "0 8 * * 1-5".into(), timezone: "UTC".into() },
        enabled: false, grace_minutes: 360, cutover_confirmed: false, work_item_id: Some(rig.item.clone()),
        output: Default::default(), after_success: Default::default(), write_to_notion: None, chat_mode: Default::default(), refresh: Default::default(),
    };
    rig.core.scheduled_tasks.request(mast_proto::ScheduledTasksRequest::Save { id: "rotation-task".into(), expected_revision: 0, draft, operation_id: "save-rotation-task".into() }).await.unwrap();
    rig.mock.hold_matching(Some("Threshold for scheduled rotation"));
    rig.client.call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, json!({ "chatId": source, "prompt": { "text": "Threshold for scheduled rotation" }, "operationId": "scheduled-race-trigger" })).await.unwrap();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Threshold for scheduled rotation")), "threshold turn").await;
    let launch_guard = rig.core.test_work_item_launch_guard().await;
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    rig.mock.hold_matching(None);
    rig.mock.release();
    let source_handle = rig.core.doc_host.open(&source).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if tokio::time::timeout(Duration::from_millis(150), source_handle.test_queue_drain_guard()).await.is_err() { break; }
        assert!(tokio::time::Instant::now() < deadline, "handoff did not acquire source gate");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    rig.core.scheduled_tasks.request(mast_proto::ScheduledTasksRequest::RunNow { id: "rotation-task".into(), operation_id: "run-rotation-task".into() }).await.unwrap();
    let tick = rig.core.scheduled_tasks.tick(chrono::Utc::now().timestamp_millis());
    tokio::pin!(tick);
    assert!(tokio::time::timeout(Duration::from_millis(150), &mut tick).await.is_err(), "scheduled start waits for handoff");
    drop(launch_guard);
    tick.await.unwrap();
    wait_for(|| manager_chat(&rig).is_some_and(|chat| chat != source), "automatic successor").await;
    let successor = manager_chat(&rig).unwrap();
    let snapshot = rig.core.scheduled_tasks.request(mast_proto::ScheduledTasksRequest::List).await.unwrap();
    let child = snapshot.runs.iter().find(|run| run.task_id == "rotation-task").unwrap().chat_id.as_deref().unwrap();
    assert_eq!(rig.core.workspace.chat(child).unwrap().unwrap().parent_chat_id.as_deref(), Some(successor.as_str()));
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Execute scheduled rotation task")), "scheduled turn").await;
    let report = rig.core.orchestrator_wakes.report_to_parent(child, "scheduled rotation complete").await.unwrap();
    assert_eq!(report.parent_chat_id, successor);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn scheduled_run_started_before_handoff_keeps_one_turn_and_new_parent() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "running-task-manager", "Start managing")).await.unwrap().chat_id;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt == "Start managing"), "Manager first turn").await;
    settle(&rig, &source).await;
    let draft = mast_proto::ScheduledTaskDraft {
        name: "Running task".into(), prompt: "Run across Manager handoff [hold]".into(),
        cwd: rig.repo.to_string_lossy().into_owned(), space_id: Some(SPACE.into()),
        config: params(&rig, "unused", "unused").config.unwrap(),
        schedule: mast_proto::TaskSchedule::Cron { expression: "0 8 * * 1-5".into(), timezone: "UTC".into() },
        enabled: false, grace_minutes: 360, cutover_confirmed: false, work_item_id: Some(rig.item.clone()),
        output: Default::default(), after_success: Default::default(), write_to_notion: None, chat_mode: Default::default(), refresh: Default::default(),
    };
    rig.core.scheduled_tasks.request(mast_proto::ScheduledTasksRequest::Save { id: "running-task".into(), expected_revision: 0, draft, operation_id: "save-running-task".into() }).await.unwrap();
    rig.core.scheduled_tasks.request(mast_proto::ScheduledTasksRequest::RunNow { id: "running-task".into(), operation_id: "run-running-task".into() }).await.unwrap();
    rig.core.scheduled_tasks.tick(chrono::Utc::now().timestamp_millis()).await.unwrap();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Run across Manager handoff")), "scheduled task start").await;
    let snapshot = rig.core.scheduled_tasks.request(mast_proto::ScheduledTasksRequest::List).await.unwrap();
    let child = snapshot.runs.iter().find(|run| run.task_id == "running-task").unwrap().chat_id.clone().unwrap();
    assert_eq!(rig.core.workspace.chat(&child).unwrap().unwrap().parent_chat_id.as_deref(), Some(source.as_str()));
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    rig.client.call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, json!({ "chatId": source, "prompt": { "text": "Rotate while task runs" }, "operationId": "running-task-trigger" })).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while !manager_chat(&rig).is_some_and(|chat| chat != source) {
        assert!(tokio::time::Instant::now() < deadline, "no successor: source session {:?}, child session {:?}, turns {:?}, source queue {:?}, usage {:?}, role {:?}", rig.core.sessions.session_status(&source), rig.core.sessions.session_status(&child), rig.mock.turns(), rig.core.doc_host.open(&source).unwrap().doc().read_queue(), rig.core.doc_host.open(&source).unwrap().doc().context_usage(), rig.core.workspace.standing_role_of_chat(&source));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let successor = manager_chat(&rig).unwrap();
    assert_eq!(rig.core.workspace.chat(&child).unwrap().unwrap().parent_chat_id.as_deref(), Some(successor.as_str()));
    rig.core.scheduled_tasks.request(mast_proto::ScheduledTasksRequest::RunNow { id: "running-task".into(), operation_id: "run-running-task".into() }).await.unwrap();
    let replay = rig.core.scheduled_tasks.request(mast_proto::ScheduledTasksRequest::List).await.unwrap();
    assert_eq!(replay.runs.iter().filter(|run| run.task_id == "running-task").count(), 1);
    assert_eq!(rig.mock.turns().iter().filter(|turn| turn.prompt.contains("Run across Manager handoff")).count(), 1);
    assert_eq!(rig.core.orchestrator_wakes.report_to_parent(&child, "task remains active").await.unwrap().parent_chat_id, successor);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn scheduled_shutdown_cancels_wait_for_handoff_gate() {
    let rig = rig().await;
    let draft = mast_proto::ScheduledTaskDraft {
        name: "Cancelled scheduled start".into(), prompt: "Resume scheduled task".into(),
        cwd: rig.repo.to_string_lossy().into_owned(), space_id: Some(SPACE.into()),
        config: params(&rig, "unused", "unused").config.unwrap(),
        schedule: mast_proto::TaskSchedule::Cron { expression: "0 8 * * 1-5".into(), timezone: "UTC".into() },
        enabled: false, grace_minutes: 360, cutover_confirmed: false, work_item_id: Some(rig.item.clone()),
        output: Default::default(), after_success: Default::default(), write_to_notion: None, chat_mode: Default::default(), refresh: Default::default(),
    };
    rig.core.scheduled_tasks.request(mast_proto::ScheduledTasksRequest::Save { id: "cancel-task".into(), expected_revision: 0, draft, operation_id: "save-cancel-task".into() }).await.unwrap();
    rig.core.scheduled_tasks.request(mast_proto::ScheduledTasksRequest::RunNow { id: "cancel-task".into(), operation_id: "run-cancel-task".into() }).await.unwrap();
    {
        let guard = rig.core.test_work_item_launch_guard().await;
        let tick = rig.core.scheduled_tasks.tick(chrono::Utc::now().timestamp_millis());
        tokio::pin!(tick);
        assert!(tokio::time::timeout(Duration::from_millis(150), &mut tick).await.is_err());
        let shutdown = rig.core.scheduled_tasks.shutdown();
        tokio::pin!(shutdown);
        assert!(tokio::time::timeout(Duration::from_millis(150), &mut shutdown).await.is_err(), "shutdown waits for the active scheduler tick");
        // Cancellation and gate availability are both ready when tick is
        // polled again; neither select ordering may dispatch the occurrence.
        drop(guard);
        let (tick_result, _) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(tick, shutdown) }).await.expect("shutdown must cancel gate wait");
        tick_result.unwrap();
        assert!(!rig.mock.turns().iter().any(|turn| turn.prompt.contains("Resume scheduled task")));
    }
    let snapshot = rig.core.scheduled_tasks.request(mast_proto::ScheduledTasksRequest::List).await.unwrap();
    let pending = snapshot.runs.iter().find(|run| run.task_id == "cancel-task").unwrap();
    assert_eq!(pending.state, mast_proto::ScheduledRunState::Launching);
    if let Some(chat) = pending.chat_id.as_deref() { assert!(rig.core.workspace.chat(chat).unwrap().is_none(), "no chat is created before cancelled dispatch"); }
    let Rig { _tmp, core, mock, client, root, .. } = rig;
    core.shutdown().await;
    drop(client);
    drop(core);
    let harnesses = HarnessRegistry::new();
    harnesses.register(Arc::new(mock.clone()));
    let reopened = EngineCore::assemble(&root.join("data"), Arc::new(harnesses), HarnessId::Mock, None).unwrap();
    reopened.scheduled_tasks.tick(chrono::Utc::now().timestamp_millis()).await.unwrap();
    wait_for(|| mock.turns().iter().any(|turn| turn.prompt.contains("Resume scheduled task")), "scheduled turn after restart").await;
    assert_eq!(mock.turns().iter().filter(|turn| turn.prompt.contains("Resume scheduled task")).count(), 1);
    reopened.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_send_allows_rowless_chat_but_rejects_incomplete_handoff() {
    let rig = rig().await;
    mark_project(&rig).await;
    let rowless = "document-only-send";
    assert!(rig.core.workspace.chat(rowless).unwrap().is_none());
    rig.client.call(methods::QUEUE_MESSAGE, json!({ "chatId": rowless, "messageId": "rowless-message", "text": "Document-only message", "attachments": [], "holdForTurnEnd": true })).await.expect("rowless send remains supported");

    let source = "incomplete-handoff-source";
    rig.core.workspace.create_chat(source, Some(SPACE), None, None, None).unwrap();
    let mut row = rig.core.workspace.chat(source).unwrap().unwrap();
    row.standing_role_successor = Some("missing-successor".into());
    rig.core.workspace.import_chat_row(&row).unwrap();
    let send = json!({ "chatId": source, "messageId": "incomplete-message", "text": "Do not deliver", "attachments": [], "holdForTurnEnd": true });
    assert!(rig.client.call(methods::QUEUE_MESSAGE, send.clone()).await.is_err(), "missing successor must fail closed");

    rig.core.workspace.create_provisional_role_chat("pending-successor", SPACE, None, rig.repo.to_string_lossy().into_owned(), mast_proto::standing_role_provisional_tag(mast_proto::StandingRoleKind::Manager, &rig.item)).unwrap();
    row.standing_role_successor = Some("pending-successor".into());
    rig.core.workspace.import_chat_row(&row).unwrap();
    assert!(rig.client.call(methods::QUEUE_MESSAGE, send).await.is_err(), "provisional successor must fail closed");
    assert!(rig.core.doc_host.open(source).unwrap().doc().read_queue().unwrap().is_empty());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_unknown_context_window_explains_manual_handoff() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "unknown-window-manager", "Start managing")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(source.as_str()), "Manager role").await;
    settle(&rig, &source).await;
    rig.client.call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, json!({ "chatId": source, "prompt": { "text": "Work without a reported window [hold]" }, "operationId": "unknown-window-turn" })).await.unwrap();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Work without a reported window")), "turn start").await;
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(200_000), None).unwrap();
    rig.mock.release();
    wait_for(|| rig.core.doc_host.open(&source).unwrap().doc().read_entries().unwrap().iter().any(|entry| entry.parts.iter().any(|part| matches!(part, mast_doc::MessagePart::Text { text, .. } if text.contains("did not report its context window")))), "visible unknown window explanation").await;
    let entries = rig.core.doc_host.open(&source).unwrap().doc().read_entries().unwrap();
    assert!(entries.iter().any(|entry| entry.role == MessageRole::System && entry.parts.iter().any(|part| matches!(part, mast_doc::MessagePart::Text { text, .. } if text.contains("did not report its context window")))));
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
    rig.core.shutdown().await;
}

/// Usage can settle after a turn ends. A turn judged before its usage
/// arrived is judged again once it does, so the hand-off still fires.
#[tokio::test(flavor = "multi_thread")]
async fn a_manager_whose_usage_arrives_after_the_turn_ends_is_still_handed_off() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "late-usage-manager", "Start managing")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(source.as_str()), "Manager role").await;
    settle(&rig, &source).await;
    let lease = rig.core.sessions.agent_tokens().mint(&source, "late-usage-status", SPACE, &rig.core.device_id);
    let sections = mast_proto::MANAGER_STATUS_SECTIONS.iter().map(|section| format!("## {section}\nlate usage evidence\n\n")).collect::<String>();
    rig.client.call(mast_proto::agent_tools::TOOL_CALL_METHOD, json!({ "token": lease.token(), "tool": "artifact_publish", "arguments": {
        "title": "Manager status", "role": "manager-status", "content": format!("Updated: 2026-01-01 12:00\n\n{sections}"),
        "note": "checkpoint", "idempotencyKey": "late-usage-status"
    }})).await.unwrap();
    rig.client.call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, json!({ "chatId": source, "prompt": { "text": "Usage settles late [hold]" }, "operationId": "late-usage-turn" })).await.unwrap();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Usage settles late")), "turn start").await;
    rig.mock.release();
    let notice = |rig: &Rig| rig.core.doc_host.open(&source).unwrap().doc().read_entries().unwrap().iter().any(|entry| entry.parts.iter()
        .any(|part| matches!(part, mast_doc::MessagePart::Text { text, .. } if text.contains("did not report its context window"))));
    wait_for(|| notice(&rig), "the turn judged without usage").await;
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    wait_for(|| manager_chat(&rig).is_some_and(|chat| chat != source), "automatic successor after the late usage").await;
    rig.core.shutdown().await;
}

fn chat_count(rig: &Rig) -> usize {
    rig.core.workspace.work_outline_inputs(SPACE).chats.len()
}

#[tokio::test(flavor = "multi_thread")]
async fn first_manager_message_creates_the_chat_and_the_snapshot_shows_the_role() {
    let rig = rig().await;
    mark_project(&rig).await;
    assert_eq!(manager_chat(&rig), None, "nothing exists before the first message");
    assert_eq!(chat_count(&rig), 0);

    let reply = launch(&rig, &manager_params(&rig, "manager-first", "Plan the launch"))
        .await
        .unwrap();

    assert_eq!(manager_chat(&rig).as_deref(), Some(reply.chat_id.as_str()));
    let chat = rig.core.workspace.chat(&reply.chat_id).unwrap().unwrap();
    assert!(chat.standing_role_provisional().is_none(), "activated: no longer hidden");
    rig.core.doc_host.persist_chat_now(&reply.chat_id).expect("the chat saves");
    let role = rig
        .core
        .workspace
        .standing_role(mast_proto::StandingRoleKind::Manager, &rig.item)
        .unwrap();
    assert_eq!(role.chain, [reply.chat_id.clone()]);
    assert_eq!(
        row_field(&rig, KIND_WORK_ITEM_CHAT_ASSIGNMENTS, &reply.chat_id, "workItemId"),
        Some(json!(rig.item)),
        "the Manager chat sits under the project item"
    );
    let snapshot = mast_doc::materialize_work_outline(
        SPACE,
        &rig.core.workspace.work_outline_inputs(SPACE),
    );
    let shown = snapshot
        .standing_role(mast_proto::StandingRoleKind::Manager, &rig.item)
        .expect("the outline snapshot carries the role for the Manager row");
    assert_eq!(shown.current_chat_id.as_deref(), Some(reply.chat_id.as_str()));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_first_start_hands_off_to_one_successor_without_archiving() {
    let rig = rig().await;
    mark_project(&rig).await;
    let first = manager_params(&rig, "manager-before-handoff", "Start managing");
    let source = launch(&rig, &first).await.unwrap().chat_id;
    let params = json!({
        "chatId": source, "summary": "Continue managing", "archive": false,
        "operationId": "manager-successor",
    });
    let reply = rig
        .client
        .call(methods::HAND_OFF_ORCHESTRATOR, params.clone())
        .await
        .unwrap();
    let successor = reply["chatId"].as_str().unwrap();
    let workspace = &rig.core.workspace;
    let predecessor = workspace.chat(&source).unwrap().unwrap();
    assert!(!predecessor.archived);
    assert_eq!(predecessor.standing_role_successor.as_deref(), Some(successor));
    assert_eq!(manager_chat(&rig).as_deref(), Some(successor));
    assert!(workspace.chat(successor).unwrap().unwrap().standing_role_provisional().is_none());

    assert!(launch(&rig, &first).await.is_err());
    let retry = rig.client.call(methods::HAND_OFF_ORCHESTRATOR, params).await.unwrap();
    assert_eq!(retry["chatId"], successor);
    assert_eq!(chat_count(&rig), 2);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn model_fit_records_one_handoff_for_same_successor_across_replay_and_restart() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "metered-manager", "Manage"))
        .await
        .unwrap()
        .chat_id;
    settle(&rig, &source).await;

    let org = std::env::var("MAST_ORG_ID").unwrap_or_else(|_| "dev-org".into());
    let user = std::env::var("MAST_USER_ID").unwrap_or_else(|_| "dev-user".into());
    let profile = mast_engine::EngineProfile::development(&rig.root.join("data"), &org, &user);
    let store = profile.store_root();
    let source_started = rig
        .core
        .workspace
        .chat(&source)
        .unwrap()
        .unwrap()
        .created_at
        .timestamp_millis();
    let usage = rusqlite::Connection::open(store.join("token-usage.sqlite3")).unwrap();
    usage.busy_timeout(Duration::from_secs(2)).unwrap();
    usage
        .execute(
            "INSERT INTO turns(id,chat,activity,configuration,at,status)
         VALUES('metered-handoff-turn',?1,'main','{}',?2,'completed')",
            rusqlite::params![source, source_started],
        )
        .unwrap();
    usage
        .execute(
            "INSERT INTO measurements(turn_id,source,model,role,scope,input,output)
         VALUES('metered-handoff-turn','synthetic','mock','main','turn',300,100)",
            [],
        )
        .unwrap();
    drop(usage);

    let db = rusqlite::Connection::open(store.join("model-fit.sqlite3")).unwrap();
    db.busy_timeout(Duration::from_secs(2)).unwrap();
    let snapshots =
        || serde_json::to_value(mast_engine::model_fit::read_model_stats(store).unwrap()).unwrap();
    let params = |operation| {
        json!({
            "chatId": source, "summary": "Continue managing", "archive": false, "operationId": operation,
        })
    };
    let initial_operation = "metered-handoff";
    let replay_operation = "metered-handoff-retry";
    let successor = derive_id(initial_operation, roles::CHAT);

    rig.core
        .test_inject_work_item_launch_fault(LaunchStep::RegistryPersisted);
    let failed = rig
        .client
        .call(methods::HAND_OFF_ORCHESTRATOR, params(initial_operation))
        .await;
    assert!(
        failed
            .unwrap_err()
            .to_string()
            .contains("injected fault after RegistryPersisted")
    );
    assert!(snapshots()["runs"].as_array().unwrap().is_empty());

    let reply = rig
        .client
        .call(methods::HAND_OFF_ORCHESTRATOR, params(replay_operation))
        .await
        .unwrap();
    assert_eq!(reply["chatId"], successor);
    settle(&rig, &successor).await;
    let first = snapshots();
    let [run] = first["runs"].as_array().unwrap().as_slice() else {
        panic!("expected one run for the hand-off");
    };
    assert_eq!(run["chat_id"], source);
    assert_eq!(run["successor_chat_id"], successor);
    assert_eq!(run["link_kind"], "handoff");
    assert_eq!(run["handoff_operation_id"], initial_operation);
    assert!(run["input"].as_u64().unwrap_or_default() >= 300);
    assert!(run["output"].as_u64().unwrap_or_default() >= 100);
    assert!(run["estimated_cost_usd_micros"].is_null());
    assert!(first["outcomes"].as_array().unwrap().is_empty());

    for operation in [initial_operation, replay_operation] {
        let replay = rig
            .client
            .call(methods::HAND_OFF_ORCHESTRATOR, params(operation))
            .await
            .unwrap();
        assert_eq!(replay["chatId"], successor);
    }
    assert_eq!(snapshots(), first);

    let Rig {
        _tmp,
        core,
        mock,
        client,
        root,
        ..
    } = rig;
    drop(client);
    core.shutdown().await;
    drop(core);
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(mock));
    let restarted = EngineCore::assemble(
        &root.join("data"),
        Arc::new(registry),
        HarnessId::Mock,
        None,
    )
    .unwrap();
    let client = mast_rpc::memory_client(restarted.rpc_service());
    for operation in [initial_operation, replay_operation] {
        let replay = client
            .call(methods::HAND_OFF_ORCHESTRATOR, params(operation))
            .await
            .unwrap();
        assert_eq!(replay["chatId"], successor);
    }
    assert_eq!(snapshots(), first);
    assert_eq!(
        db.query_row(
            "SELECT COUNT(*) FROM run_observations WHERE kind='handoff'",
            [],
            |row| row.get::<_, u32>(0),
        )
        .unwrap(),
        1
    );
    restarted.shutdown().await;
}

// ---------------------------------------------------------------------------
// Messages that reach a handed-off Manager after its hand-off
// ---------------------------------------------------------------------------

fn left_behind(id: &str, text: &str) -> mast_doc::QueuedMessage {
    mast_doc::QueuedMessage {
        origin: Default::default(),
        id: id.into(),
        text: text.into(),
        attachments: Vec::new(),
        // Waits for the successor's turn to end, so the row is observed in its queue or transcript.
        hold_for_turn_end: true,
        issued_by: "dev-b".into(),
        issued_at: 1,
        edited_at: None,
        delivery_gate: None,
        source_chat_id: None,
    }
}

/// How many transcript entries of `chat` carry message `id`.
fn entries_with(core: &EngineCore, chat: &str, id: &str) -> usize {
    core.doc_host.open(chat).unwrap().doc().read_entries().unwrap().iter().filter(|entry| entry.id == id).count()
}

fn queue_ids(core: &EngineCore, chat: &str) -> Vec<String> {
    core.doc_host.open(chat).unwrap().doc().read_queue().unwrap().into_iter().map(|row| row.id).collect()
}

fn mock_turns_with(mock: &InstructionMockHarness, text: &str) -> usize {
    mock.turns().iter().filter(|turn| turn.prompt.contains(text)).count()
}

/// Runs the mock was asked to start, including ones that failed before their turn began.
fn mock_runs_with(mock: &InstructionMockHarness, text: &str) -> usize {
    mock.runs().iter().filter(|run| run.prompt.contains(text)).count()
}

/// A Manager, settled and holding the role, handed off by hand to a settled successor.
async fn handed_off_manager(rig: &Rig, name: &str) -> (String, String) {
    mark_project(rig).await;
    let source = launch(rig, &manager_params(rig, &format!("{name}-manager"), "Start managing")).await.unwrap().chat_id;
    wait_for(|| manager_chat(rig).as_deref() == Some(source.as_str()), "Manager role").await;
    settle(rig, &source).await;
    let successor = hand_off_by_hand(rig, &source, &format!("{name}-handoff")).await;
    (source, successor)
}

async fn hand_off_by_hand(rig: &Rig, source: &str, operation: &str) -> String {
    let reply = tokio::time::timeout(Duration::from_secs(15), rig.client.call(methods::HAND_OFF_ORCHESTRATOR, json!({
        "chatId": source, "summary": "Continue managing", "archive": true, "operationId": operation,
    }))).await.expect("the manual hand-off does not wait on the source queue").unwrap();
    let successor = reply["chatId"].as_str().unwrap().to_owned();
    wait_for(|| manager_chat(rig).as_deref() == Some(successor.as_str()), "the successor to hold the role").await;
    settle(rig, &successor).await;
    successor
}

#[tokio::test(flavor = "multi_thread")]
async fn manual_handoff_forwards_a_message_left_on_the_previous_manager_once() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "left-behind-manager", "Start managing")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(source.as_str()), "Manager role").await;
    settle(&rig, &source).await;
    // Another device's row is in the source queue when the hand-off commits:
    // the manual hand-off does not take the source's queue lock the way the
    // automatic one does, so nothing has looked at the row.
    let handle = rig.core.doc_host.open(&source).unwrap();
    let guard = handle.test_queue_drain_guard().await;
    handle.doc().push_queued(&left_behind("left-behind-message", "Decide the release date")).unwrap();
    let successor = hand_off_by_hand(&rig, &source, "left-behind-handoff").await;
    assert_eq!(queue_ids(&rig.core, &source), vec!["left-behind-message".to_string()], "still held by the lock");
    drop(guard);

    wait_for(|| entries_with(&rig.core, &successor, "left-behind-message") == 1, "the message in the successor's transcript").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(entries_with(&rig.core, &successor, "left-behind-message"), 1);
    assert_eq!(entries_with(&rig.core, &source, "left-behind-message"), 0, "the old Manager never ran it");
    assert!(queue_ids(&rig.core, &source).is_empty());
    assert_eq!(mock_turns_with(&rig.mock, "Decide the release date"), 1);

    // A manual retry of the hand-off (same operation) changes nothing for it.
    let retry = rig.client.call(methods::HAND_OFF_ORCHESTRATOR, json!({
        "chatId": source, "summary": "Continue managing", "archive": true, "operationId": "left-behind-handoff",
    })).await.unwrap();
    assert_eq!(retry["chatId"], successor.as_str());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(mock_turns_with(&rig.mock, "Decide the release date"), 1);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_synced_late_to_the_previous_manager_reaches_the_successor_once_across_a_retry() {
    let rig = rig().await;
    let (source, successor) = handed_off_manager(&rig, "late-sync").await;
    // Another device wrote the row while offline; it merges into the old
    // chat's doc after the hand-off, bypassing every send path.
    rig.core.doc_host.open(&source).unwrap().doc()
        .push_queued(&left_behind("late-sync-message", "Late synced question")).unwrap();
    wait_for(|| entries_with(&rig.core, &successor, "late-sync-message") == 1, "the late message at the successor").await;

    // Its client never saw an acknowledgement, so it sends the same message
    // (same id) to the old chat again: the send follows the hand-off and
    // finds the message already delivered.
    rig.client.call(methods::QUEUE_MESSAGE, json!({
        "chatId": source, "messageId": "late-sync-message", "text": "Late synced question",
        "attachments": [], "holdForTurnEnd": true,
    })).await.unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(entries_with(&rig.core, &successor, "late-sync-message"), 1);
    assert_eq!(entries_with(&rig.core, &source, "late-sync-message"), 0);
    assert!(queue_ids(&rig.core, &source).is_empty() && queue_ids(&rig.core, &successor).is_empty());
    assert_eq!(mock_turns_with(&rig.mock, "Late synced question"), 1);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_left_on_the_previous_manager_survives_a_restart_and_reaches_the_successor_once() {
    let rig = rig().await;
    let (source, successor) = handed_off_manager(&rig, "restart-left").await;
    // The forward is held, as if the host stopped before reaching the row.
    rig.core.sessions.agent_tokens().manager_status()
        .set_test_hook(Some(Arc::new(|event, _| event == "handoff_queue_forward")));
    rig.core.doc_host.open(&source).unwrap().doc()
        .push_queued(&left_behind("restart-left-message", "Question across a restart")).unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(queue_ids(&rig.core, &source), vec!["restart-left-message".to_string()]);
    rig.core.doc_host.persist_chat_now(&source).unwrap();
    rig.core.workspace.persist_registry_now().unwrap();

    let Rig { _tmp, core, mock, client, root, .. } = rig;
    drop(client);
    core.shutdown().await;
    drop(core);
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(mock.clone()));
    let restarted = EngineCore::assemble(&root.join("data"), Arc::new(registry), HarnessId::Mock, None).unwrap();
    // Nobody opens the old chat again; the host does, and the message moves.
    wait_for(|| entries_with(&restarted, &successor, "restart-left-message") == 1, "the message at the successor after restart").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(entries_with(&restarted, &successor, "restart-left-message"), 1);
    assert_eq!(entries_with(&restarted, &source, "restart-left-message"), 0);
    assert!(queue_ids(&restarted, &source).is_empty());
    assert_eq!(mock_turns_with(&mock, "Question across a restart"), 1);
    restarted.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_left_on_a_twice_handed_off_manager_reaches_the_latest_successor_once() {
    let rig = rig().await;
    let (source, first) = handed_off_manager(&rig, "twice").await;
    // A different hand-off operation on the successor extends the chain.
    let second = hand_off_by_hand(&rig, &first, "twice-second-handoff").await;
    assert_ne!(first, second);
    rig.core.doc_host.open(&source).unwrap().doc()
        .push_queued(&left_behind("twice-message", "Question for the newest Manager")).unwrap();
    wait_for(|| entries_with(&rig.core, &second, "twice-message") == 1, "the message at the newest successor").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(entries_with(&rig.core, &second, "twice-message"), 1);
    assert_eq!(entries_with(&rig.core, &first, "twice-message"), 0);
    assert_eq!(entries_with(&rig.core, &source, "twice-message"), 0);
    assert_eq!(mock_turns_with(&rig.mock, "Question for the newest Manager"), 1);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_held_for_an_edit_stays_put_until_the_edit_ends_and_the_successor_is_told() {
    let rig = rig().await;
    let (source, successor) = handed_off_manager(&rig, "held-edit").await;
    let mut row = left_behind("held-edit-message", "Half-edited question");
    row.delivery_gate = Some(mast_doc::QueueDeliveryGate::ReviewRequired {
        previous_lease_id: "lease".into(), owner_device_id: "dev-b".into(), since_ms: 1, base_text_hash: "hash".into(),
    });
    let handle = rig.core.doc_host.open(&source).unwrap();
    handle.doc().push_queued(&row).unwrap();
    wait_for(|| rig.core.doc_host.open(&successor).unwrap().doc().read_entries().unwrap().iter().any(|entry| entry.parts.iter()
        .any(|part| matches!(part, mast_doc::MessagePart::Text { text, .. } if text.contains("waiting on an open edit or review")))),
        "the successor to be told about the held message").await;
    assert_eq!(queue_ids(&rig.core, &source), vec!["held-edit-message".to_string()]);
    assert_eq!(entries_with(&rig.core, &successor, "held-edit-message"), 0);
    assert_eq!(entries_with(&rig.core, &source, "held-edit-message"), 0, "the old Manager does not run it either");

    // The user finishes the edit: the edited text, not the held one, moves.
    handle.doc().set_queued_text("held-edit-message", "Finished question", 2).unwrap();
    handle.doc().set_queued_delivery_gate("held-edit-message", None).unwrap();
    wait_for(|| entries_with(&rig.core, &successor, "held-edit-message") == 1, "the edited message at the successor").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(mock_turns_with(&rig.mock, "Finished question"), 1);
    assert_eq!(mock_turns_with(&rig.mock, "Half-edited question"), 0);
    assert!(queue_ids(&rig.core, &source).is_empty());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_the_successor_already_claimed_is_not_forwarded_a_second_time() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let rig = rig().await;
    let (source, successor) = handed_off_manager(&rig, "claimed").await;
    // The successor took the message for delivery and its host died before
    // dispatching it: only the durable claim is left. The old chat still has
    // the same row (a retry or another device wrote it there too).
    let hold = Arc::new(AtomicBool::new(true));
    let crash = Arc::new(AtomicBool::new(true));
    {
        let (hold, crash, successor) = (hold.clone(), crash.clone(), successor.clone());
        rig.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, chat| match event {
            "handoff_queue_forward" => hold.load(Ordering::Acquire),
            "queued_delivery_crash_after_take" => crash.load(Ordering::Acquire) && chat == successor,
            _ => false,
        })));
    }
    let target = rig.core.doc_host.open(&successor).unwrap();
    target.doc().push_queued(&left_behind("claimed-message", "Already claimed question")).unwrap();
    wait_for(|| target.doc().delivery_claims().unwrap().len() == 1, "the successor's claim").await;
    rig.core.doc_host.open(&source).unwrap().doc()
        .push_queued(&left_behind("claimed-message", "Already claimed question")).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(queue_ids(&rig.core, &source), vec!["claimed-message".to_string()]);

    // The host comes back: the forward runs before the successor's own recovery.
    crash.store(false, Ordering::Release);
    hold.store(false, Ordering::Release);
    rig.core.doc_host.open(&source).unwrap().doc()
        .push_queued(&left_behind("claimed-poke", "Poke the forward")).unwrap();
    wait_for(|| queue_ids(&rig.core, &source).is_empty(), "the old chat's queue to be forwarded").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    // The claimed message is recovered once, at the head behind its review
    // gate (so the poke waits behind it), and is never run twice.
    let rows = target.doc().read_queue().unwrap();
    assert!(rows.iter().any(|row| row.id == "claimed-poke"), "the rest of the queue was forwarded");
    assert_eq!(rows.iter().filter(|row| row.id == "claimed-message").count(), 1);
    assert!(rows.iter().all(|row| row.id != "claimed-message" || row.delivery_gate.is_some()));
    assert_eq!(entries_with(&rig.core, &successor, "claimed-message"), 0);
    assert_eq!(mock_turns_with(&rig.mock, "Already claimed question"), 0);
    assert!(target.doc().delivery_claims().unwrap().is_empty());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn handoff_successor_keeps_the_renamed_source_title_across_retry_and_restart() {
    let rig = rig().await;
    let source = launch(&rig, &params(&rig, "title-source", "Start")).await.unwrap().chat_id;
    settle(&rig, &source).await;
    rig.core.workspace.rename_chat(&source, "My renamed chat").unwrap();
    let handoff = json!({
        "chatId": source, "summary": "Continue", "archive": true, "operationId": "title-successor",
    });
    let reply = rig.client.call(methods::HAND_OFF_ORCHESTRATOR, handoff.clone()).await.unwrap();
    let successor = reply["chatId"].as_str().unwrap().to_owned();
    let title = |core: &EngineCore, id: &str| core.workspace.chat(id).unwrap().unwrap().title;
    assert_eq!(title(&rig.core, &successor).as_deref(), Some("My renamed chat"));

    // A lost reply retried with the same operation, after the user renames the
    // source again, neither re-copies nor overwrites the successor's title.
    rig.core.workspace.rename_chat(&source, "Renamed later").unwrap();
    let retry = rig.client.call(methods::HAND_OFF_ORCHESTRATOR, handoff).await.unwrap();
    assert_eq!(retry["chatId"], successor.as_str());
    assert_eq!(title(&rig.core, &successor).as_deref(), Some("My renamed chat"));

    rig.core.workspace.persist_registry_now().unwrap();
    let Rig { _tmp, core, mock, client, root, .. } = rig;
    drop(client);
    core.shutdown().await;
    drop(core);
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(mock.clone()));
    let restarted = EngineCore::assemble(&root.join("data"), Arc::new(registry), HarnessId::Mock, None).unwrap();
    assert_eq!(title(&restarted, &successor).as_deref(), Some("My renamed chat"));
    restarted.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn handoff_from_a_renamed_worker_keeps_its_title_over_the_item_name() {
    let rig = rig().await;
    let parent = launch(&rig, &params(&rig, "worker-title-parent", "Start")).await.unwrap().chat_id;
    let worker = launch(&rig, &CreateChatForWorkItemParams {
        parent_chat_id: Some(parent),
        ..params(&rig, "worker-title-source", "Work")
    }).await.unwrap().chat_id;
    settle(&rig, &worker).await;
    rig.core.workspace.rename_chat(&worker, "My renamed worker").unwrap();
    let reply = rig.client.call(methods::HAND_OFF_ORCHESTRATOR, json!({
        "chatId": worker, "summary": "Continue", "archive": true, "operationId": "worker-title-successor",
    })).await.unwrap();
    let successor = rig.core.workspace.chat(reply["chatId"].as_str().unwrap()).unwrap().unwrap();
    assert_eq!(successor.title.as_deref(), Some("My renamed worker"));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn project_document_inventory_remains_available_after_manager_handoff() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "inventory-manager", "Manage project"))
        .await.unwrap().chat_id;
    let initial: serde_json::Value = rig.client.call(methods::PROJECT_DOCUMENT_INVENTORY,
        json!({"spaceId": SPACE, "projectId": rig.item, "scan": true})).await.unwrap();
    rig.client.call(methods::HAND_OFF_ORCHESTRATOR,
        json!({"chatId": source, "summary": "Continue managing", "archive": false, "operationId": "inventory-manager-successor"})).await.unwrap();
    let fresh = mast_rpc::memory_client(rig.core.rpc_service());
    let after: serde_json::Value = fresh.call(methods::READ_PROJECT_DOCUMENT_INVENTORY,
        json!({"spaceId": SPACE, "projectId": rig.item})).await.unwrap();
    assert_eq!(after["inventory"]["taskId"], initial["taskId"]);
    assert!(after["inventory"]["pending"].as_array().unwrap().iter().any(|p| p.as_str().unwrap().contains("out of date")));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn duplicate_manager_starts_and_retries_never_create_a_second_chat() {
    let rig = rig().await;
    mark_project(&rig).await;
    let first = manager_params(&rig, "manager-dup", "Plan the launch");
    let reply = launch(&rig, &first).await.unwrap();

    // A transport retry (same operation id and inputs) returns the same chat.
    let retry = launch(&rig, &first).await.unwrap();
    assert_eq!(retry.chat_id, reply.chat_id);

    // A second click in another dialog (new operation id) is refused, not
    // adopted over, and creates nothing.
    let second = launch(&rig, &manager_params(&rig, "manager-dup-2", "Plan it again"))
        .await
        .unwrap_err();
    assert_eq!(second.code, WorkOutlineErrorCode::OperationConflict);
    assert!(second.message.contains("already started"), "{}", second.message);
    assert!(second.message.contains("wasn't sent"), "{}", second.message);
    // C42: it names the chat holding the role, whether it is live, and what
    // the caller can do instead.
    assert!(
        second.message.starts_with(&format!("This project's Manager already started in chat {} (live", reply.chat_id)),
        "{}",
        second.message
    );
    for hint in ["send_message", "hand_off_orchestrator"] {
        assert!(second.message.contains(hint), "{hint}: {}", second.message);
    }

    assert_eq!(chat_count(&rig), 1);
    assert!(
        rig.core
            .workspace
            .chat(&derive_id("manager-dup-2", roles::CHAT))
            .unwrap()
            .is_none()
    );
    assert_eq!(manager_chat(&rig).as_deref(), Some(reply.chat_id.as_str()));
    let role = rig
        .core
        .workspace
        .standing_role(mast_proto::StandingRoleKind::Manager, &rig.item)
        .unwrap();
    assert_eq!(role.chain.len(), 1);

    // The operation id is bound to the role: replaying it as a plain launch
    // is a conflict rather than a second, unadopted chat.
    let plain = launch(&rig, &params(&rig, "manager-dup", "Plan the launch"))
        .await
        .unwrap_err();
    assert_eq!(plain.code, WorkOutlineErrorCode::OperationConflict);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn crash_around_role_adoption_then_retry_yields_one_chat_holding_the_role() {
    for (index, step) in [LaunchStep::Assigned, LaunchStep::RoleAdopted, LaunchStep::TurnQueued]
        .into_iter()
        .enumerate()
    {
        let rig = rig().await;
        mark_project(&rig).await;
        let launcher = service(&rig);
        let op = format!("manager-crash-{index}");
        let prompt = format!("manager crash {index}");
        let p = manager_params(&rig, &op, &prompt);
        launcher.inject_fault(Some(step));
        assert!(launcher.create_chat_for_work_item(&p).await.is_err(), "{step:?} must fail");

        let reply = launcher
            .create_chat_for_work_item(&p)
            .await
            .unwrap_or_else(|e| panic!("retry after {step:?}: {e}"));
        wait_for(|| turns_with(&rig, &prompt).len() == 1, "the launched turn").await;
        launcher.create_chat_for_work_item(&p).await.unwrap();

        assert_eq!(chat_count(&rig), 1, "one chat after {step:?}");
        assert_eq!(manager_chat(&rig).as_deref(), Some(reply.chat_id.as_str()));
        let role = rig
            .core
            .workspace
            .standing_role(mast_proto::StandingRoleKind::Manager, &rig.item)
            .unwrap();
        assert_eq!(role.chain, [reply.chat_id.clone()], "adopted once after {step:?}");
        assert_eq!(turns_with(&rig, &prompt).len(), 1, "one Run after {step:?}");
        rig.core.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_launch_for_a_plain_item_is_refused_before_anything_is_written() {
    let rig = rig().await;
    let error = launch(&rig, &manager_params(&rig, "manager-plain", "Plan"))
        .await
        .unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Invalid);
    assert!(error.message.contains("Only a project"), "{}", error.message);
    assert_eq!(chat_count(&rig), 0);
    assert_eq!(manager_chat(&rig), None);
    rig.core.shutdown().await;
}

fn provisional_chats(rig: &Rig) -> Vec<mast_proto::Chat> {
    rig.core
        .workspace
        .provisional_role_chats(mast_proto::StandingRoleKind::Manager, &rig.item)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unstarted_first_chat_is_hidden_takes_no_message_and_does_not_block_a_new_start() {
    let rig = rig().await;
    mark_project(&rig).await;
    let launcher = service(&rig);
    launcher.inject_fault(Some(LaunchStep::Assigned));
    let a = manager_params(&rig, "manager-hide-a", "first try");
    assert!(launcher.create_chat_for_work_item(&a).await.is_err());

    // Hidden wherever superseded role chats are hidden, and not the Manager.
    let hidden = provisional_chats(&rig);
    assert_eq!(hidden.len(), 1);
    assert!(hidden[0].is_standing_role_predecessor());
    assert_eq!(manager_chat(&rig), None);
    // An ordinary message cannot reach it.
    assert!(rig.core.doc_host.queue_message(&hidden[0].id, "hello", Vec::new()).is_err());

    // A later start makes its own chat and becomes the Manager; the abandoned
    // one stays hidden and never runs anything.
    let b = manager_params(&rig, "manager-hide-b", "second try");
    let reply = launcher.create_chat_for_work_item(&b).await.unwrap();
    assert_ne!(reply.chat_id, hidden[0].id);
    wait_for(|| turns_with(&rig, "second try").len() == 1, "the second message").await;
    assert_eq!(manager_chat(&rig).as_deref(), Some(reply.chat_id.as_str()));
    assert_eq!(provisional_chats(&rig).len(), 1, "the abandoned chat stays hidden");
    assert!(turns_with(&rig, "first try").is_empty());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_unstarted_chat_does_not_block_a_restart() {
    let rig = rig().await;
    mark_project(&rig).await;
    let launcher = service(&rig);
    launcher.inject_fault(Some(LaunchStep::ChatCreated));
    let a = manager_params(&rig, "manager-del-a", "first try");
    assert!(launcher.create_chat_for_work_item(&a).await.is_err());
    let doomed = provisional_chats(&rig).remove(0).id;
    rig.client
        .call(methods::MUTATE, json!({ "op": "deleteChat", "chatId": doomed }))
        .await
        .unwrap();

    let b = manager_params(&rig, "manager-del-b", "second try");
    let reply = launcher.create_chat_for_work_item(&b).await.unwrap();
    assert_ne!(reply.chat_id, doomed);
    assert_eq!(manager_chat(&rig).as_deref(), Some(reply.chat_id.as_str()));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_queued_its_message_is_surfaced_by_the_next_attempt_which_sends_nothing() {
    let rig = rig().await;
    mark_project(&rig).await;
    let launcher = service(&rig);
    launcher.inject_fault(Some(LaunchStep::TurnQueued));
    let a = manager_params(&rig, "manager-rec-a", "queued before the stop");
    assert!(launcher.create_chat_for_work_item(&a).await.is_err());
    wait_for(|| turns_with(&rig, "queued before the stop").len() == 1, "the queued turn").await;
    assert_eq!(manager_chat(&rig), None, "queued but not yet the Manager");
    let first = provisional_chats(&rig).remove(0).id;

    // A different first message is refused, but the chat that is already
    // running becomes the visible Manager, and the new message is not sent.
    let b = manager_params(&rig, "manager-rec-b", "a different message");
    let refused = launcher.create_chat_for_work_item(&b).await.unwrap_err();
    assert_eq!(refused.code, WorkOutlineErrorCode::OperationConflict);
    assert!(refused.message.contains("wasn't sent"), "{}", refused.message);
    assert_eq!(manager_chat(&rig).as_deref(), Some(first.as_str()));
    assert!(provisional_chats(&rig).is_empty());
    assert_eq!(chat_count(&rig), 1);
    assert_eq!(user_messages(&rig, &first), 1);
    assert!(turns_with(&rig, "a different message").is_empty());
    // The recovery's activation is on disk when the refusal returns.
    let disk = registry_on_disk(&rig);
    assert_eq!(
        disk.standing_role_chat(mast_proto::StandingRoleKind::Manager, &rig.item).as_deref(),
        Some(first.as_str())
    );
    assert!(disk.chat(&first).unwrap().unwrap().standing_role_provisional().is_none());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_recovery_of_a_queued_start_survives_an_engine_restart() {
    let rig = rig().await;
    mark_project(&rig).await;
    let launcher = service(&rig);
    launcher.inject_fault(Some(LaunchStep::TurnQueued));
    let a = manager_params(&rig, "manager-rst-a", "queued before the restart");
    assert!(launcher.create_chat_for_work_item(&a).await.is_err());
    let first = provisional_chats(&rig).remove(0).id;
    let b = manager_params(&rig, "manager-rst-b", "after the restart");
    rig.core.workspace.flush();
    // Drop the first engine so its data-dir lock is released, as a restart does.
    let old_core = rig.core;
    old_core.shutdown().await;
    drop(old_core);
    drop(launcher);

    let harnesses = HarnessRegistry::new();
    harnesses.register(Arc::new(rig.mock.clone()));
    let core = EngineCore::assemble(&rig.root.join("data"), Arc::new(harnesses), HarnessId::Mock, None)
        .expect("engine core reassembles");
    assert!(
        core.doc_host
            .has_launch_command(&first, &derive_id("manager-rst-a", roles::COMMAND))
            .unwrap(),
        "the queued message was saved"
    );
    let launcher = WorkItemLaunchService::new(
        core.workspace.clone(),
        core.doc_host.clone(),
        core.sessions.clone(),
        ExecutionScopeService::new(core.workspace.clone(), core.repos.clone()),
    );
    let refused = launcher.create_chat_for_work_item(&b).await.unwrap_err();
    assert_eq!(refused.code, WorkOutlineErrorCode::OperationConflict);
    assert_eq!(
        core.workspace
            .standing_role_chat(mast_proto::StandingRoleKind::Manager, &rig.item)
            .as_deref(),
        Some(first.as_str())
    );
    core.shutdown().await;
}

/// The directory holding the engine's `docs.sqlite3`, wherever the profile
/// layout put it under the rig's temp tree.
fn find_docs_dir(root: &Path) -> Option<PathBuf> {
    for entry in std::fs::read_dir(root).ok()?.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_docs_dir(&path) {
                return Some(found);
            }
        } else if path.file_name().is_some_and(|name| name == "docs.sqlite3") {
            return path.parent().map(Path::to_path_buf);
        }
    }
    None
}

fn registry_on_disk(rig: &Rig) -> mast_doc::RegistryDoc {
    let dir = find_docs_dir(&rig.root).expect("the engine's docs database under the rig");
    let store = mast_sync::DocsStore::open(&dir).expect("a second reader opens the database");
    let bytes = store
        .load_snapshot(mast_doc::REGISTRY_DOC_ID)
        .unwrap()
        .expect("a saved registry snapshot");
    mast_doc::RegistryDoc::from_bytes(&bytes, "disk-reader").expect("the snapshot decodes")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_provisional_chat_takes_no_continue_queue_or_relayed_message() {
    let rig = rig().await;
    mark_project(&rig).await;
    let launcher = service(&rig);
    launcher.inject_fault(Some(LaunchStep::Assigned));
    let a = manager_params(&rig, "manager-intake-a", "first try");
    assert!(launcher.create_chat_for_work_item(&a).await.is_err());
    let chat = provisional_chats(&rig).remove(0).id;

    // The work-item continue path.
    assert!(continue_chat(&rig, &chat, "continue-op", "sneak in").await.is_err());
    // A direct queue with a caller-chosen command id (the path agents and
    // scheduled runs use).
    let payload = SessionCommandPayload::Run {
        request: run_request("sneak in", "/tmp"),
        message_id: "sneak-message".into(),
    };
    assert!(rig
        .core
        .doc_host
        .queue_command_with_id(&chat, "sneak-command", payload.clone())
        .is_err());
    // A command relayed from another device.
    let relayed = SessionCommandEntry {
        id: "relay-command".into(),
        payload,
        issued_by: "dev-b".into(),
        issued_at: 0,
        based_on: None,
        expires_at: None,
        status: SessionCommandStatus::Pending,
        resolution: None,
        source_chat_id: None,
    };
    assert!(rig.core.doc_host.ingest_relayed_command(&chat, relayed).await.is_err());
    assert_eq!(commands(&rig, &chat).len(), 0, "nothing reached the chat");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_provisional_chat_and_its_binding_are_on_disk_before_the_message_is_queued() {
    let rig = rig().await;
    mark_project(&rig).await;
    let launcher = service(&rig);
    // Stop right before the first message is queued, with no flush and no
    // graceful shutdown: only what the launch itself saved is on disk.
    launcher.inject_fault(Some(LaunchStep::RegistryPersisted));
    let a = manager_params(&rig, "manager-disk-a", "queued after the save");
    assert!(launcher.create_chat_for_work_item(&a).await.is_err());
    let chat = derive_id("manager-disk-a", roles::CHAT);

    let disk = registry_on_disk(&rig);
    let row = disk.chat(&chat).unwrap().expect("the chat row is on disk");
    assert!(row.is_provisional_for(mast_proto::StandingRoleKind::Manager, &rig.item));
    let inputs = disk.work_outline_inputs(SPACE, true);
    assert!(inputs.assignments.iter().any(|a| a.id == chat), "the assignment is on disk");
    assert!(
        inputs.chat_execution_bindings.iter().any(|b| b.id == chat),
        "the binding is on disk"
    );
    assert!(commands(&rig, &chat).is_empty(), "no message queued yet");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_successful_manager_start_has_its_adoption_on_disk_when_it_returns() {
    let rig = rig().await;
    mark_project(&rig).await;
    let reply = launch(&rig, &manager_params(&rig, "manager-done", "Plan"))
        .await
        .unwrap();
    // No flush and no shutdown first.
    let disk = registry_on_disk(&rig);
    assert_eq!(
        disk.standing_role_chat(mast_proto::StandingRoleKind::Manager, &rig.item).as_deref(),
        Some(reply.chat_id.as_str())
    );
    let row = disk.chat(&reply.chat_id).unwrap().unwrap();
    assert!(row.standing_role_provisional().is_none(), "the marker is cleared on disk too");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_manager_start_reuses_the_clean_worktree_an_interrupted_attempt_created() {
    let rig = rig().await;
    mark_project(&rig).await;
    let launcher = service(&rig);
    launcher.inject_fault(Some(LaunchStep::ChatCreated));
    let mut a = manager_params(&rig, "manager-wt-a", "first try");
    a.worktree_choice = Some(WorktreeChoice::CreateNew { name: "manager wt".into() });
    assert!(launcher.create_chat_for_work_item(&a).await.is_err());

    // The next attempt asks for the same name and is not blocked by the
    // worktree the interrupted one left behind.
    let mut b = manager_params(&rig, "manager-wt-b", "second try");
    b.worktree_choice = Some(WorktreeChoice::CreateNew { name: "manager wt".into() });
    let reply = launcher.create_chat_for_work_item(&b).await.unwrap();
    assert!(reply.execution_root.contains(".worktrees"), "{}", reply.execution_root);
    assert_eq!(manager_chat(&rig).as_deref(), Some(reply.chat_id.as_str()));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_provisional_chat_drains_its_launch_message_even_when_reissued_and_rejects_others() {
    let rig = rig().await;
    mark_project(&rig).await;
    let launcher = service(&rig);
    launcher.inject_fault(Some(LaunchStep::Assigned));
    let a = manager_params(&rig, "manager-reissue-a", "first try");
    assert!(launcher.create_chat_for_work_item(&a).await.is_err());
    let chat = provisional_chats(&rig).remove(0).id;
    let handle = rig.core.doc_host.open(&chat).unwrap();
    let entry = |id: &str, message: String, prompt: &str| SessionCommandEntry {
        id: id.into(),
        payload: SessionCommandPayload::Run {
            request: run_request(prompt, &rig.repo.to_string_lossy()),
            message_id: message,
        },
        issued_by: rig.core.workspace.device_id().to_owned(),
        // Recent, or the drain expires it as stale.
        issued_at: chrono::Utc::now().timestamp_millis(),
        based_on: None,
        expires_at: None,
        status: SessionCommandStatus::Pending,
        resolution: None,
        source_chat_id: None,
    };
    // What a retry of a rejected or expired launch writes: the launch's
    // message under a NEW command id. And a message nobody authorized.
    let reissue = entry("reissued-command", derive_id("manager-reissue-a", roles::MESSAGE), "reissued launch");
    let stray = entry("stray-command", "stray-message".into(), "stray message");
    handle.doc().queue_command(&reissue).unwrap();
    handle.doc().queue_command(&stray).unwrap();
    rig.core.doc_host.drain_commands(&handle).await;

    wait_for(|| turns_with(&rig, "reissued launch").len() == 1, "the reissued launch message").await;
    assert!(turns_with(&rig, "stray message").is_empty());
    let stray_entry = commands(&rig, &chat).into_iter().find(|c| c.id == "stray-command").unwrap();
    assert_eq!(stray_entry.status, SessionCommandStatus::Rejected);
    assert!(stray_entry.resolution.unwrap_or_default().contains("not started yet"));

    // After the role adopts the chat, a user's Retry Delivery must not
    // re-issue the refused message: the rejection is final.
    rig.core
        .workspace
        .activate_standing_role_chat(mast_proto::StandingRoleKind::Manager, &rig.item, &chat, &[])
        .expect("the provisional chat activates");
    rig.core.doc_host.retry_delivery(&chat).unwrap();
    rig.core.doc_host.drain_commands(&handle).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(turns_with(&rig, "stray message").is_empty(), "the refused message never ran");
    let stray_commands: Vec<_> = commands(&rig, &chat)
        .into_iter()
        .filter(|c| matches!(&c.payload, SessionCommandPayload::Run { message_id, .. } if message_id == "stray-message"))
        .collect();
    assert_eq!(stray_commands.len(), 1, "no re-issued attempt: {stray_commands:?}");
    assert_eq!(stray_commands[0].status, SessionCommandStatus::Rejected);
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// Project work queues: adding ready work starts or reuses the Manager
// ---------------------------------------------------------------------------

async fn create_child(rig: &Rig, op: &str, title: &str) -> String {
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "createWorkItem", "spaceId": SPACE, "parentWorkItemId": rig.item,
                    "title": title, "operationId": op }),
        )
        .await
        .unwrap();
    derive_id(op, roles::ITEM)
}

async fn queue_item(rig: &Rig, op: &str, item: &str) {
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "setQueuePosition", "workItemId": item,
                    "change": { "type": "place", "placement": { "type": "last" } },
                    "operationId": op }),
        )
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn queuing_ready_work_starts_the_manager_then_later_work_reuses_it() {
    let rig = rig().await;
    mark_project(&rig).await;
    assert_eq!(manager_chat(&rig), None, "no Manager before anything is queued");

    // The entry point: queue one item in a project that has no Manager.
    let first = create_child(&rig, "queue-item-a", "Ticket A").await;
    queue_item(&rig, "queue-a", &first).await;
    wait_for(|| manager_chat(&rig).is_some(), "the queue to start the Manager").await;
    let manager = manager_chat(&rig).unwrap();
    wait_for(|| user_messages(&rig, &manager) == 1, "the item in the Manager's first message").await;
    let delivered = rig
        .core
        .doc_host
        .open(&manager)
        .unwrap()
        .doc()
        .read_entries()
        .unwrap()
        .into_iter()
        .filter(|entry| entry.role == MessageRole::User)
        .flat_map(|entry| entry.parts)
        .filter_map(|part| match part {
            mast_doc::MessagePart::Text { text, .. } => Some(text),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(delivered.contains(&first) && delivered.contains("Ticket A"), "{delivered}");

    // More ready work waits behind the first and never starts a second Manager.
    let second = create_child(&rig, "queue-item-b", "Ticket B").await;
    queue_item(&rig, "queue-b", &second).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(manager_chat(&rig).as_deref(), Some(manager.as_str()));
    assert_eq!(user_messages(&rig, &manager), 1, "Ticket A's offer is not repeated");
    let status = rig.core.orchestrator_wakes.status(&manager);
    assert!(status.held.is_empty(), "B waits for A: {:?}", status.held);

    // Once A is done, the same Manager is offered B as a queue wake.
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "updateWorkItem", "workItemId": first,
                    "changes": { "status": "completed" }, "operationId": "queue-a-done" }),
        )
        .await
        .unwrap();
    let wakes = rig.core.orchestrator_wakes.clone();
    wait_for(
        || {
            wakes
                .status(&manager)
                .held
                .iter()
                .any(|event| event.summary.contains("Ticket B"))
        },
        "a queue wake for Ticket B",
    )
    .await;
    assert_eq!(manager_chat(&rig).as_deref(), Some(manager.as_str()), "the Manager is reused");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_queue_starts_no_manager_until_resumed() {
    let rig = rig().await;
    mark_project(&rig).await;
    let pause = |paused: bool, op: &'static str| {
        rig.client.call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "setQueuePaused", "workItemId": rig.item, "paused": paused, "operationId": op }),
        )
    };
    pause(true, "queue-pause").await.unwrap();
    let item = create_child(&rig, "paused-item", "Held ticket").await;
    queue_item(&rig, "paused-queue", &item).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(manager_chat(&rig), None, "paused: nothing starts the Manager");

    pause(false, "queue-resume").await.unwrap();
    wait_for(|| manager_chat(&rig).is_some(), "resume to start the Manager").await;
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_ready_item_is_offered_once_across_repeats_and_restarts() {
    use mast_engine::work_queue::WorkQueueDispatcher;
    let rig = rig().await;
    mark_project(&rig).await;
    // The project already has a Manager, so queued work is offered by wake.
    launch(&rig, &manager_params(&rig, "offer-manager", "Plan")).await.unwrap();
    let item = create_child(&rig, "offer-item", "Offered ticket").await;
    queue_item(&rig, "offer-queue", &item).await;
    let snapshot = mast_doc::materialize_work_outline(
        SPACE,
        &rig.core.workspace.work_outline_inputs(SPACE),
    );
    let store = rig.root.join("offers-test.json");
    let build = |store: Option<PathBuf>| {
        WorkQueueDispatcher::new(
            rig.core.workspace.clone(),
            service(&rig),
            rig.core.orchestrator_wakes.clone(),
            None,
        )
        .with_dispatch_records(records_at(&rig, store))
    };

    // Repeated passes make one offer, whatever the wake core's own dedupe
    // window would let through.
    let first = build(Some(store.clone()));
    first.evaluate(&snapshot).await;
    first.evaluate(&snapshot).await;
    first.evaluate(&snapshot).await;
    assert_eq!(first.offers_made(), 1);
    let saved = std::fs::read_to_string(&store).expect("the offer is saved");
    assert!(saved.contains(&item), "{saved}");

    // A restart loses the wake it rode on, so the unanswered offer is made
    // again, once: attempt 2 on the same record.
    let restarted = build(Some(store.clone()));
    restarted.evaluate(&snapshot).await;
    restarted.evaluate(&snapshot).await;
    assert_eq!(restarted.offers_made(), 1);
    let records = records_at(&rig, Some(store.clone())).records_for_item(&item);
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].attempt, 2);

    // Control: with nothing remembered, the same snapshot is offered again.
    let fresh = build(None);
    fresh.evaluate(&snapshot).await;
    assert_eq!(fresh.offers_made(), 1);

    // Once the item stops being ready, its remembered offer is pruned.
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "updateWorkItem", "workItemId": item,
                    "changes": { "status": "completed" }, "operationId": "offer-done" }),
        )
        .await
        .unwrap();
    let after = mast_doc::materialize_work_outline(
        SPACE,
        &rig.core.workspace.work_outline_inputs(SPACE),
    );
    restarted.evaluate(&after).await;
    let pruned = std::fs::read_to_string(&store).expect("the store is rewritten");
    assert!(!pruned.contains(&item), "{pruned}");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dependent_is_offered_once_after_its_prerequisites_pull_request_merges() {
    use mast_engine::work_queue::WorkQueueDispatcher;
    use mast_proto::work_status::PullRequestFacts;
    use std::sync::Mutex;
    let rig = rig().await;
    mark_project(&rig).await;
    launch(&rig, &manager_params(&rig, "dep-manager", "Plan")).await.unwrap();
    // The implementation is in the project but not queued. The review needs it
    // landed, and an independent item sits ahead of the review in the queue.
    let implementation = create_child(&rig, "dep-impl", "Implementation").await;
    let independent = create_child(&rig, "dep-other", "Independent").await;
    let review = create_child(&rig, "dep-review", "Review").await;
    let second = create_child(&rig, "dep-second", "Second prerequisite").await;
    queue_item(&rig, "dep-q1", &independent).await;
    queue_item(&rig, "dep-q2", &review).await;
    let client = &rig.client;
    let mutate = |body: serde_json::Value| async move { client.call(methods::WORK_OUTLINE_MUTATE, body).await.unwrap() };
    mutate(json!({ "op": "createWorkItemExternalReference", "workItemId": implementation,
        "provider": "github", "referenceType": "pullRequest", "externalId": "acme/repo#21",
        "url": "https://github.com/acme/repo/pull/21", "operationId": "dep-pr" })).await;
    mutate(json!({ "op": "setQueuePosition", "workItemId": implementation,
        "change": { "type": "setCompletion", "completion": "landed" }, "operationId": "dep-landed" })).await;
    mutate(json!({ "op": "setQueuePosition", "workItemId": review,
        "change": { "type": "setPrerequisites", "workItemIds": [implementation] }, "operationId": "dep-requires" })).await;
    let snapshot_now = || {
        mast_doc::materialize_work_outline(SPACE, &rig.core.workspace.work_outline_inputs(SPACE))
    };
    let store = rig.root.join("dependent-offers-test.json");
    let facts = Arc::new(Mutex::new(PullRequestFacts { state_known: true, open: true, ..Default::default() }));
    let build = || {
        let source = facts.clone();
        WorkQueueDispatcher::new(
            rig.core.workspace.clone(),
            service(&rig),
            rig.core.orchestrator_wakes.clone(),
            None,
        )
        .with_dispatch_records(records_at(&rig, Some(store.clone())))
        .with_pr_facts(move |url| {
            if url.ends_with("/21") { *source.lock().unwrap() } else { PullRequestFacts::default() }
        })
    };
    let remembered = || std::fs::read_to_string(&store).unwrap_or_default();

    // The independent item is offered, once, and the waiting review is not.
    let first = build();
    first.evaluate(&snapshot_now()).await;
    first.evaluate(&snapshot_now()).await;
    assert_eq!(first.offers_made(), 1);
    assert!(remembered().contains(&independent) && !remembered().contains(&review), "{}", remembered());
    // A restart re-offers what no Manager answered, once.
    let restarted = build();
    restarted.evaluate(&snapshot_now()).await;
    restarted.evaluate(&snapshot_now()).await;
    assert_eq!(restarted.offers_made(), 1);

    // The independent item finishes. The review still waits: its prerequisite's
    // pull request is open, so nothing is offered and nothing is remembered.
    mutate(json!({ "op": "updateWorkItem", "workItemId": independent,
        "changes": { "status": "completed" }, "operationId": "dep-other-done" })).await;
    let second_pass = build();
    second_pass.evaluate(&snapshot_now()).await;
    assert_eq!(second_pass.offers_made(), 0);
    assert!(!remembered().contains(&review), "{}", remembered());
    // The Space is held for the recheck clock, since a merge writes nothing to it.
    assert_eq!(second_pass.held_spaces(), 1);

    // The merge writes nothing to the registry, yet the review is offered once,
    // across a repeat and a restart.
    *facts.lock().unwrap() = PullRequestFacts { state_known: true, merged: true, ..Default::default() };
    second_pass.evaluate(&snapshot_now()).await;
    second_pass.evaluate(&snapshot_now()).await;
    assert_eq!(second_pass.offers_made(), 1);
    assert!(remembered().contains(&review), "{}", remembered());
    // A restart makes the unanswered offer again, once, and no more.
    let after_restart = build();
    after_restart.evaluate(&snapshot_now()).await;
    after_restart.evaluate(&snapshot_now()).await;
    assert_eq!(after_restart.offers_made(), 1);
    // A cold or failed PR cache reads the merge as unknown. The review is held, its
    // record stays, and the answer coming back does not offer it a second time.
    *facts.lock().unwrap() = PullRequestFacts::default();
    after_restart.evaluate(&snapshot_now()).await;
    assert!(remembered().contains(&review), "{}", remembered());
    *facts.lock().unwrap() = PullRequestFacts { state_known: true, merged: true, ..Default::default() };
    after_restart.evaluate(&snapshot_now()).await;
    assert_eq!(after_restart.offers_made(), 1);

    // A prerequisite added before a worker starts puts the review back to
    // waiting and drops its offered record. It is offered again once, when met.
    mutate(json!({ "op": "setQueuePosition", "workItemId": review,
        "change": { "type": "setPrerequisites", "workItemIds": [implementation, second] },
        "operationId": "dep-requires-two" })).await;
    after_restart.evaluate(&snapshot_now()).await;
    assert!(!remembered().contains(&review), "{}", remembered());
    mutate(json!({ "op": "updateWorkItem", "workItemId": second,
        "changes": { "status": "completed" }, "operationId": "dep-second-done" })).await;
    after_restart.evaluate(&snapshot_now()).await;
    after_restart.evaluate(&snapshot_now()).await;
    assert_eq!(after_restart.offers_made(), 2);
    assert!(remembered().contains(&review), "{}", remembered());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_landing_during_queue_evaluation_wakes_and_offers_the_dependent_once() {
    use mast_engine::work_queue::WorkQueueDispatcher;
    use std::sync::atomic::{AtomicBool, Ordering};
    let rig = rig().await;
    mark_project(&rig).await;
    launch(&rig, &manager_params(&rig, "mq-manager", "Plan")).await.unwrap();
    // The implementation is not queued and has no pull request. The review
    // needs it landed, and only the merge queue can say so.
    let implementation = create_child(&rig, "mq-impl", "Implementation").await;
    let review = create_child(&rig, "mq-review", "Review").await;
    queue_item(&rig, "mq-q", &review).await;
    let client = &rig.client;
    let mutate = |body: serde_json::Value| async move { client.call(methods::WORK_OUTLINE_MUTATE, body).await.unwrap() };
    mutate(json!({ "op": "setQueuePosition", "workItemId": implementation,
        "change": { "type": "setCompletion", "completion": "landed" }, "operationId": "mq-landed" })).await;
    mutate(json!({ "op": "setQueuePosition", "workItemId": review,
        "change": { "type": "setPrerequisites", "workItemIds": [implementation] }, "operationId": "mq-requires" })).await;
    let snapshot_now = || {
        mast_doc::materialize_work_outline(SPACE, &rig.core.workspace.work_outline_inputs(SPACE))
    };
    let store = rig.root.join("merge-queue-offers-test.json");
    let (landings, revision) = tokio::sync::watch::channel(0);
    let landed = AtomicBool::new(false);
    let dispatcher = WorkQueueDispatcher::new(
        rig.core.workspace.clone(),
        service(&rig),
        rig.core.orchestrator_wakes.clone(),
        None,
    )
    .with_dispatch_records(records_at(&rig, Some(store.clone())))
    .with_held_recheck(Duration::from_secs(3600))
    .with_landed_source(revision, move |id, _project| {
        if id != implementation {
            return false;
        }
        // The first lookup sees the old state and commits a landing before the
        // pass can decide whether the Space is held. The pending wake must
        // reevaluate the Space even though the registry marker is unchanged.
        let previously_landed = landed.swap(true, Ordering::SeqCst);
        if !previously_landed {
            landings.send_replace(1);
        }
        previously_landed
    });

    let cancel = tokio_util::sync::CancellationToken::new();
    dispatcher.spawn_watcher(cancel.clone());
    wait_for(
        || dispatcher.offers_made() == 1,
        "the landing wake to offer the dependent",
    )
    .await;
    let snapshot = snapshot_now();
    dispatcher.evaluate(&snapshot).await;
    assert_eq!(dispatcher.offers_made(), 1);
    let remembered = std::fs::read_to_string(&store).unwrap();
    assert!(remembered.contains(&review), "{remembered}");
    cancel.cancel();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dependent_keeps_its_offer_when_a_reported_prerequisite_goes_cold() {
    use mast_engine::work_queue::WorkQueueDispatcher;
    use mast_proto::work_status::PullRequestFacts;
    use std::sync::Mutex;
    let rig = rig().await;
    mark_project(&rig).await;
    launch(&rig, &manager_params(&rig, "cold-manager", "Plan")).await.unwrap();
    // The prerequisite needs only to be done, and a merged pull request makes it done.
    let prerequisite = create_child(&rig, "cold-pre", "Prerequisite").await;
    let dependent = create_child(&rig, "cold-dep", "Dependent").await;
    queue_item(&rig, "cold-q", &dependent).await;
    let client = &rig.client;
    let mutate = |body: serde_json::Value| async move { client.call(methods::WORK_OUTLINE_MUTATE, body).await.unwrap() };
    mutate(json!({ "op": "createWorkItemExternalReference", "workItemId": prerequisite,
        "provider": "github", "referenceType": "pullRequest", "externalId": "acme/repo#31",
        "url": "https://github.com/acme/repo/pull/31", "operationId": "cold-pr" })).await;
    mutate(json!({ "op": "setQueuePosition", "workItemId": dependent,
        "change": { "type": "setPrerequisites", "workItemIds": [prerequisite] }, "operationId": "cold-requires" })).await;
    let snapshot = mast_doc::materialize_work_outline(SPACE, &rig.core.workspace.work_outline_inputs(SPACE));
    let store = rig.root.join("cold-offers.json");
    let facts = Arc::new(Mutex::new(PullRequestFacts { state_known: true, merged: true, ..Default::default() }));
    let source = facts.clone();
    let dispatcher = WorkQueueDispatcher::new(
        rig.core.workspace.clone(),
        service(&rig),
        rig.core.orchestrator_wakes.clone(),
        None,
    )
    .with_dispatch_records(records_at(&rig, Some(store.clone())))
    .with_pr_facts(move |_| *source.lock().unwrap());
    let remembered = || std::fs::read_to_string(&store).unwrap_or_default();

    dispatcher.evaluate(&snapshot).await;
    assert_eq!(dispatcher.offers_made(), 1);
    assert!(remembered().contains(&dependent), "{}", remembered());
    // The cache goes cold: the record stays, and the answer returning offers nothing more.
    *facts.lock().unwrap() = PullRequestFacts::default();
    dispatcher.evaluate(&snapshot).await;
    assert!(remembered().contains(&dependent), "{}", remembered());
    *facts.lock().unwrap() = PullRequestFacts { state_known: true, merged: true, ..Default::default() };
    dispatcher.evaluate(&snapshot).await;
    assert_eq!(dispatcher.offers_made(), 1);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unanswered_pr_holds_the_offer_and_a_merged_one_is_never_offered() {
    use mast_engine::work_queue::WorkQueueDispatcher;
    use mast_proto::work_status::PullRequestFacts;
    use std::sync::Mutex;
    let rig = rig().await;
    mark_project(&rig).await;
    launch(&rig, &manager_params(&rig, "held-manager", "Plan")).await.unwrap();
    let item = create_child(&rig, "held-item", "Landed ticket").await;
    queue_item(&rig, "held-queue", &item).await;
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "createWorkItemExternalReference", "workItemId": item,
                    "provider": "github", "referenceType": "pullRequest",
                    "externalId": "acme/repo#7",
                    "url": "https://github.com/acme/repo/pull/7",
                    "operationId": "held-pr" }),
        )
        .await
        .unwrap();
    let snapshot = mast_doc::materialize_work_outline(
        SPACE,
        &rig.core.workspace.work_outline_inputs(SPACE),
    );
    let store = rig.root.join("held-offers.json");
    let facts = Arc::new(Mutex::new(PullRequestFacts::default()));
    let source = facts.clone();
    let dispatcher = WorkQueueDispatcher::new(
        rig.core.workspace.clone(),
        service(&rig),
        rig.core.orchestrator_wakes.clone(),
        None,
    )
    .with_dispatch_records(records_at(&rig, Some(store.clone())))
    .with_pr_facts(move |_| *source.lock().unwrap());
    let remembered = || std::fs::read_to_string(&store).unwrap_or_default();

    // A cold cache: the item is held, and nothing is remembered as offered.
    dispatcher.evaluate(&snapshot).await;
    assert_eq!(dispatcher.offers_made(), 0);
    assert!(!remembered().contains(&item), "{}", remembered());

    // The cache fills with a merge: the item is Done, so it is never offered.
    *facts.lock().unwrap() = PullRequestFacts { state_known: true, merged: true, ..Default::default() };
    dispatcher.evaluate(&snapshot).await;
    assert_eq!(dispatcher.offers_made(), 0);
    assert!(!remembered().contains(&item), "{}", remembered());

    // Control: had it answered open, the same item is offered exactly once.
    *facts.lock().unwrap() = PullRequestFacts { state_known: true, open: true, ..Default::default() };
    dispatcher.evaluate(&snapshot).await;
    dispatcher.evaluate(&snapshot).await;
    assert_eq!(dispatcher.offers_made(), 1);
    assert!(remembered().contains(&item), "{}", remembered());
    rig.core.shutdown().await;
}

/// A project with a Manager and one queued item linked to a pull request.
async fn held_item(rig: &Rig, op: &str) -> String {
    launch(rig, &manager_params(rig, &format!("{op}-manager"), "Plan")).await.unwrap();
    let item = create_child(rig, &format!("{op}-item"), "Held ticket").await;
    queue_item(rig, &format!("{op}-queue"), &item).await;
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "createWorkItemExternalReference", "workItemId": item,
                    "provider": "github", "referenceType": "pullRequest",
                    "externalId": "acme/repo#9",
                    "url": "https://github.com/acme/repo/pull/9",
                    "operationId": format!("{op}-pr") }),
        )
        .await
        .unwrap();
    item
}

#[tokio::test(flavor = "multi_thread")]
async fn a_held_item_is_offered_when_the_pr_cache_answers() {
    use mast_engine::pr_ticket_cache::{PrStatus, PrTicketCache};
    use mast_engine::work_queue::WorkQueueDispatcher;
    let rig = rig().await;
    mark_project(&rig).await;
    held_item(&rig, "revision").await;
    let cache = PrTicketCache::new();
    let dispatcher = WorkQueueDispatcher::new(
        rig.core.workspace.clone(),
        service(&rig),
        rig.core.orchestrator_wakes.clone(),
        None,
    )
    .with_pr_ticket_cache(cache.clone());
    let cancel = tokio_util::sync::CancellationToken::new();
    dispatcher.spawn_watcher(cancel.clone());
    // Cold cache: held, so nothing is offered.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(dispatcher.offers_made(), 0);

    // The cache stores an open answer; the held Space is looked at again.
    let open: PrStatus = serde_json::from_value(json!({
        "number": 9, "url": "https://github.com/acme/repo/pull/9", "state": "OPEN",
        "isDraft": false, "reviewers": [], "mergeable": "mergeable",
        "hasReviewerRequested": false
    }))
    .unwrap();
    cache.publish_pr_url_for_test("https://github.com/acme/repo/pull/9", Some(open));
    wait_for(|| dispatcher.offers_made() == 1, "the held item to be offered").await;
    cancel.cancel();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_space_stops_being_held() {
    use mast_engine::work_queue::WorkQueueDispatcher;
    let rig = rig().await;
    mark_project(&rig).await;
    held_item(&rig, "gone").await;
    let dispatcher = WorkQueueDispatcher::new(
        rig.core.workspace.clone(),
        service(&rig),
        rig.core.orchestrator_wakes.clone(),
        None,
    )
    .with_pr_facts(|_| Default::default())
    .with_held_recheck(Duration::from_millis(200));
    let cancel = tokio_util::sync::CancellationToken::new();
    dispatcher.spawn_watcher(cancel.clone());
    wait_for(|| dispatcher.held_spaces() == 1, "the Space to be held").await;
    rig.core.workspace.delete_space(SPACE).unwrap();
    wait_for(|| dispatcher.held_spaces() == 0, "the deleted Space to be dropped").await;
    cancel.cancel();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_worker_does_not_hold_the_queue_and_a_running_one_does() {
    use mast_engine::work_queue::WorkQueueDispatcher;
    use mast_proto::ChatActivity;
    let rig = rig().await;
    mark_project(&rig).await;
    launch(&rig, &manager_params(&rig, "stall-manager", "Plan")).await.unwrap();
    let first = create_child(&rig, "stall-a", "First").await;
    let second = create_child(&rig, "stall-b", "Second").await;
    queue_item(&rig, "stall-qa", &first).await;
    queue_item(&rig, "stall-qb", &second).await;
    rig.core.workspace.create_chat("stall-worker", Some(SPACE), None, None, None).unwrap();
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "assignChatToWorkItem", "chatId": "stall-worker",
                    "workItemId": first, "operationId": "stall-assign" }),
        )
        .await
        .unwrap();
    let snapshot = mast_doc::materialize_work_outline(
        SPACE,
        &rig.core.workspace.work_outline_inputs(SPACE),
    );
    let dispatcher = |activity: ChatActivity, store: &Path| {
        WorkQueueDispatcher::new(
            rig.core.workspace.clone(),
            service(&rig),
            rig.core.orchestrator_wakes.clone(),
            None,
        )
        .with_dispatch_records(records_at(&rig, Some(store.to_path_buf())))
        .with_chat_activity(move |_| activity)
    };
    let now_ms = chrono::Utc::now().timestamp_millis();

    // An errored worker: the first item is stalled, so the second is offered.
    let stalled_store = rig.root.join("stalled-offers.json");
    let errored = ChatActivity { worker: true, errored: true, last_active_ms: now_ms, ..Default::default() };
    let stalled = dispatcher(errored, &stalled_store);
    stalled.evaluate(&snapshot).await;
    assert_eq!(stalled.offers_made(), 1);
    let offered = std::fs::read_to_string(&stalled_store).unwrap();
    assert!(offered.contains(&second) && !offered.contains(&first), "{offered}");

    // The same worker idle for a few minutes is still running: nothing is
    // offered, and the Space stays on the recheck clock so its idle window
    // can run out without a registry write.
    let running_store = rig.root.join("running-offers.json");
    let idle = ChatActivity { worker: true, last_active_ms: now_ms - 5 * 60_000, ..Default::default() };
    let running = dispatcher(idle, &running_store);
    running.evaluate(&snapshot).await;
    assert_eq!(running.offers_made(), 0);
    assert_eq!(running.held_spaces(), 1);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_registry_path_reads_a_fresh_worker_as_running() {
    use mast_engine::work_queue::WorkQueueDispatcher;
    let rig = rig().await;
    mark_project(&rig).await;
    launch(&rig, &manager_params(&rig, "reg-manager", "Plan")).await.unwrap();
    let first = create_child(&rig, "reg-a", "First").await;
    let second = create_child(&rig, "reg-b", "Second").await;
    queue_item(&rig, "reg-qa", &first).await;
    queue_item(&rig, "reg-qb", &second).await;
    // A worker an orchestrator started (it has a parent chat), just created.
    rig.core
        .workspace
        .create_chat_with_parent("reg-worker", Some(SPACE), None, None, None, Some("reg-parent".into()))
        .unwrap();
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "assignChatToWorkItem", "chatId": "reg-worker",
                    "workItemId": first, "operationId": "reg-assign" }),
        )
        .await
        .unwrap();
    let snapshot = || {
        mast_doc::materialize_work_outline(SPACE, &rig.core.workspace.work_outline_inputs(SPACE))
    };
    // No test override: the dispatcher reads the registry. A worker that was
    // just active keeps its item running, so nothing is offered.
    let running = WorkQueueDispatcher::new(
        rig.core.workspace.clone(),
        service(&rig),
        rig.core.orchestrator_wakes.clone(),
        None,
    );
    running.evaluate(&snapshot()).await;
    assert_eq!(running.offers_made(), 0);
    assert_eq!(running.held_spaces(), 1, "a running item is on the recheck clock");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_registry_path_does_not_treat_a_plain_chat_as_a_worker() {
    use mast_engine::work_queue::WorkQueueDispatcher;
    let rig = rig().await;
    mark_project(&rig).await;
    launch(&rig, &manager_params(&rig, "plain-manager", "Plan")).await.unwrap();
    let item = create_child(&rig, "plain-a", "Planned").await;
    queue_item(&rig, "plain-qa", &item).await;
    // A chat nobody's orchestrator started (no parent), just created, on the item.
    rig.core.workspace.create_chat("plain-chat", Some(SPACE), None, None, None).unwrap();
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "assignChatToWorkItem", "chatId": "plain-chat",
                    "workItemId": item, "operationId": "plain-assign" }),
        )
        .await
        .unwrap();
    let snapshot = mast_doc::materialize_work_outline(
        SPACE,
        &rig.core.workspace.work_outline_inputs(SPACE),
    );
    let dispatcher = WorkQueueDispatcher::new(
        rig.core.workspace.clone(),
        service(&rig),
        rig.core.orchestrator_wakes.clone(),
        None,
    );
    // No test override: a planning chat does not make the item running, so the
    // item is still waiting for a worker and is offered to the Manager.
    dispatcher.evaluate(&snapshot).await;
    assert_eq!(dispatcher.offers_made(), 1);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_ageing_past_the_window_frees_the_queue_on_the_recheck_clock() {
    use mast_engine::work_queue::WorkQueueDispatcher;
    use mast_proto::ChatActivity;
    use std::sync::atomic::{AtomicI64, Ordering};
    let rig = rig().await;
    mark_project(&rig).await;
    launch(&rig, &manager_params(&rig, "age-manager", "Plan")).await.unwrap();
    let first = create_child(&rig, "age-a", "First").await;
    let second = create_child(&rig, "age-b", "Second").await;
    queue_item(&rig, "age-qa", &first).await;
    queue_item(&rig, "age-qb", &second).await;
    rig.core.workspace.create_chat("age-worker", Some(SPACE), None, None, None).unwrap();
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "assignChatToWorkItem", "chatId": "age-worker",
                    "workItemId": first, "operationId": "age-assign" }),
        )
        .await
        .unwrap();
    // The worker was last active five minutes ago, and its clock is moved
    // back later without any registry write.
    let last_active = Arc::new(AtomicI64::new(chrono::Utc::now().timestamp_millis() - 5 * 60_000));
    let seen = last_active.clone();
    let dispatcher = WorkQueueDispatcher::new(
        rig.core.workspace.clone(),
        service(&rig),
        rig.core.orchestrator_wakes.clone(),
        None,
    )
    .with_chat_activity(move |_| ChatActivity {
        worker: true,
        last_active_ms: seen.load(Ordering::SeqCst),
        ..Default::default()
    })
    .with_held_recheck(Duration::from_millis(100));
    let cancel = tokio_util::sync::CancellationToken::new();
    dispatcher.spawn_watcher(cancel.clone());
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(dispatcher.offers_made(), 0, "running within the window");
    last_active.store(chrono::Utc::now().timestamp_millis() - 31 * 60_000, Ordering::SeqCst);
    wait_for(|| dispatcher.offers_made() == 1, "the recheck to offer the next item").await;
    cancel.cancel();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_project_does_not_hold_its_space() {
    use mast_engine::work_queue::WorkQueueDispatcher;
    let rig = rig().await;
    mark_project(&rig).await;
    held_item(&rig, "paused").await;
    let dispatcher = WorkQueueDispatcher::new(
        rig.core.workspace.clone(),
        service(&rig),
        rig.core.orchestrator_wakes.clone(),
        None,
    )
    .with_pr_facts(|_| Default::default());
    let snapshot = || {
        mast_doc::materialize_work_outline(SPACE, &rig.core.workspace.work_outline_inputs(SPACE))
    };
    // Unpaused with an unanswered PR: the Space is held.
    dispatcher.evaluate(&snapshot()).await;
    assert_eq!(dispatcher.held_spaces(), 1);
    // Paused, nothing is fetched for it, so nothing is waiting on an answer.
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "setQueuePaused", "workItemId": rig.item, "paused": true,
                    "operationId": "pause-held" }),
        )
        .await
        .unwrap();
    dispatcher.evaluate(&snapshot()).await;
    assert_eq!(dispatcher.held_spaces(), 0);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_held_item_is_looked_at_again_on_a_timer_when_nothing_else_changes() {
    use mast_engine::work_queue::WorkQueueDispatcher;
    use mast_proto::work_status::PullRequestFacts;
    use std::sync::Mutex;
    let rig = rig().await;
    mark_project(&rig).await;
    held_item(&rig, "timer").await;
    let facts = Arc::new(Mutex::new(PullRequestFacts::default()));
    let source = facts.clone();
    let dispatcher = WorkQueueDispatcher::new(
        rig.core.workspace.clone(),
        service(&rig),
        rig.core.orchestrator_wakes.clone(),
        None,
    )
    .with_pr_facts(move |_| *source.lock().unwrap())
    .with_held_recheck(Duration::from_millis(200));
    let cancel = tokio_util::sync::CancellationToken::new();
    dispatcher.spawn_watcher(cancel.clone());
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(dispatcher.offers_made(), 0);

    // No outline change and no cache publish: only the recheck can notice.
    *facts.lock().unwrap() = PullRequestFacts { state_known: true, open: true, ..Default::default() };
    wait_for(|| dispatcher.offers_made() == 1, "the recheck to offer the item").await;
    cancel.cancel();
    rig.core.shutdown().await;
}


/// The queue dispatcher's offer records. Each call is a new engine run over
/// the same records file; the offers file of earlier versions is `legacy`.
fn offer_run(
    rig: &Rig,
    records: &Path,
    legacy: Option<PathBuf>,
) -> mast_engine::work_queue::WorkQueueDispatcher {
    mast_engine::work_queue::WorkQueueDispatcher::new(
        rig.core.workspace.clone(),
        service(rig),
        rig.core.orchestrator_wakes.clone(),
        legacy,
    )
    .with_dispatch_records(records_at(rig, Some(records.to_path_buf())))
}

fn outline(rig: &Rig) -> mast_proto::WorkOutlineSnapshot {
    mast_doc::materialize_work_outline(SPACE, &rig.core.workspace.work_outline_inputs(SPACE))
}

async fn queued_with_manager(rig: &Rig, op: &str) -> (String, String) {
    mark_project(rig).await;
    let manager = launch(rig, &manager_params(rig, &format!("{op}-manager"), "Plan"))
        .await
        .unwrap()
        .chat_id;
    let item = create_child(rig, &format!("{op}-item"), "Queued ticket").await;
    queue_item(rig, &format!("{op}-queue"), &item).await;
    (manager, item)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_wake_is_offered_again_once_per_restart_and_then_given_up() {
    let rig = rig().await;
    let (manager, item) = queued_with_manager(&rig, "lost").await;
    let records = rig.root.join("lost-wake-records.json");
    let mut offers = Vec::new();
    for _ in 0..4 {
        let run = offer_run(&rig, &records, None);
        run.evaluate(&outline(&rig)).await;
        run.evaluate(&outline(&rig)).await;
        offers.push(run.offers_made());
    }
    assert_eq!(offers, vec![1, 1, 1, 0], "one offer per restart, none after the third");
    // The Manager never read the first one, so it still holds just that line.
    assert_eq!(held_offers(&rig, &manager), 1, "{:?}", rig.core.orchestrator_wakes.status(&manager).held);
    // The Required Action it raised holds the item (blocked), so its record is
    // dropped with the hold, and nothing is offered while the action is open.
    let saved = records_at(&rig, Some(records.clone())).records_for_item(&item);
    assert!(saved.is_empty(), "{saved:?}");
    let blocked = offer_run(&rig, &records, None);
    blocked.evaluate(&outline(&rig)).await;
    assert_eq!(blocked.offers_made(), 0);
    let requests = outline(&rig).user_action_requests.iter().filter(|r| r.work_item_id == item).count();
    assert_eq!(requests, 1, "one Required Action, not one per restart");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_started_worker_is_never_offered_again_after_a_restart() {
    use mast_proto::DispatchState;
    let rig = rig().await;
    let (manager, item) = queued_with_manager(&rig, "answered").await;
    let records = rig.root.join("answered-records.json");
    let first = offer_run(&rig, &records, None);
    first.evaluate(&outline(&rig)).await;
    assert_eq!(first.offers_made(), 1);

    // The Manager starts the worker, by its own create_chat.
    let worker = launch(
        &rig,
        &CreateChatForWorkItemParams {
            work_item_id: item.clone(),
            parent_chat_id: Some(manager.clone()),
            ..params(&rig, "answered-worker", "Build it")
        },
    )
    .await
    .unwrap()
    .chat_id;
    first.evaluate(&outline(&rig)).await;
    let saved = records_at(&rig, Some(records.clone())).records_for_item(&item);
    assert_eq!(saved[0].state, DispatchState::Started { chat_id: worker.clone() });

    let restarted = offer_run(&rig, &records, None);
    restarted.evaluate(&outline(&rig)).await;
    assert_eq!(restarted.offers_made(), 0);
    let saved = records_at(&rig, Some(records)).records_for_item(&item);
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].state, DispatchState::Started { chat_id: worker });
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_item_that_leaves_the_queue_drops_its_record() {
    let rig = rig().await;
    let (_manager, item) = queued_with_manager(&rig, "dropped").await;
    let records = rig.root.join("dropped-records.json");
    let run = offer_run(&rig, &records, None);
    run.evaluate(&outline(&rig)).await;
    assert_eq!(records_at(&rig, Some(records.clone())).records_for_item(&item).len(), 1);
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "updateWorkItem", "workItemId": item,
                    "changes": { "status": "completed" }, "operationId": "dropped-done" }),
        )
        .await
        .unwrap();
    run.evaluate(&outline(&rig)).await;
    assert!(records_at(&rig, Some(records)).records_for_item(&item).is_empty());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_offer_in_the_old_offers_file_is_migrated_without_a_wake() {
    let rig = rig().await;
    let (_manager, item) = queued_with_manager(&rig, "legacy").await;
    let records = rig.root.join("legacy-records.json");
    let legacy = rig.root.join("legacy-offers.json");
    let key = outline(&rig).item(&item).unwrap().queue_order_key.clone().unwrap();
    std::fs::write(&legacy, json!({ item.clone(): key }).to_string()).unwrap();

    let run = offer_run(&rig, &records, Some(legacy.clone()));
    run.evaluate(&outline(&rig)).await;
    assert_eq!(run.offers_made(), 0, "already offered before records existed");
    let saved = records_at(&rig, Some(records.clone())).records_for_item(&item);
    assert_eq!((saved.len(), saved[0].attempt), (1, 1));
    assert!(!legacy.exists() && legacy.with_extension("migrated").exists(), "migrated once");

    // An entry for another queue key is stale and seeds nothing.
    let stale = rig.root.join("stale-offers.json");
    std::fs::write(&stale, json!({ item.clone(): "zzzz" }).to_string()).unwrap();
    let other = offer_run(&rig, &rig.root.join("stale-records.json"), Some(stale));
    other.evaluate(&outline(&rig)).await;
    assert_eq!(other.offers_made(), 1);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn starting_the_manager_for_a_queued_item_records_it_and_sends_no_wake() {
    use mast_proto::DispatchKind;
    let rig = rig().await;
    mark_project(&rig).await;
    let item = create_child(&rig, "boot-item", "Queued ticket").await;
    queue_item(&rig, "boot-queue", &item).await;
    wait_for(|| manager_chat(&rig).is_some(), "the queue to start the Manager").await;
    let manager = manager_chat(&rig).unwrap();
    wait_for(|| !rig.core.review_dispatch.records_for_item(&item).is_empty(), "the offer record").await;
    let records = rig.core.review_dispatch.records_for_item(&item);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].kind, DispatchKind::Worker);
    assert!(records[0].start_path);
    assert_eq!(records[0].manager_chat_id, manager);
    rig.core.shutdown().await;
}

/// How many queue offers for the "Queued ticket" item `chat` holds unread.
fn held_offers(rig: &Rig, chat: &str) -> usize {
    rig.core
        .orchestrator_wakes
        .status(chat)
        .held
        .iter()
        .filter(|event| event.summary.contains("Queued ticket"))
        .count()
}

// An offer the Manager read is not blocked by the unread-offer check: the next
// attempt, after a restart, lands as a new line.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_offer_is_made_again_after_a_restart() {
    let rig = rig().await;
    let (manager, _item) = queued_with_manager(&rig, "reread").await;
    wait_for(|| held_offers(&rig, &manager) == 1, "the offer held for the Manager").await;
    settle(&rig, &manager).await;
    let records = rig.root.join("reread-records.json");
    let first = offer_run(&rig, &records, None);
    first.evaluate(&outline(&rig)).await;
    assert_eq!(held_offers(&rig, &manager), 1, "one unread line however many runs offered it");

    // The Manager reads it: the held line is delivered into its session.
    rig.core.orchestrator_wakes.deliver_now(&manager).await;
    wait_for(|| held_offers(&rig, &manager) == 0, "the offer to be delivered").await;

    let restarted = offer_run(&rig, &records, None);
    restarted.evaluate(&outline(&rig)).await;
    assert_eq!(restarted.offers_made(), 1);
    assert_eq!(held_offers(&rig, &manager), 1, "attempt 2 is a new line, not swallowed");
    rig.core.shutdown().await;
}

// The Manager hands off before reading the offer: the successor has the one
// offer, through a manual hand-off and a retry of it.
#[tokio::test(flavor = "multi_thread")]
async fn an_unread_offer_reaches_the_successor_manager_once_across_a_handoff_and_its_retry() {
    let rig = rig().await;
    let (manager, item) = queued_with_manager(&rig, "handoff-offer").await;
    wait_for(|| held_offers(&rig, &manager) == 1, "the offer held for the Manager").await;
    settle(&rig, &manager).await;

    let successor = hand_off_by_hand(&rig, &manager, "handoff-offer-handoff").await;
    // The queue reads the new Manager and records the offer under it.
    wait_for(
        || rig.core.review_dispatch.records_for_item(&item).iter().any(|record| record.manager_chat_id == successor),
        "the offer record to follow the role",
    )
    .await;
    // The successor holds the offer the old Manager had not read, and not a
    // second copy made for the new role. The old Manager keeps none.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(held_offers(&rig, &successor), 1, "{:?}", rig.core.orchestrator_wakes.status(&successor).held);
    assert_eq!(held_offers(&rig, &manager), 0);

    // A retried hand-off, as after a lost reply, changes none of it.
    let retry = rig
        .client
        .call(
            methods::HAND_OFF_ORCHESTRATOR,
            json!({ "chatId": manager, "summary": "Continue managing", "archive": true, "operationId": "handoff-offer-handoff" }),
        )
        .await
        .unwrap();
    assert_eq!(retry["chatId"], successor.as_str());
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(held_offers(&rig, &successor), 1);
    assert_eq!(rig.core.review_dispatch.records_for_item(&item).len(), 1);
    assert_eq!(manager_chat(&rig).as_deref(), Some(successor.as_str()));
    rig.core.shutdown().await;
}

// A worker the previous Manager started answers the offer for good: the
// successor, which inherits the worker, is not offered the item again, by
// the run that made the offer or by one after a restart.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_the_previous_manager_started_is_not_offered_again_to_the_successor() {
    use mast_proto::DispatchState;
    let rig = rig().await;
    let (manager, item) = queued_with_manager(&rig, "handoff-started").await;
    settle(&rig, &manager).await;
    let records = rig.root.join("handoff-started-records.json");
    let run = offer_run(&rig, &records, None);
    run.evaluate(&outline(&rig)).await;
    assert_eq!(run.offers_made(), 1);

    let worker = launch(
        &rig,
        &CreateChatForWorkItemParams {
            work_item_id: item.clone(),
            parent_chat_id: Some(manager.clone()),
            ..params(&rig, "handoff-started-worker", "Build it")
        },
    )
    .await
    .unwrap()
    .chat_id;
    run.evaluate(&outline(&rig)).await;
    let saved = records_at(&rig, Some(records.clone())).records_for_item(&item);
    assert_eq!(saved[0].state, DispatchState::Started { chat_id: worker.clone() });

    let successor = hand_off_by_hand(&rig, &manager, "handoff-started-handoff").await;
    run.evaluate(&outline(&rig)).await;
    let restarted = offer_run(&rig, &records, None);
    restarted.evaluate(&outline(&rig)).await;
    assert_eq!((run.offers_made(), restarted.offers_made()), (1, 0), "no second offer for a started item");
    let saved = records_at(&rig, Some(records)).records_for_item(&item);
    assert_eq!((saved.len(), &saved[0].state), (1, &DispatchState::Started { chat_id: worker }));
    assert_eq!(manager_chat(&rig).as_deref(), Some(successor.as_str()));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queued_worker_still_gets_its_review() {
    use mast_proto::DispatchState;
    let rig = rig().await;
    let (manager, item) = queued_with_manager(&rig, "queued-review").await;
    wait_for(|| !rig.core.review_dispatch.records_for_item(&item).is_empty(), "the queue's offer").await;
    let worker = launch(
        &rig,
        &CreateChatForWorkItemParams {
            work_item_id: item.clone(),
            parent_chat_id: Some(manager.clone()),
            ..params(&rig, "queued-review-worker", "Build it")
        },
    )
    .await
    .unwrap()
    .chat_id;
    wait_for(
        || {
            rig.core.review_dispatch.records_for_item(&item).iter().any(|record| {
                matches!(&record.state, DispatchState::Started { chat_id } if *chat_id == worker)
            })
        },
        "the offer to record its worker",
    )
    .await;
    let reply = report_completion(&rig, &worker, "abcdef1234").await;
    let line = reply["reviewDispatch"].as_str().expect("a dispatch line");
    assert!(line.contains("Review dispatched"), "{line}");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_started_before_any_offer_gets_no_offer_and_no_record() {
    let rig = rig().await;
    let (manager, item) = queued_with_manager(&rig, "manual").await;
    launch(
        &rig,
        &CreateChatForWorkItemParams {
            work_item_id: item.clone(),
            parent_chat_id: Some(manager),
            ..params(&rig, "manual-worker", "Build it")
        },
    )
    .await
    .unwrap();
    let records = rig.root.join("manual-records.json");
    let run = offer_run(&rig, &records, None);
    run.evaluate(&outline(&rig)).await;
    assert_eq!(run.offers_made(), 0);
    assert!(records_at(&rig, Some(records)).records_for_item(&item).is_empty());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_corrupt_record_store_offers_once_and_a_started_record_is_pruned_when_done() {
    let rig = rig().await;
    let (_manager, item) = queued_with_manager(&rig, "corrupt").await;
    let records = rig.root.join("corrupt-records.json");
    std::fs::write(&records, b"{ not json").unwrap();
    let run = offer_run(&rig, &records, None);
    run.evaluate(&outline(&rig)).await;
    run.evaluate(&outline(&rig)).await;
    assert_eq!(run.offers_made(), 1, "at most one offer for the ready item");

    // A started record is dropped once its item is done.
    let store = records_at(&rig, Some(records.clone()));
    assert_eq!(store.records_for_item(&item).len(), 1);
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "updateWorkItem", "workItemId": item,
                    "changes": { "status": "completed" }, "operationId": "corrupt-done" }),
        )
        .await
        .unwrap();
    run.evaluate(&outline(&rig)).await;
    assert!(records_at(&rig, Some(records)).records_for_item(&item).is_empty());
    rig.core.shutdown().await;
}

#[path = "../../../test_support/isolation.rs"]
mod test_isolation;

// ---------------------------------------------------------------------------
// Starting a chat marks a pending item active; finished items stay put
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn launch_activates_a_pending_item_but_never_a_completed_one() {
    let rig = rig().await;
    let status = |rig: &Rig, id: &str| row_field(rig, mast_doc::KIND_WORK_ITEMS, id, "status");
    assert_ne!(status(&rig, &rig.item), Some(json!("active")));
    launch(&rig, &params(&rig, "op-activate", "go")).await.expect("launch");
    assert_eq!(status(&rig, &rig.item), Some(json!("active")));

    // A completed item is not reopened by a later launch.
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "updateWorkItem", "workItemId": rig.item,
                    "changes": { "status": "completed" }, "operationId": "op-complete" }),
        )
        .await
        .unwrap();
    launch(&rig, &params(&rig, "op-activate-2", "again")).await.expect("launch");
    assert_eq!(status(&rig, &rig.item), Some(json!("completed")));
}


// ---------------------------------------------------------------------------
// Manager 6: a Manager that predates its role instructions
// ---------------------------------------------------------------------------

async fn add_item_instruction(rig: &Rig, op: &str, text: &str) {
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "createWorkItemInstruction", "spaceId": SPACE,
                    "scope": { "type": "workItem", "workItemId": rig.item },
                    "text": text, "operationId": op }),
        )
        .await
        .unwrap();
}

async fn move_item(rig: &Rig, op: &str, parent: Option<&str>) {
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "moveWorkItem", "workItemId": rig.item,
                    "destinationParentWorkItemId": parent,
                    "placement": { "type": "last" }, "operationId": op }),
        )
        .await
        .unwrap();
}

/// An ordinary chat on the project (it predates Manager role instructions)
/// that the Manager role then adopts.
async fn pre_upgrade_manager(rig: &Rig, op: &str) -> String {
    mark_project(rig).await;
    let old = launch(rig, &params(rig, op, "start")).await.unwrap();
    settle(rig, &old.chat_id).await;
    rig.core
        .workspace
        .adopt_standing_role(mast_proto::StandingRoleKind::Manager, &rig.item, &old.chat_id, &[])
        .unwrap();
    old.chat_id
}

/// The Execution Session the Turn for `prompt` reached.
fn follow_up_run(rig: &Rig, prompt: &str) -> mast_harness::mock::RecordedInstructionRun {
    let turn = rig
        .mock
        .turns()
        .into_iter()
        .rev()
        .find(|turn| turn.prompt.contains(prompt))
        .unwrap_or_else(|| panic!("no turn for {prompt}"));
    rig.mock.runs()[turn.run_index].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_existing_manager_gets_its_role_on_the_next_send_keeping_its_selected_instructions() {
    let rig = rig().await;
    let chat = pre_upgrade_manager(&rig, "op-old-manager").await;
    // Instructions added after the chat's revision was selected are drift.
    add_item_instruction(&rig, "op-newer-rule", "Newer project rule.").await;
    let cwd = rig.repo.to_string_lossy().into_owned();
    queue_run(&rig, &chat, "follow up", &cwd);
    wait_for(
        || rig.mock.turns().iter().any(|turn| turn.prompt.contains("follow up")),
        "the follow-up run",
    )
    .await;

    let run = follow_up_run(&rig, "follow up");
    let envelope = run.instructions.expect("instructions delivered").envelope.rendered;
    assert!(envelope.contains("You are this project's Manager"), "{envelope}");
    assert!(envelope.contains("Run the tests first."), "the selected rule is kept: {envelope}");
    assert!(!envelope.contains("Newer project rule."), "unapplied drift is not adopted: {envelope}");
    // Read-only whatever the request and the stored config said.
    assert_eq!(run.sandbox, SandboxLevel::ReadOnly);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_existing_manager_with_no_selection_keeps_it_empty_and_adds_only_the_role() {
    let rig = rig_with(InstructionMockHarness::default(), false).await;
    let chat = pre_upgrade_manager(&rig, "op-empty-manager").await;
    assert!(rig.core.workspace.selected_instruction_revision(&chat).is_none());
    add_item_instruction(&rig, "op-added-later", "Added after the Manager started.").await;
    let cwd = rig.repo.to_string_lossy().into_owned();
    queue_run(&rig, &chat, "follow up", &cwd);
    wait_for(
        || rig.mock.turns().iter().any(|turn| turn.prompt.contains("follow up")),
        "the follow-up run",
    )
    .await;

    let run = follow_up_run(&rig, "follow up");
    let envelope = run.instructions.expect("instructions delivered").envelope.rendered;
    assert!(envelope.contains("You are this project's Manager"), "{envelope}");
    assert!(!envelope.contains("Added after the Manager started."), "{envelope}");
    assert!(rig.core.workspace.selected_instruction_revision(&chat).is_some());
    assert_eq!(run.sandbox, SandboxLevel::ReadOnly);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ordinary_chats_are_not_given_the_role_or_restricted() {
    let rig = rig().await;
    mark_project(&rig).await;
    let chat = launch(&rig, &params(&rig, "op-ordinary", "start")).await.unwrap().chat_id;
    settle(&rig, &chat).await;
    let cwd = rig.repo.to_string_lossy().into_owned();
    queue_run(&rig, &chat, "follow up", &cwd);
    wait_for(
        || rig.mock.turns().iter().any(|turn| turn.prompt.contains("follow up")),
        "the follow-up run",
    )
    .await;
    let run = follow_up_run(&rig, "follow up");
    let envelope = run.instructions.map(|d| d.envelope.rendered).unwrap_or_default();
    assert!(!envelope.contains("Manager"), "{envelope}");
    assert_eq!(run.sandbox, SandboxLevel::WorkspaceWrite);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ordinary_launch_request_is_byte_identical_after_enabling_coordination() {
    let rig = rig().await;
    mark_project(&rig).await;
    let first = launch(&rig, &params(&rig, "ordinary-before-coordination", "Same prompt")).await.unwrap();
    settle(&rig, &first.chat_id).await;
    set_coordination(&rig, "manager-with-delegation", json!({"kind": "manager", "delegate": true})).await.unwrap();
    let second = launch(&rig, &params(&rig, "ordinary-after-coordination", "Same prompt")).await.unwrap();
    settle(&rig, &second.chat_id).await;
    let request_bytes = |chat: &str| {
        commands(&rig, chat).into_iter().find_map(|entry| match entry.payload {
            SessionCommandPayload::Run { request, .. } => Some((false, serde_json::to_vec(&request).unwrap())),
            SessionCommandPayload::RunWithInstructions { request, .. } => Some((true, serde_json::to_vec(&request).unwrap())),
            _ => None,
        }).expect("ordinary launch queues its first request")
    };
    assert_eq!(request_bytes(&first.chat_id), request_bytes(&second.chat_id));
    assert!(manager_chat(&rig).is_none());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_explicitly_pinned_message_to_an_existing_manager_keeps_its_pin() {
    let rig = rig().await;
    let chat = pre_upgrade_manager(&rig, "op-pinned-manager").await;
    let legacy = rig
        .core
        .workspace
        .selected_instruction_revision(&chat)
        .expect("the chat's launch selected a revision");
    let cwd = rig.repo.to_string_lossy().into_owned();
    rig.core
        .doc_host
        .queue_command(
            &chat,
            SessionCommandPayload::RunWithInstructions {
                request: run_request("pinned follow up", &cwd),
                message_id: "msg-pinned".into(),
                instructions: legacy.clone(),
                context_reset_confirmed: false,
            },
        )
        .expect("queue pinned run");
    wait_for(
        || rig.mock.turns().iter().any(|turn| turn.prompt.contains("pinned follow up")),
        "the pinned turn",
    )
    .await;
    let run = follow_up_run(&rig, "pinned follow up");
    let envelope = run.instructions.expect("instructions delivered").envelope;
    assert_eq!(envelope.revision_id, legacy.revision_id, "the explicit pin is honored");
    assert!(!envelope.rendered.contains("You are this project's Manager"));
    // Read-only still applies; only instructions follow the pin.
    assert_eq!(run.sandbox, SandboxLevel::ReadOnly);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_composer_send_to_an_existing_manager_gains_the_role_and_queued_pins_stay() {
    let rig = rig().await;
    mark_project(&rig).await;
    // A turn is running, so later sends queue behind it.
    let chat = launch(&rig, &params(&rig, "op-busy-manager", "start [hold]"))
        .await
        .unwrap()
        .chat_id;
    wait_for(|| rig.core.sessions.turn_in_flight(&chat), "the held turn").await;
    // Queued before the role exists: pinned to the chat's legacy selection.
    rig.core.doc_host.queue_message(&chat, "first queued", Vec::new()).unwrap();
    rig.core
        .workspace
        .adopt_standing_role(mast_proto::StandingRoleKind::Manager, &rig.item, &chat, &[])
        .unwrap();
    add_item_instruction(&rig, "op-busy-newer", "Newer project rule.").await;
    // Submitted after: a new send, so it gains the role.
    rig.core.doc_host.queue_message(&chat, "second queued", Vec::new()).unwrap();
    rig.mock.release();
    wait_for(
        || rig.mock.turns().iter().any(|turn| turn.prompt.contains("second queued")),
        "the second queued turn",
    )
    .await;

    let first = follow_up_run(&rig, "first queued")
        .instructions
        .map(|d| d.envelope.rendered)
        .unwrap_or_default();
    assert!(!first.contains("You are this project's Manager"), "the queued pin stays: {first}");
    let second_run = follow_up_run(&rig, "second queued");
    let second = second_run.instructions.expect("instructions delivered").envelope.rendered;
    assert!(second.contains("You are this project's Manager"), "{second}");
    assert!(second.contains("Run the tests first."), "{second}");
    assert!(!second.contains("Newer project rule."), "{second}");
    assert_eq!(second_run.sandbox, SandboxLevel::ReadOnly);
    rig.core.shutdown().await;
}

async fn overflow_the_manager_envelope(rig: &Rig) {
    // Within the effective-instruction budget alone, over it with the role added.
    add_item_instruction(rig, "op-big-1", &"a".repeat(6_000)).await;
    add_item_instruction(rig, "op-big-2", &"b".repeat(2_950)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_manager_start_whose_stacked_envelope_overflows_is_refused_before_anything_is_written() {
    let rig = rig().await;
    mark_project(&rig).await;
    overflow_the_manager_envelope(&rig).await;
    let chats_before = chat_count(&rig);
    let error = launch(&rig, &manager_params(&rig, "manager-overflow", "Plan"))
        .await
        .expect_err("the role plus the project's instructions do not fit");
    assert_eq!(error.code, WorkOutlineErrorCode::LimitExceeded, "{error:?}");
    assert_eq!(chat_count(&rig), chats_before, "nothing was created");
    assert!(manager_chat(&rig).is_none());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_manager_start_retry_reuses_its_stored_revision_when_later_project_text_overflows() {
    let rig = rig().await;
    mark_project(&rig).await;
    let launcher = service(&rig);
    launcher.inject_fault(Some(LaunchStep::RevisionApplied));
    let p = manager_params(&rig, "manager-reuse", "Plan");
    assert!(launcher.create_chat_for_work_item(&p).await.is_err());
    // Project text added after the revision was stored would overflow a fresh one.
    overflow_the_manager_envelope(&rig).await;
    launcher.inject_fault(None);
    let reply = launcher
        .create_chat_for_work_item(&p)
        .await
        .expect("the retry reuses the immutable revision it already wrote");
    assert_eq!(manager_chat(&rig).as_deref(), Some(reply.chat_id.as_str()));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn existing_manager_upgrade_refuses_unsupported_harness_without_mutation() {
    let rig = rig_with(unsupported_mock(), false).await;
    let chat = pre_upgrade_manager(&rig, "op-unsupported-upgrade").await;
    let before = commands(&rig, &chat).len();
    let cwd = rig.repo.to_string_lossy().into_owned();
    let err = rig.core.doc_host.queue_command(&chat, SessionCommandPayload::Run {
        request: run_request("unsupported follow up", &cwd),
        message_id: "unsupported-follow-up".into(),
    }).unwrap_err();
    assert!(err.to_string().contains("instruction-delivery/"), "{err}");
    assert_eq!(commands(&rig, &chat).len(), before);
    assert!(rig.core.workspace.selected_instruction_revision(&chat).is_none());
    assert!(applications_of(&rig, &chat).is_empty());
    assert!(rig.core.doc_host.queue_message(&chat, "unsupported queued", Vec::new()).is_err());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn existing_manager_failed_upgrade_does_not_send_or_change_selection() {
    let rig = rig_with(InstructionMockHarness::default(), false).await;
    // Adopting an over-budget Manager is refused, so the project text reaches
    // the Manager only after adoption, as it does when it grows on another
    // device: the rules sit on a parent the item is moved under afterwards.
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "createWorkItem", "spaceId": SPACE, "title": "Big parent",
                    "operationId": "op-big-parent" }),
        )
        .await
        .unwrap();
    let parent = derive_id("op-big-parent", roles::ITEM);
    for (op, text) in [("op-parent-big-1", "a".repeat(6_000)), ("op-parent-big-2", "b".repeat(2_950))] {
        rig.client
            .call(
                methods::WORK_OUTLINE_MUTATE,
                json!({ "op": "createWorkItemInstruction", "spaceId": SPACE,
                        "scope": { "type": "workItem", "workItemId": parent },
                        "text": text, "operationId": op }),
            )
            .await
            .unwrap();
    }
    // The chat starts under the parent, so its selected revision holds the
    // rules; the item steps out while the role is adopted, then back under.
    move_item(&rig, "op-move-under-1", Some(&parent)).await;
    mark_project(&rig).await;
    let launched = launch(&rig, &params(&rig, "op-overflow-upgrade", "start")).await.unwrap();
    let chat = launched.chat_id;
    settle(&rig, &chat).await;
    move_item(&rig, "op-move-out", None).await;
    rig.core
        .workspace
        .adopt_standing_role(mast_proto::StandingRoleKind::Manager, &rig.item, &chat, &[])
        .unwrap();
    move_item(&rig, "op-move-under-2", Some(&parent)).await;
    let old = rig.core.workspace.selected_instruction_revision(&chat).unwrap();
    let before = commands(&rig, &chat).len();
    let cwd = rig.repo.to_string_lossy().into_owned();
    let error = rig.core.doc_host.queue_command(&chat, SessionCommandPayload::Run {
        request: run_request("overflow follow up", &cwd), message_id: "overflow-follow-up".into(),
    }).unwrap_err();
    assert!(error.to_string().contains("Manager instructions"), "{error}");
    assert_eq!(commands(&rig, &chat).len(), before);
    assert_eq!(rig.core.workspace.selected_instruction_revision(&chat), Some(old));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn existing_manager_remote_host_requires_capability_for_plain_pinned_and_queue() {
    let rig = rig().await;
    let chat = pre_upgrade_manager(&rig, "op-remote-old-manager").await;
    let pin = rig.core.workspace.selected_instruction_revision(&chat).unwrap();
    rig.core.workspace.set_chat_host(&chat, "older-host").unwrap();
    let cwd = rig.repo.to_string_lossy().into_owned();
    let before = commands(&rig, &chat).len();
    for known in [false, true] {
        if known {
            rig.core.workspace.upsert_device_row(&mast_proto::Device {
                id: "older-host".into(), name: "Older host".into(), platform: "test".into(),
                last_seen_at: None, created_at: None, version: None,
                cursor_sdk_version: None, capabilities: Vec::new(),
            });
        }
        let plain = SessionCommandPayload::Run { request: run_request("plain", &cwd), message_id: "remote-plain".into() };
        let pinned = SessionCommandPayload::RunWithInstructions { request: run_request("pinned", &cwd), message_id: "remote-pin".into(), instructions: pin.clone(), context_reset_confirmed: false };
        for payload in [plain, pinned] {
            let error = rig.core.doc_host.queue_command(&chat, payload).unwrap_err();
            assert!(error.to_string().contains("Update Mast"), "{error}");
        }
        assert!(rig.core.doc_host.queue_message(&chat, "remote queued", Vec::new()).is_err());
    }
    assert_eq!(commands(&rig, &chat).len(), before);
    assert_eq!(rig.core.workspace.selected_instruction_revision(&chat), Some(pin));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_queued_row_stays_put_when_host_changes_before_drain() {
    let rig = rig().await;
    let chat = pre_upgrade_manager(&rig, "op-manager-owner-change").await;
    let handle = rig.core.doc_host.open(&chat).unwrap();
    let guard = handle.test_queue_drain_guard().await;
    let id = rig.core.doc_host.queue_message(&chat, "wait for owner", Vec::new()).unwrap();
    rig.core.workspace.set_chat_host(&chat, "older-host").unwrap();
    drop(guard);
    rig.core.doc_host.drain_queue(&handle).await;
    let rows = handle.doc().read_queue().unwrap();
    assert!(rows.iter().any(|row| row.id == id));
    assert!(!rig.mock.turns().iter().any(|turn| turn.prompt.contains("wait for owner")));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn legacy_sender_to_unsupported_manager_is_rejected_by_host() {
    let rig = rig_with(unsupported_mock(), false).await;
    let chat = pre_upgrade_manager(&rig, "op-legacy-unsupported").await;
    let handle = rig.core.doc_host.open(&chat).unwrap();
    let entry = SessionCommandEntry {
        id: "legacy-unsupported-command".into(),
        payload: SessionCommandPayload::Run {
            request: run_request("legacy unsupported", &rig.repo.to_string_lossy()),
            message_id: "legacy-unsupported-message".into(),
        },
        issued_by: DEVICE.into(),
        issued_at: chrono::Utc::now().timestamp_millis(),
        based_on: None,
        expires_at: None,
        status: SessionCommandStatus::Pending,
        resolution: None,
        source_chat_id: None,
    };
    handle.doc().queue_command(&entry).unwrap();
    rig.core.doc_host.drain_commands(&handle).await;
    wait_for(|| commands(&rig, &chat).iter().any(|command|
        command.id == entry.id && command.status == SessionCommandStatus::Rejected),
        "legacy command rejection").await;
    assert!(rig.core.workspace.selected_instruction_revision(&chat).is_none());
    assert!(!rig.mock.turns().iter().any(|turn| turn.prompt.contains("legacy unsupported")));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_without_selected_revision_cannot_send_to_unknown_remote_host() {
    let rig = rig_with(InstructionMockHarness::default(), false).await;
    let chat = pre_upgrade_manager(&rig, "op-remote-empty-manager").await;
    assert!(rig.core.workspace.selected_instruction_revision(&chat).is_none());
    rig.core.workspace.set_chat_host(&chat, "unknown-host").unwrap();
    let before = commands(&rig, &chat).len();
    let cwd = rig.repo.to_string_lossy().into_owned();
    let error = rig.core.doc_host.queue_command(&chat, SessionCommandPayload::Run {
        request: run_request("remote empty", &cwd), message_id: "remote-empty".into(),
    }).unwrap_err();
    assert!(error.to_string().contains("Update Mast"), "{error}");
    assert_eq!(commands(&rig, &chat).len(), before);
    assert!(rig.core.workspace.selected_instruction_revision(&chat).is_none());
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// The per-project "Manager runs read-only" setting
// ---------------------------------------------------------------------------

async fn set_manager_read_only(rig: &Rig, read_only: bool, op: &str) {
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "setManagerReadOnly", "workItemId": rig.item,
                    "readOnly": read_only, "operationId": op }),
        )
        .await
        .unwrap();
}

async fn manager_run_sandbox(rig: &Rig, chat: &str, prompt: &str) -> SandboxLevel {
    let cwd = rig.repo.to_string_lossy().into_owned();
    queue_run(rig, chat, prompt, &cwd);
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains(prompt)), "the manager run").await;
    settle(rig, chat).await;
    follow_up_run(rig, prompt).sandbox
}

#[tokio::test(flavor = "multi_thread")]
async fn the_manager_read_only_setting_applies_from_the_next_run_and_a_retried_toggle_applies_once() {
    let rig = rig().await;
    mark_project(&rig).await;
    // Chosen before any Manager exists: the first run follows it.
    set_manager_read_only(&rig, false, "ro-off-1").await;
    let chat = launch(&rig, &manager_params(&rig, "ro-manager", "Start managing")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(chat.as_str()), "Manager role").await;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Start managing")), "first run").await;
    settle(&rig, &chat).await;
    assert_ne!(follow_up_run(&rig, "Start managing").sandbox, SandboxLevel::ReadOnly, "off: the chat's own sandbox");
    let envelope = follow_up_run(&rig, "Start managing").instructions.expect("role delivered").envelope.rendered;
    assert!(envelope.contains("You are this project's Manager"), "role instructions still apply: {envelope}");
    assert!(!envelope.contains("cannot edit files"), "{envelope}");

    assert_ne!(manager_run_sandbox(&rig, &chat, "run two").await, SandboxLevel::ReadOnly);
    set_manager_read_only(&rig, true, "ro-on-1").await;
    assert_eq!(manager_run_sandbox(&rig, &chat, "run three").await, SandboxLevel::ReadOnly);
    // Replaying the earlier off operation changes nothing.
    set_manager_read_only(&rig, false, "ro-off-1").await;
    assert_eq!(manager_run_sandbox(&rig, &chat, "run four").await, SandboxLevel::ReadOnly);

    // A flip during a turn never reaches that turn; the next run follows it.
    rig.mock.hold_matching(Some("held run"));
    let cwd = rig.repo.to_string_lossy().into_owned();
    queue_run(&rig, &chat, "held run", &cwd);
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("held run")), "held turn").await;
    set_manager_read_only(&rig, false, "ro-off-2").await;
    rig.mock.hold_matching(None);
    rig.mock.release();
    settle(&rig, &chat).await;
    assert_eq!(follow_up_run(&rig, "held run").sandbox, SandboxLevel::ReadOnly, "the running turn kept its sandbox");
    assert_ne!(manager_run_sandbox(&rig, &chat, "run six").await, SandboxLevel::ReadOnly);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_manager_hand_off_successor_follows_the_setting_at_its_own_launch() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "ro-handoff-manager", "Start managing")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(source.as_str()), "Manager role").await;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Start managing")), "first run").await;
    settle(&rig, &source).await;
    assert_eq!(follow_up_run(&rig, "Start managing").sandbox, SandboxLevel::ReadOnly, "default on");

    set_manager_read_only(&rig, false, "ro-handoff-off").await;
    let first = "ro-handoff-a";
    rig.client.call(methods::HAND_OFF_ORCHESTRATOR, json!({
        "chatId": source, "summary": "Continue off", "operationId": first, "archive": true
    })).await.unwrap();
    let successor = derive_id(first, roles::CHAT);
    wait_for(|| manager_chat(&rig).as_deref() == Some(successor.as_str()), "first successor").await;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Continue off")), "first successor turn").await;
    settle(&rig, &successor).await;
    assert_ne!(follow_up_run(&rig, "Continue off").sandbox, SandboxLevel::ReadOnly);

    set_manager_read_only(&rig, true, "ro-handoff-on").await;
    let second = "ro-handoff-b";
    rig.client.call(methods::HAND_OFF_ORCHESTRATOR, json!({
        "chatId": successor, "summary": "Continue on", "operationId": second, "archive": true
    })).await.unwrap();
    let next = derive_id(second, roles::CHAT);
    wait_for(|| manager_chat(&rig).as_deref() == Some(next.as_str()), "second successor").await;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Continue on")), "second successor turn").await;
    settle(&rig, &next).await;
    assert_eq!(follow_up_run(&rig, "Continue on").sandbox, SandboxLevel::ReadOnly);
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// Review dispatch: one reviewer per (work item, tested commit)
// ---------------------------------------------------------------------------

/// A project with a Manager and a worker on its own item, the worker's parent
/// being the Manager. Returns (manager, worker item, worker chat).
async fn manager_with_worker(rig: &Rig, op: &str) -> (String, String, String) {
    mark_project(rig).await;
    let manager = launch(rig, &manager_params(rig, &format!("{op}-manager"), "Plan"))
        .await
        .unwrap()
        .chat_id;
    let item = create_child(rig, &format!("{op}-item"), "Feature").await;
    let worker = launch(
        rig,
        &CreateChatForWorkItemParams {
            work_item_id: item.clone(),
            parent_chat_id: Some(manager.clone()),
            ..params(rig, &format!("{op}-worker"), "Build it")
        },
    )
    .await
    .unwrap()
    .chat_id;
    (manager, item, worker)
}

fn records_at(rig: &Rig, path: Option<PathBuf>) -> mast_engine::review_dispatch::ReviewDispatcher {
    mast_engine::review_dispatch::ReviewDispatcher::new(rig.core.workspace.clone(), service(rig), path)
}

fn completion(sha: &str) -> mast_proto::ReportCompletion {
    mast_proto::ReportCompletion { tested_sha: sha.into(), evidence: "nextest: 120 passed".into(), ..Default::default() }
}

async fn report_completion(rig: &Rig, worker: &str, sha: &str) -> Value {
    rig.client
        .call(
            methods::REPORT_TO_PARENT,
            json!({ "chatId": worker, "text": "STATUS: done", "completion": completion(sha) }),
        )
        .await
        .unwrap()
}

fn all_chats(rig: &Rig) -> usize {
    rig.core.workspace.read_chats().unwrap().len()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_completion_report_starts_one_review_across_duplicates_restart_and_another_worker() {
    use mast_engine::review_dispatch::ReviewDispatcher;
    use mast_proto::{DispatchKind, DispatchState, dispatch_operation_id};
    let rig = rig().await;
    let (manager, item, worker) = manager_with_worker(&rig, "rd").await;
    let before = all_chats(&rig);

    // The real entry point: the engine's own dispatcher behind ReportToParent.
    let reply = report_completion(&rig, &worker, "ABCDEF1234").await;
    let line = reply["reviewDispatch"].as_str().expect("a dispatch line").to_owned();
    let op = dispatch_operation_id(DispatchKind::Review, &item, "abcdef1234");
    let reviewer = derive_id(&op, roles::CHAT);
    assert!(line.contains(&reviewer) && line.contains("abcdef1234"), "{line}");
    assert_eq!(all_chats(&rig), before + 1, "one reviewer chat");
    let chat = rig.core.workspace.chat(&reviewer).unwrap().expect("the reviewer exists");
    assert_eq!(chat.parent_chat_id.as_deref(), Some(manager.as_str()));
    assert_eq!(
        rig.core.workspace.chat_assigned_work_item(&reviewer, SPACE).as_deref(),
        Some(item.as_str()),
        "assigned to the item under review"
    );
    wait_for(|| turns_with(&rig, "Review commit abcdef1234").len() == 1, "the reviewer's first turn").await;
    let turn = &turns_with(&rig, "Review commit abcdef1234")[0];
    assert!(turn.prompt.contains("nextest: 120 passed"), "the evidence reaches the reviewer");
    assert!(turn.prompt.contains("git diff <base>...abcdef1234"), "the review covers the full range");

    // The record is queryable by item.
    let records = rig.core.review_dispatch.records_for_item(&item);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].worker_chat_id, worker);
    assert_eq!(records[0].operation_id, op);
    assert_eq!(records[0].state, DispatchState::Started { chat_id: reviewer.clone() });

    // The same report again: same answer, nothing new.
    let again = report_completion(&rig, &worker, "abcdef1234").await;
    assert_eq!(again["reviewDispatch"].as_str(), Some(line.as_str()));
    assert_eq!(all_chats(&rig), before + 1);
    assert_eq!(rig.core.review_dispatch.records_for_item(&item).len(), 1);

    // A restart: a new dispatcher over the same store finds the record.
    let store = rig.root.join("review-dispatch-test.json");
    let first = ReviewDispatcher::new(rig.core.workspace.clone(), service(&rig), Some(store.clone()));
    let first_line = first.dispatch(&worker, &completion("1234567")).await.unwrap().unwrap();
    let after_first = all_chats(&rig);
    let restarted = ReviewDispatcher::new(rig.core.workspace.clone(), service(&rig), Some(store));
    assert_eq!(restarted.dispatch(&worker, &completion("1234567")).await.unwrap().unwrap(), first_line);
    assert_eq!(all_chats(&rig), after_first, "restart starts nothing");
    assert_eq!(restarted.records_for_item(&item).len(), 1);

    // Another worker (a handoff reports from a different chat) on the same item
    // and commit reuses the review; a new commit gets its own.
    let second_worker = launch(
        &rig,
        &CreateChatForWorkItemParams {
            work_item_id: item.clone(),
            parent_chat_id: Some(manager.clone()),
            ..params(&rig, "rd-worker-2", "Continue")
        },
    )
    .await
    .unwrap()
    .chat_id;
    let reused = restarted.dispatch(&second_worker, &completion("1234567")).await.unwrap().unwrap();
    assert_eq!(reused, first_line);
    assert_eq!(all_chats(&rig), after_first + 1, "only the worker chat was added");
    restarted.dispatch(&second_worker, &completion("7654321")).await.unwrap();
    assert_eq!(restarted.records_for_item(&item).len(), 2, "a new commit is a new review");
    rig.core.shutdown().await;
}

/// A deterministic adapter under a real harness id, so a launch on it runs
/// without a CLI.
struct IdFixture(HarnessId);
#[async_trait::async_trait]
impl mast_harness::Harness for IdFixture {
    fn id(&self) -> HarnessId {
        self.0
    }
    fn display_name(&self) -> &str {
        "Id fixture"
    }
    fn supports_steering(&self) -> bool {
        false
    }
    fn steering_mode(&self) -> mast_proto::SteeringMode {
        mast_proto::SteeringMode::TurnBoundary
    }
    fn reasoning_levels(&self) -> &[mast_proto::ReasoningLevel] {
        &[mast_proto::ReasoningLevel::Medium]
    }
    async fn models(&self) -> Result<Vec<mast_proto::agent::Model>, mast_harness::HarnessError> {
        Ok(Vec::new())
    }
    /// The role window comes from the catalog, so these models offer one.
    async fn model_catalog(&self, _force: bool) -> Result<mast_harness::ModelCatalog, mast_harness::HarnessError> {
        let (choices, default_choice, ids): (&[u64], &str, &[&str]) = match self.0 {
            HarnessId::Antigravity => (
                &[128_000, 200_000, 500_000, 1_000_000],
                "default",
                &["gemini-4-argon", "gemini-3.8-flash"],
            ),
            _ => (
                &[128_000, 272_000, 500_000],
                "128000",
                &["gpt-6.2-sol", "gpt-6-luna", "gpt-6-terra"],
            ),
        };
        let option = mast_proto::ModelOption {
            id: "contextWindow".into(),
            label: "Context Window".into(),
            choices: choices
                .iter()
                .map(|n| mast_proto::ModelOptionChoice { id: n.to_string(), label: n.to_string() })
                .collect(),
            default_choice: default_choice.into(),
        };
        let models = ids
            .iter()
            .map(|id| mast_proto::agent::Model {
                id: (*id).into(),
                label: (*id).into(),
                description: None,
                reasoning_levels: Vec::new(),
                options: vec![option.clone()],
            })
            .collect();
        Ok(mast_harness::ModelCatalog { models, source: "live" })
    }
    async fn run(
        &self,
        request: mast_proto::RunRequest,
        _: mast_harness::RunControls,
    ) -> Result<
        futures::stream::BoxStream<'static, Result<mast_proto::AgentEvent, mast_harness::HarnessError>>,
        mast_harness::HarnessError,
    > {
        Ok(Box::pin(futures::stream::iter(vec![
            Ok(mast_proto::AgentEvent::SessionStarted {
                harness: self.0,
                model: request.model.clone().unwrap_or_default(),
                tools: vec![],
                cwd: request.cwd,
                session_id: format!("fixture-{:?}", self.0),
                assistant_message_id: "reply".into(),
                chat_id: None,
                space_id: None,
            }),
            Ok(mast_proto::AgentEvent::Done {
                status: mast_proto::DoneStatus::Completed,
                result: None,
                error: None,
                session_id: None,
            }),
        ])))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dispatched_review_runs_on_the_codex_reviewer_default_it_records_for_a_claude_implementer() {
    use mast_engine::review_dispatch::{ReviewDispatcher, ReviewerCandidate};
    use mast_proto::{DispatchKind, DispatchState, dispatch_operation_id};
    let rig = rig_with_harnesses(
        InstructionMockHarness::default(),
        false,
        vec![Arc::new(IdFixture(HarnessId::ClaudeCode)), Arc::new(IdFixture(HarnessId::Codex))],
    )
    .await;
    mark_project(&rig).await;
    let manager = launch(&rig, &manager_params(&rig, "rc-manager", "Plan")).await.unwrap().chat_id;
    let item = create_child(&rig, "rc-item", "Feature").await;
    let mut worker = CreateChatForWorkItemParams {
        work_item_id: item.clone(),
        parent_chat_id: Some(manager.clone()),
        ..params(&rig, "rc-worker", "Build it")
    };
    let worker_config = worker.config.as_mut().unwrap();
    worker_config.harness = HarnessId::ClaudeCode;
    worker_config.model = Some("claude-sonnet-5-5".into());
    let worker = launch(&rig, &worker).await.unwrap().chat_id;
    rig.client
        .call(methods::WORK_OUTLINE_MUTATE, json!({
            "op": "setRoleModelDefault", "spaceId": SPACE, "role": "reviewer",
            "model": { "value": { "harness": "codex", "model": "gpt-6.2-sol" } }, "operationId": "rc-reviewer-default"
        }))
        .await
        .unwrap();

    let dispatcher = ReviewDispatcher::new(rig.core.workspace.clone(), service(&rig), None).with_reviewer_candidates(vec![
        ReviewerCandidate { harness: HarnessId::ClaudeCode, model: Some("claude-opus-5-5".into()) },
        ReviewerCandidate { harness: HarnessId::Codex, model: Some("gpt-6.2-sol".into()) },
    ]);
    let line = dispatcher.dispatch(&worker, &completion("abcdef1")).await.unwrap().unwrap();
    assert!(line.contains("Review dispatched"), "{line}");
    let op = dispatch_operation_id(DispatchKind::Review, &item, "abcdef1");
    let reviewer = derive_id(&op, roles::CHAT);
    let record = dispatcher.records_for_item(&item).into_iter().next().unwrap();
    assert_eq!(record.state, DispatchState::Started { chat_id: reviewer.clone() });
    let recorded = record.reviewer.expect("the dispatch records its reviewer");
    assert_eq!((recorded.harness, recorded.model.as_deref()), (HarnessId::Codex, Some("gpt-6.2-sol")));
    assert!(!recorded.substituted && recorded.fallback_reason.is_none(), "{recorded:?}");
    let stored = rig.core.workspace.chat(&reviewer).unwrap().unwrap().config.unwrap();
    assert_eq!((stored.harness, stored.model.as_deref()), (HarnessId::Codex, Some("gpt-6.2-sol")), "the stored chat matches the record");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_antigravity_worker_completion_report_reaches_parent_and_starts_a_reviewer() {
    use mast_proto::{DispatchKind, DispatchState, dispatch_operation_id};
    let rig = rig_with_harnesses(
        InstructionMockHarness::default(),
        false,
        vec![Arc::new(IdFixture(HarnessId::Antigravity))],
    )
    .await;
    mark_project(&rig).await;
    let manager = launch(&rig, &manager_params(&rig, "agy-manager", "Plan"))
        .await
        .unwrap()
        .chat_id;
    settle(&rig, &manager).await;
    let item = create_child(&rig, "agy-item", "Antigravity task").await;
    let mut worker_launch = CreateChatForWorkItemParams {
        work_item_id: item.clone(),
        parent_chat_id: Some(manager.clone()),
        ..params(&rig, "agy-worker", "Implement it")
    };
    let worker_config = worker_launch.config.as_mut().unwrap();
    worker_config.harness = HarnessId::Antigravity;
    worker_config.model = Some("gemini-4-argon".into());
    let worker = launch(&rig, &worker_launch).await.unwrap().chat_id;
    settle(&rig, &worker).await;
    assert_eq!(
        rig.core.workspace.chat(&worker).unwrap().unwrap().config.unwrap().harness,
        HarnessId::Antigravity
    );

    let reply = report_completion(&rig, &worker, "DEADBEEF01").await;
    assert_eq!(reply["delivery"], "queuedForParent", "{reply}");
    let line = reply["reviewDispatch"]
        .as_str()
        .expect("completion report from Antigravity worker starts review")
        .to_owned();
    let op = dispatch_operation_id(DispatchKind::Review, &item, "deadbeef01");
    let reviewer = derive_id(&op, roles::CHAT);
    assert!(line.contains(&reviewer) && line.contains("deadbeef01"), "{line}");

    let chat = rig.core.workspace.chat(&reviewer).unwrap().expect("reviewer chat exists");
    assert_eq!(chat.parent_chat_id.as_deref(), Some(manager.as_str()));
    assert_eq!(
        rig.core.workspace.chat_assigned_work_item(&reviewer, SPACE).as_deref(),
        Some(item.as_str())
    );
    assert_eq!(
        rig.core.workspace.chat_launch_role(&reviewer).as_deref(),
        Some("reviewer")
    );
    let records = rig.core.review_dispatch.records_for_item(&item);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].worker_chat_id, worker);
    assert_eq!(records[0].state, DispatchState::Started { chat_id: reviewer.clone() });

    wait_for(
        || turns_with(&rig, "Review commit deadbeef01").len() == 1,
        "the reviewer's first turn",
    )
    .await;
    let review_turn = &turns_with(&rig, "Review commit deadbeef01")[0];
    assert!(review_turn.prompt.contains("nextest: 120 passed"));

    // Wakes are batched for one window; move the wake clock past it instead of sleeping.
    rig.core.orchestrator_wakes.test_advance_clock(WAKE_WINDOW_MS + 1_000);
    rig.core.orchestrator_wakes.evaluate(&manager, false).await;
    wait_for(
        || rig.mock.turns().iter().any(|t| t.prompt.contains("Worker updates:") && t.prompt.contains("STATUS: done")),
        "the parent receives Worker updates from the Antigravity worker",
    )
    .await;
    let update_turn = rig
        .mock
        .turns()
        .into_iter()
        .find(|t| t.prompt.contains("Worker updates:") && t.prompt.contains("STATUS: done"))
        .unwrap();
    assert!(update_turn.prompt.contains(&reviewer), "{}", update_turn.prompt);

    rig.core.shutdown().await;
}

/// Rev 7 §9.9 E3: the config a launch records is the resolved role default or
/// the explicit override, field by field, and a hand-off successor keeps it
/// after the defaults change (it inherits, it does not resolve again).
#[tokio::test(flavor = "multi_thread")]
async fn a_launch_records_its_resolved_default_or_override_and_a_hand_off_successor_keeps_it() {
    let rig = rig_with_harnesses(InstructionMockHarness::default(), false, vec![Arc::new(IdFixture(HarnessId::Codex))]).await;
    mark_project(&rig).await;
    let manager = launch(&rig, &manager_params(&rig, "e3-manager", "Plan")).await.unwrap().chat_id;
    rig.client
        .call(methods::WORK_OUTLINE_MUTATE, json!({
            "op": "setRoleModelDefault", "spaceId": SPACE, "role": "worker",
            "model": { "value": { "harness": "codex", "model": "gpt-6.2-sol" } },
            "effort": { "value": "medium" }, "contextWindow": { "value": 128000 },
            "operationId": "e3-default"
        }))
        .await
        .unwrap();
    let recorded = |chat: &str| {
        let config = rig.core.workspace.chat(chat).unwrap().unwrap().config.unwrap();
        (
            config.harness,
            config.model.clone(),
            config.reasoning,
            config.model_options.get("contextWindow").and_then(Value::as_str).map(str::to_owned),
        )
    };

    // The default: no config of its own, every field from the Worker default.
    let defaulted = CreateChatForWorkItemParams { config: None, parent_chat_id: Some(manager.clone()), ..params(&rig, "e3-worker", "Build it") };
    let defaulted = launch(&rig, &defaulted).await.unwrap().chat_id;
    let from_default = (HarnessId::Codex, Some("gpt-6.2-sol".to_owned()), Some(mast_proto::ReasoningLevel::Medium), Some("128000".to_owned()));
    assert_eq!(recorded(&defaulted), from_default);

    // The override: what the launch names wins, and what it leaves out (the
    // effort here) still comes from the default.
    let mut overridden = CreateChatForWorkItemParams { parent_chat_id: Some(manager.clone()), ..params(&rig, "e3-override", "Build it") };
    let config = overridden.config.as_mut().unwrap();
    config.harness = HarnessId::Codex;
    config.model = Some("gpt-6-luna".into());
    config.model_options.insert("contextWindow".into(), "272000".into());
    let overridden = launch(&rig, &overridden).await.unwrap().chat_id;
    assert_eq!(
        recorded(&overridden),
        (HarnessId::Codex, Some("gpt-6-luna".to_owned()), Some(mast_proto::ReasoningLevel::Medium), Some("272000".to_owned()))
    );

    // The effective defaults change before the hand-offs: a successor that
    // re-resolved would pick these up, one that inherits keeps its
    // predecessor's recorded config.
    rig.client
        .call(methods::WORK_OUTLINE_MUTATE, json!({
            "op": "setRoleModelDefault", "spaceId": SPACE, "role": "worker",
            "model": { "value": { "harness": "codex", "model": "gpt-6-terra" } },
            "effort": "inherit", "contextWindow": { "value": 500000 },
            "operationId": "e3-default-changed"
        }))
        .await
        .unwrap();
    let hand_off = |chat: &str, op: &str| {
        rig.client.call(methods::HAND_OFF_ORCHESTRATOR, json!({ "chatId": chat, "summary": "Continue", "operationId": op, "archive": true }))
    };
    let from_override = recorded(&overridden);
    let successor = hand_off(&overridden, "e3-handoff-override").await.unwrap()["chatId"].as_str().unwrap().to_owned();
    assert_eq!(recorded(&successor), from_override, "the overridden chat's successor keeps its recorded config");
    let successor = hand_off(&defaulted, "e3-handoff-default").await.unwrap()["chatId"].as_str().unwrap().to_owned();
    assert_eq!(recorded(&successor), from_default, "the defaulted chat's successor keeps the old defaults");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_review_retried_after_a_blocked_attempt_keeps_its_reviewer_when_the_default_changes_or_clears() {
    use mast_engine::review_dispatch::{ReviewDispatcher, ReviewerCandidate};
    use mast_proto::{DispatchKind, dispatch_operation_id};
    let rig = rig_with_harnesses(
        InstructionMockHarness::default(),
        false,
        vec![Arc::new(IdFixture(HarnessId::ClaudeCode)), Arc::new(IdFixture(HarnessId::Codex))],
    )
    .await;
    mark_project(&rig).await;
    let manager = launch(&rig, &manager_params(&rig, "rs-manager", "Plan")).await.unwrap().chat_id;
    let item = create_child(&rig, "rs-item", "Feature").await;
    let mut worker = CreateChatForWorkItemParams {
        work_item_id: item.clone(),
        parent_chat_id: Some(manager.clone()),
        ..params(&rig, "rs-worker", "Build it")
    };
    let worker_config = worker.config.as_mut().unwrap();
    worker_config.harness = HarnessId::ClaudeCode;
    worker_config.model = Some("claude-sonnet-5-5".into());
    let worker = launch(&rig, &worker).await.unwrap().chat_id;
    let set_reviewer = |model: Value, op: &'static str| {
        rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({
            "op": "setRoleModelDefault", "spaceId": SPACE, "role": "reviewer", "model": model, "operationId": op
        }))
    };
    set_reviewer(json!({ "value": { "harness": "codex", "model": "gpt-6.2-sol" } }), "rs-default-1").await.unwrap();
    let launcher = service(&rig);
    let dispatcher = ReviewDispatcher::new(rig.core.workspace.clone(), launcher.clone(), None).with_reviewer_candidates(vec![
        ReviewerCandidate { harness: HarnessId::ClaudeCode, model: Some("claude-opus-5-5".into()) },
        ReviewerCandidate { harness: HarnessId::Codex, model: Some("gpt-6.2-sol".into()) },
    ]);
    let chosen = |dispatcher: &ReviewDispatcher| {
        let record = dispatcher.records_for_item(&item).into_iter().next().unwrap();
        let config = record.launch.and_then(|launch| launch.config).expect("the record keeps its launch");
        let recorded = record.reviewer.expect("the record keeps its reviewer");
        (config.harness, config.model, recorded.harness, recorded.model)
    };
    let first = (HarnessId::Codex, Some("gpt-6.2-sol".to_owned()), HarnessId::Codex, Some("gpt-6.2-sol".to_owned()));

    // The first attempt claims its inputs and stops before making a chat.
    launcher.inject_fault(Some(LaunchStep::Validated));
    let line = dispatcher.dispatch(&worker, &completion("abcdef1")).await.unwrap().unwrap();
    assert!(line.contains("not started yet"), "{line}");
    assert_eq!(chosen(&dispatcher), first);

    // The default changes, and an attempt is blocked: the record keeps its launch.
    set_reviewer(json!({ "value": { "harness": "codex", "model": "gpt-6-luna" } }), "rs-default-2").await.unwrap();
    rig.core.workspace.set_chat_archived(&manager, true).unwrap();
    let line = dispatcher.dispatch(&worker, &completion("abcdef1")).await.unwrap().unwrap();
    assert!(line.contains("blocked"), "{line}");
    assert_eq!(chosen(&dispatcher), first);

    // The default is cleared and the block lifts: the retry runs the claimed inputs.
    set_reviewer(json!("inherit"), "rs-default-3").await.unwrap();
    rig.core.workspace.set_chat_archived(&manager, false).unwrap();
    let line = dispatcher.dispatch(&worker, &completion("abcdef1")).await.unwrap().unwrap();
    assert!(line.contains("Review dispatched"), "{line}");
    assert_eq!(chosen(&dispatcher), first);
    let reviewer = derive_id(&dispatch_operation_id(DispatchKind::Review, &item, "abcdef1"), roles::CHAT);
    let stored = rig.core.workspace.chat(&reviewer).unwrap().unwrap().config.unwrap();
    assert_eq!((stored.harness, stored.model.as_deref()), (HarnessId::Codex, Some("gpt-6.2-sol")));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn dispatched_reviewer_cannot_complete_or_reopen_the_reviewed_item() {
    use mast_proto::agent_tools::{TOOL_CALL_METHOD, tools::SET_STATUS};
    use mast_proto::work_outline::WorkItemStatus;

    let rig = rig().await;
    let (owner, item, worker) = manager_with_worker(&rig, "review-status").await;
    let reply = report_completion(&rig, &worker, "abcdef1").await;
    assert!(reply["reviewDispatch"].as_str().unwrap().contains("Review dispatched"));
    let operation = mast_proto::dispatch_operation_id(mast_proto::DispatchKind::Review, &item, "abcdef1");
    let reviewer = derive_id(&operation, roles::CHAT);
    let tokens = rig.core.sessions.agent_tokens();
    let reviewer_token = tokens.mint(&reviewer, "review-status", SPACE, &rig.core.device_id);
    // A Worker's catalog has no set_status, so the item's Manager moves its status.
    let owner_token = tokens.mint(&owner, "owner-status", SPACE, &rig.core.device_id);
    let set_status = |token: &str, arguments| {
        rig.client.call(TOOL_CALL_METHOD, json!({ "token": token, "tool": SET_STATUS, "arguments": arguments }))
    };

    set_status(owner_token.token(), json!({ "workItemId": &item, "status": "active", "idempotencyKey": "activate" })).await.unwrap();
    let error = set_status(reviewer_token.token(), json!({ "status": "completed" })).await.unwrap_err();
    assert!(error.to_string().contains("not available to this role"), "{error}");
    assert_eq!(outline(&rig).item(&item).unwrap().status, WorkItemStatus::Active);

    set_status(owner_token.token(), json!({ "workItemId": &item, "status": "completed", "idempotencyKey": "complete" })).await.unwrap();
    let error = set_status(reviewer_token.token(), json!({ "workItemId": &item[..8], "status": "active" })).await.unwrap_err();
    assert!(error.to_string().contains("not available to this role"), "{error}");
    assert_eq!(outline(&rig).item(&item).unwrap().status, WorkItemStatus::Completed);
    set_status(owner_token.token(), json!({ "workItemId": &item, "status": "active", "idempotencyKey": "reopen" })).await.unwrap();
    assert_eq!(outline(&rig).item(&item).unwrap().status, WorkItemStatus::Active);
    set_status(owner_token.token(), json!({
        "workItemId": &item, "status": "completed", "idempotencyKey": "owner-complete",
    })).await.unwrap();
    assert_eq!(outline(&rig).item(&item).unwrap().status, WorkItemStatus::Completed);
    rig.core.shutdown().await;
}

/// Whether `chat` has a queued or recorded message containing `needle`.
fn has_message(rig: &Rig, chat: &str, needle: &str) -> bool {
    let doc = rig.core.doc_host.open(chat).unwrap();
    doc.doc().read_queue().unwrap().iter().any(|item| item.text.contains(needle)) || transcript_has(rig, chat, needle)
}

// C43: after a review, a new commit goes to the same live reviewer with its
// earlier findings in its chat; a repeat sends nothing twice, and only an
// archived reviewer is replaced by a fresh one.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_commit_goes_to_the_live_reviewer_and_an_archived_one_is_replaced() {
    use mast_proto::{DispatchKind, DispatchState, dispatch_operation_id};
    let rig = rig().await;
    let (_manager, item, worker) = manager_with_worker(&rig, "reuse").await;
    let reviewer_of = |sha: &str| derive_id(&dispatch_operation_id(DispatchKind::Review, &item, sha), roles::CHAT);

    let first = report_completion(&rig, &worker, "abcdef1").await;
    assert!(first["reviewDispatch"].as_str().unwrap().contains("Review dispatched"), "{first}");
    let reviewer = reviewer_of("abcdef1");
    let before = all_chats(&rig);

    let second = report_completion(&rig, &worker, "abcdef2").await;
    let line = second["reviewDispatch"].as_str().unwrap();
    assert!(line.contains("existing reviewer chat") && line.contains(&reviewer), "{line}");
    assert_eq!(all_chats(&rig), before, "no second reviewer starts");
    assert!(rig.core.workspace.chat(&reviewer_of("abcdef2")).unwrap().is_none());
    for _ in 0..100 {
        if has_message(&rig, &reviewer, "Review commit abcdef2 (you reviewed abcdef1 before)") { break; }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(has_message(&rig, &reviewer, "Review commit abcdef2 (you reviewed abcdef1 before)"));
    // A follow-up round keeps the first round's rules: no subagents, and the
    // Mast UI flow evidence check.
    assert!(has_message(&rig, &reviewer, "do not start subagents"));
    assert!(has_message(&rig, &reviewer, "Mast UI flow evidence"));
    let records = rig.core.review_dispatch.records_for_item(&item);
    assert!(records.iter().any(|record| record.commit_sha == "abcdef2"
        && record.state == DispatchState::Started { chat_id: reviewer.clone() }), "{records:?}");

    // A repeat of the same report is the same round, not a second message.
    let again = report_completion(&rig, &worker, "abcdef2").await;
    assert!(again["reviewDispatch"].as_str().unwrap().contains(&reviewer), "{again}");
    assert_eq!(all_chats(&rig), before);

    // The reviewer is archived (or the Manager wants a fresh one): the next
    // commit starts a new reviewer.
    rig.core.workspace.set_chat_archived(&reviewer, true).unwrap();
    let third = report_completion(&rig, &worker, "abcdef3").await;
    assert!(third["reviewDispatch"].as_str().unwrap().contains("Review dispatched"), "{third}");
    assert!(rig.core.workspace.chat(&reviewer_of("abcdef3")).unwrap().is_some());
    rig.core.shutdown().await;
}

// A round for an existing reviewer that could not be sent is not Started: a
// retry sends it, and when that reviewer was archived meanwhile the retry
// starts a fresh one instead of sending to it.
#[tokio::test(flavor = "multi_thread")]
async fn an_unsent_review_round_is_retried_and_a_new_reviewer_replaces_an_archived_one() {
    use mast_proto::{DispatchKind, DispatchState, dispatch_operation_id};
    let rig = rig().await;
    let (_manager, item, worker) = manager_with_worker(&rig, "unsent").await;
    let reviewer_of = |sha: &str| derive_id(&dispatch_operation_id(DispatchKind::Review, &item, sha), roles::CHAT);
    let state = |sha: &str| {
        rig.core.review_dispatch.records_for_item(&item).into_iter()
            .find(|record| record.commit_sha == sha).unwrap().state
    };
    let dispatch = |reply: serde_json::Value| reply["reviewDispatch"].as_str().unwrap().to_owned();
    report_completion(&rig, &worker, "abcdef1").await;
    let reviewer = reviewer_of("abcdef1");

    rig.core.review_dispatch.test_fail_review_round(true);
    let line = dispatch(report_completion(&rig, &worker, "abcdef2").await);
    assert!(line.contains("not sent yet"), "{line}");
    assert_eq!(state("abcdef2"), DispatchState::Sending { chat_id: reviewer.clone() });
    rig.core.review_dispatch.test_fail_review_round(false);
    let line = dispatch(report_completion(&rig, &worker, "abcdef2").await);
    assert!(line.contains("existing reviewer chat") && line.contains(&reviewer), "{line}");
    assert_eq!(state("abcdef2"), DispatchState::Started { chat_id: reviewer.clone() });
    // The abcdef2 round waits for the reviewer's first turn. Archiving before
    // it is delivered and its turn ends would let that delivery un-archive it.
    wait_for(
        || transcript_has(&rig, &reviewer, "Review commit abcdef2")
            && rig.core.sessions.session_status(&reviewer).is_some_and(|session| session.status == mast_proto::SessionStatus::Idle),
        "the abcdef2 round's turn to end",
    ).await;

    rig.core.review_dispatch.test_fail_review_round(true);
    let line = dispatch(report_completion(&rig, &worker, "abcdef3").await);
    assert!(line.contains("not sent yet"), "{line}");
    rig.core.review_dispatch.test_fail_review_round(false);
    rig.core.workspace.set_chat_archived(&reviewer, true).unwrap();
    let line = dispatch(report_completion(&rig, &worker, "abcdef3").await);
    assert!(line.contains("Review dispatched"), "{line}");
    assert_eq!(state("abcdef3"), DispatchState::Started { chat_id: reviewer_of("abcdef3") });
    assert!(rig.core.workspace.chat(&reviewer_of("abcdef3")).unwrap().is_some());
    assert!(!has_message(&rig, &reviewer, "Review commit abcdef3"), "nothing goes to the archived reviewer");
    rig.core.shutdown().await;
}

// A review round never revives its reviewer: archived while the round waited
// for the chat's queue, the send is refused under the queue's lock and the
// chat stays archived with no new message.
#[tokio::test(flavor = "multi_thread")]
async fn a_review_round_never_revives_an_archived_reviewer() {
    use mast_proto::{DispatchKind, dispatch_operation_id};
    let rig = rig().await;
    let (_manager, item, worker) = manager_with_worker(&rig, "no-revive").await;
    let reviewer = derive_id(&dispatch_operation_id(DispatchKind::Review, &item, "abcdef1"), roles::CHAT);
    report_completion(&rig, &worker, "abcdef1").await;
    wait_for_first_role_turn(&rig, &reviewer).await;
    rig.core.workspace.set_chat_archived(&reviewer, true).unwrap();

    let refused = rig.core.doc_host
        .queue_review_round_message(&reviewer, "no-revive-round", "Review commit abcdef2")
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("archived"), "{refused}");
    assert!(rig.core.workspace.chat(&reviewer).unwrap().unwrap().archived, "the reviewer stays archived");
    assert!(!has_message(&rig, &reviewer, "Review commit abcdef2"));
    rig.core.shutdown().await;
}

// A round becomes Started only once its message is saved with the reviewer's
// chat: when that save fails the round stays Sending, and the retry sends the
// same message once and then records Started.
#[tokio::test(flavor = "multi_thread")]
async fn a_review_round_is_started_only_once_its_message_is_saved() {
    use mast_proto::{DispatchKind, DispatchState, dispatch_operation_id};
    let rig = rig().await;
    let (_manager, item, worker) = manager_with_worker(&rig, "unsaved-round").await;
    let reviewer = derive_id(&dispatch_operation_id(DispatchKind::Review, &item, "abcdef1"), roles::CHAT);
    let state = |sha: &str| {
        rig.core.review_dispatch.records_for_item(&item).into_iter()
            .find(|record| record.commit_sha == sha).unwrap().state
    };
    let dispatch = |reply: serde_json::Value| reply["reviewDispatch"].as_str().unwrap().to_owned();
    report_completion(&rig, &worker, "abcdef1").await;
    wait_for_first_role_turn(&rig, &reviewer).await;

    let failing = reviewer.clone();
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event: &str, chat: &str| {
        event == "chat_persist_failure" && chat == failing
    })));
    let line = dispatch(report_completion(&rig, &worker, "abcdef2").await);
    assert!(line.contains("not sent yet") && line.contains("could not be saved"), "{line}");
    assert_eq!(state("abcdef2"), DispatchState::Sending { chat_id: reviewer.clone() });

    rig.core.sessions.agent_tokens().manager_status().set_test_hook(None);
    let line = dispatch(report_completion(&rig, &worker, "abcdef2").await);
    assert!(line.contains("existing reviewer chat") && line.contains(&reviewer), "{line}");
    assert_eq!(state("abcdef2"), DispatchState::Started { chat_id: reviewer.clone() });
    wait_for(|| has_message(&rig, &reviewer, "Review commit abcdef2"), "the round's message").await;
    let message = derive_id(&dispatch_operation_id(DispatchKind::Review, &item, "abcdef2"), "review-round");
    let doc = rig.core.doc_host.open(&reviewer).unwrap();
    let copies = doc.doc().read_queue().unwrap().iter().filter(|queued| queued.id == message).count()
        + doc.doc().read_entries().unwrap().iter().filter(|entry| entry.id == message).count();
    assert_eq!(copies, 1, "the retry sends the same message once");
    rig.core.shutdown().await;
}

// An unsent round whose Manager handed off since is taken over by the new
// Manager with the same message, instead of staying blocked.
#[tokio::test(flavor = "multi_thread")]
async fn an_unsent_review_round_moves_to_the_new_manager_after_a_hand_off() {
    use mast_proto::{DispatchKind, DispatchState, dispatch_operation_id};
    let rig = rig().await;
    let (manager, item, worker) = manager_with_worker(&rig, "unsent-mgr").await;
    let reviewer = derive_id(&dispatch_operation_id(DispatchKind::Review, &item, "abcdef1"), roles::CHAT);
    let record = |sha: &str| {
        rig.core.review_dispatch.records_for_item(&item).into_iter()
            .find(|record| record.commit_sha == sha).unwrap()
    };
    report_completion(&rig, &worker, "abcdef1").await;
    settle(&rig, &manager).await;
    rig.core.review_dispatch.test_fail_review_round(true);
    let line = report_completion(&rig, &worker, "abcdef2").await["reviewDispatch"].as_str().unwrap().to_owned();
    assert!(line.contains("not sent yet"), "{line}");
    rig.core.review_dispatch.test_fail_review_round(false);

    let successor = hand_off_by_hand(&rig, &manager, "unsent-mgr-handoff").await;
    let line = report_completion(&rig, &worker, "abcdef2").await["reviewDispatch"].as_str().unwrap().to_owned();
    assert!(line.contains("existing reviewer chat") && line.contains(&reviewer), "{line}");
    let sent = record("abcdef2");
    assert_eq!(sent.state, DispatchState::Started { chat_id: reviewer.clone() });
    assert_eq!(sent.manager_chat_id, successor, "the new Manager owns the round");
    wait_for(|| has_message(&rig, &reviewer, "Review commit abcdef2"), "the round on the reviewer").await;
    rig.core.shutdown().await;
}

// C43: the review reports to the orchestrator that owns the item, a Lead on
// it here, not to the project's Manager.
#[tokio::test(flavor = "multi_thread")]
async fn the_review_reports_to_the_lead_that_owns_the_item() {
    use mast_proto::{DispatchKind, dispatch_operation_id};
    let rig = rig().await;
    let (manager, item, worker) = manager_with_worker(&rig, "owner").await;
    let lead = "owner-lead";
    rig.core.workspace.create_chat_with_parent(lead, Some(SPACE), Some(DEVICE), None, None, Some(manager.clone())).unwrap();
    rig.core.workspace.adopt_standing_role(mast_proto::StandingRoleKind::Lead, &item, lead, &[]).unwrap();

    let reply = report_completion(&rig, &worker, "abcdef1").await;
    assert!(reply["reviewDispatch"].as_str().unwrap().contains("Review dispatched"), "{reply}");
    let reviewer = derive_id(&dispatch_operation_id(DispatchKind::Review, &item, "abcdef1"), roles::CHAT);
    let parent = rig.core.workspace.chat(&reviewer).unwrap().unwrap().parent_chat_id;
    assert_eq!(parent.as_deref(), Some(lead));
    rig.core.shutdown().await;
}

// C43: a reviewer started by hand on the item cannot complete it either.
#[tokio::test(flavor = "multi_thread")]
async fn a_hand_started_reviewer_cannot_complete_the_item() {
    use mast_proto::agent_tools::{TOOL_CALL_METHOD, tools::SET_STATUS};
    use mast_proto::work_outline::WorkItemStatus;
    let rig = rig().await;
    let (manager, item, _worker) = manager_with_worker(&rig, "hand-review").await;
    let reviewer = "hand-reviewer";
    rig.core.workspace.create_chat_with_parent(reviewer, Some(SPACE), Some(DEVICE), None, None, Some(manager)).unwrap();
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({
        "op": "assignChatToWorkItem", "chatId": reviewer, "workItemId": &item, "operationId": "hand-review-assign",
    })).await.unwrap();
    assert!(rig.core.workspace.set_chat_launch_role_if_absent(reviewer, mast_proto::LaunchRole::Reviewer).unwrap());
    let token = rig.core.sessions.agent_tokens().mint(reviewer, "hand-review", SPACE, &rig.core.device_id);
    rig.client
        .call(TOOL_CALL_METHOD, json!({ "token": token.token(), "tool": SET_STATUS, "arguments": { "status": "completed" } }))
        .await
        .unwrap_err();
    assert_ne!(outline(&rig).item(&item).unwrap().status, WorkItemStatus::Completed);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_stamped_reviewer_is_stopped_by_the_role_catalog() {
    use mast_proto::agent_tools::{TOOL_CALL_METHOD, tools::SET_STATUS};
    use mast_proto::work_outline::WorkItemStatus;

    let rig = rig().await;
    let (owner, item, worker) = manager_with_worker(&rig, "review-guard").await;
    // A chat that already holds a worker stamp when the review launch adopts it
    // keeps the Worker catalog, so set_status is listed and only the older
    // reviewer guard stands between it and the item.
    let operation = mast_proto::dispatch_operation_id(mast_proto::DispatchKind::Review, &item, "abcdef3");
    let reviewer = derive_id(&operation, roles::CHAT);
    rig.core.workspace
        .create_chat_with_parent(&reviewer, Some(SPACE), None, None, None, Some(owner.clone()))
        .unwrap();
    assert!(rig.core.workspace.set_chat_launch_role_if_absent(&reviewer, mast_proto::LaunchRole::Worker).unwrap());
    let reply = report_completion(&rig, &worker, "abcdef3").await;
    assert!(reply["reviewDispatch"].as_str().unwrap().contains("Review dispatched"));
    assert_eq!(rig.core.workspace.chat_launch_role(&reviewer).as_deref(), Some("worker"));

    let tokens = rig.core.sessions.agent_tokens();
    let reviewer_token = tokens.mint(&reviewer, "review-guard", SPACE, &rig.core.device_id);
    let error = rig
        .client
        .call(TOOL_CALL_METHOD, json!({
            "token": reviewer_token.token(), "tool": SET_STATUS, "arguments": { "status": "completed" },
        }))
        .await
        .unwrap_err();
    // The Worker catalog does not list set_status, so the role check stops it
    // before the older reviewer guard is reached.
    assert!(error.to_string().contains("not available to this role"), "{error}");
    assert_ne!(outline(&rig).item(&item).unwrap().status, WorkItemStatus::Completed);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_manager_stamped_reviewer_is_stopped_by_the_reviewer_status_guard() {
    use mast_proto::agent_tools::{TOOL_CALL_METHOD, tools::SET_STATUS};
    use mast_proto::work_outline::WorkItemStatus;

    let rig = rig().await;
    let (owner, item, worker) = manager_with_worker(&rig, "review-status-guard").await;
    // A chat that already holds a Manager stamp keeps the Manager catalog, which
    // lists set_status, so only the reviewer guard stands between it and the item.
    let operation = mast_proto::dispatch_operation_id(mast_proto::DispatchKind::Review, &item, "abcdef4");
    let reviewer = derive_id(&operation, roles::CHAT);
    rig.core.workspace
        .create_chat_with_parent(&reviewer, Some(SPACE), None, None, None, Some(owner.clone()))
        .unwrap();
    assert!(rig.core.workspace.set_chat_launch_role_if_absent(&reviewer, mast_proto::LaunchRole::Manager).unwrap());
    let reply = report_completion(&rig, &worker, "abcdef4").await;
    assert!(reply["reviewDispatch"].as_str().unwrap().contains("Review dispatched"));
    assert_eq!(rig.core.workspace.chat_launch_role(&reviewer).as_deref(), Some("manager"));

    let tokens = rig.core.sessions.agent_tokens();
    let reviewer_token = tokens.mint(&reviewer, "review-status-guard", SPACE, &rig.core.device_id);
    let error = rig
        .client
        .call(TOOL_CALL_METHOD, json!({
            "token": reviewer_token.token(), "tool": SET_STATUS,
            "arguments": { "workItemId": &item, "status": "completed", "idempotencyKey": "guard" },
        }))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("A dispatched reviewer cannot change the status"), "{error}");
    assert_ne!(outline(&rig).item(&item).unwrap().status, WorkItemStatus::Completed);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chat_started_for_a_work_item_cannot_re_associate_with_another() {
    let rig = rig().await;
    let (_, item, worker) = manager_with_worker(&rig, "reassoc").await;
    let other = create_child(&rig, "reassoc-other", "Other").await;
    let service = rig.core.rpc_service();
    let assign = |target: &str| {
        serde_json::from_value(json!({
            "op": "assignChatToWorkItem", "chatId": &worker, "workItemId": target, "operationId": "reassoc-op",
        }))
        .unwrap()
    };
    let error = service.work_outline().authorize_agent(&worker, &assign(&other)).unwrap_err();
    assert!(error.to_string().contains("cannot re-associate a Chat started for a work item"), "{error:?}");
    // Re-associating with the item it was started for is a no-op the rule allows.
    service.work_outline().authorize_agent(&worker, &assign(&item)).unwrap();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn dispatched_reviewer_cannot_hand_back_the_reviewed_item() {
    use mast_proto::agent_tools::{TOOL_CALL_METHOD, operation_id, tools};

    let rig = rig().await;
    let (_, item, worker) = manager_with_worker(&rig, "review-handback").await;
    report_completion(&rig, &worker, "abcdef2").await;
    let operation = mast_proto::dispatch_operation_id(mast_proto::DispatchKind::Review, &item, "abcdef2");
    let reviewer = derive_id(&operation, roles::CHAT);
    let tokens = rig.core.sessions.agent_tokens();
    let lease = tokens.mint(&reviewer, "review-handback", SPACE, &rig.core.device_id);
    let call = |tool, arguments| rig.client.call(TOOL_CALL_METHOD, json!({
        "token": lease.token(), "tool": tool, "arguments": arguments,
    }));
    let current = call(tools::READ_CURRENT, json!({})).await.unwrap();
    assert_eq!(current["workItem"]["id"], item);
    let generation = current["assignmentGeneration"].as_str().unwrap();
    let key = "reviewer-handback";
    let error = call(tools::FINAL_HANDBACK, json!({
        "expectedGeneration": generation, "idempotencyKey": key, "report": "Review findings",
    })).await.unwrap_err();
    assert!(error.to_string().contains("A dispatched reviewer cannot hand back"), "{error}");
    assert!(rig.core.workspace.registry_row(
        mast_doc::registry::final_handback::KIND_FINAL_HANDBACKS, &operation_id(&reviewer, key),
    ).is_none());
    assert!(!rig.core.workspace.chat(&reviewer).unwrap().unwrap().archived);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_review_whose_launch_failed_resumes_as_the_same_chat() {
    use mast_engine::review_dispatch::ReviewDispatcher;
    use mast_proto::DispatchState;
    let rig = rig().await;
    let (_, item, worker) = manager_with_worker(&rig, "rf").await;
    let launcher = service(&rig);
    let dispatcher = ReviewDispatcher::new(rig.core.workspace.clone(), launcher.clone(), None);
    launcher.inject_fault(Some(LaunchStep::Assigned));
    let line = dispatcher.dispatch(&worker, &completion("abcdef1")).await.unwrap().unwrap();
    assert!(line.contains("not started yet"), "{line}");
    assert_eq!(dispatcher.records_for_item(&item)[0].state, DispatchState::Claimed);

    // The retry replays the recorded launch and adopts the half-made chat.
    let line = dispatcher.dispatch(&worker, &completion("abcdef1")).await.unwrap().unwrap();
    assert!(line.contains("Review dispatched"), "{line}");
    let records = dispatcher.records_for_item(&item);
    assert_eq!(records.len(), 1);
    let DispatchState::Started { chat_id } = &records[0].state else { panic!("{:?}", records[0].state) };
    assert_eq!(
        rig.core.workspace.read_chats().unwrap().iter().filter(|c| &c.id == chat_id).count(),
        1
    );
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_review_launch_interrupted_after_the_stamp_still_holds_its_role_once_replayed() {
    let rig = rig().await;
    let launcher = service(&rig);
    let mut p = params(&rig, "role-replay", "review it");
    p.launch_role = Some(mast_proto::LaunchRole::Verifier);
    let chat = derive_id(&p.operation_id, roles::CHAT);
    for step in [LaunchStep::ChatCreated, LaunchStep::Assigned] {
        launcher.inject_fault(Some(step));
        assert!(launcher.create_chat_for_work_item(&p).await.is_err(), "{step:?}");
        assert_eq!(rig.core.workspace.chat_launch_role(&chat).as_deref(), Some("verifier"), "{step:?}");
    }
    launcher.inject_fault(None);
    let reply = launcher.create_chat_for_work_item(&p).await.unwrap();
    assert_eq!(reply.chat_id, chat);
    assert_eq!(rig.core.workspace.chat_launch_role(&chat).as_deref(), Some("verifier"));
    // The stamp is first-write-wins: a later, wider claim on the same chat changes nothing.
    assert!(!rig.core.workspace.set_chat_launch_role_if_absent(&chat, mast_proto::LaunchRole::Worker).unwrap());
    assert_eq!(rig.core.workspace.chat_launch_role(&chat).as_deref(), Some("verifier"));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn dispatch_is_blocked_on_a_synced_workspace() {
    use mast_engine::review_dispatch::ReviewDispatcher;
    use mast_proto::DispatchState;
    let rig = rig().await;
    let (_, item, worker) = manager_with_worker(&rig, "rb").await;
    let dispatcher = ReviewDispatcher::new(rig.core.workspace.clone(), service(&rig), None);
    // Connecting any registry server ends sole authority for this engine.
    rig.core.workspace.connect_registry_url("ws://127.0.0.1:9/never");
    assert!(!rig.core.workspace.is_local_authority());
    let before = all_chats(&rig);
    let line = dispatcher.dispatch(&worker, &completion("abcdef1")).await.unwrap().unwrap();
    assert!(line.contains("blocked (user)"), "{line}");
    assert_eq!(all_chats(&rig), before, "nothing starts");
    let records = dispatcher.records_for_item(&item);
    assert!(matches!(&records[0].state, DispatchState::Blocked { owner, .. } if owner == "user"));
    assert!(records[0].launch.is_none());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_report_without_a_manager_or_with_a_bad_commit_starts_nothing() {
    use mast_engine::review_dispatch::ReviewDispatcher;
    let rig = rig().await;
    // No project, no Manager: an ordinary report.
    let worker = launch(&rig, &params(&rig, "nm-worker", "Build")).await.unwrap().chat_id;
    let dispatcher = ReviewDispatcher::new(rig.core.workspace.clone(), service(&rig), None);
    assert_eq!(dispatcher.dispatch(&worker, &completion("abcdef1")).await.unwrap(), None);
    assert!(dispatcher.dispatch(&worker, &completion("nothex!")).await.is_err());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::await_holding_lock)] // test-only; holding the guard across the await is intended
async fn the_completion_hook_sees_each_dispatch_of_a_manager_project() {
    use mast_engine::review_dispatch::{CompletionEvent, ReviewDispatcher};
    use mast_proto::DispatchState;
    use std::sync::Mutex;
    let rig = rig().await;
    let (manager, item, worker) = manager_with_worker(&rig, "ch").await;
    let dispatcher = ReviewDispatcher::new(rig.core.workspace.clone(), service(&rig), None);
    let events: Arc<Mutex<Vec<CompletionEvent>>> = Arc::default();
    let seen = events.clone();
    dispatcher.set_completion_hook(Arc::new(move |event| seen.lock().unwrap().push(event.clone())));

    dispatcher.dispatch(&worker, &completion("ABCDEF1")).await.unwrap().unwrap();
    let DispatchState::Started { chat_id: reviewer } = dispatcher.records_for_item(&item)[0].state.clone() else {
        panic!("the review started")
    };
    // A replay reports the same event again, so a hook must be idempotent.
    dispatcher.dispatch(&worker, &completion("abcdef1")).await.unwrap().unwrap();
    let snapshot = mast_doc::materialize_work_outline(
        SPACE, &rig.core.workspace.work_outline_inputs(SPACE),
    );
    let expected = CompletionEvent {
        worker_chat_id: worker.clone(),
        work_item_id: item.clone(),
        space_id: SPACE.into(),
        assignment_generation: snapshot.assignments.iter()
            .find(|assignment| assignment.chat_id == worker).unwrap().generation.clone(),
        manager_chat_id: manager.clone(),
        tested_sha: "abcdef1".into(),
        evidence: "nextest: 120 passed".into(),
        reviewer_chat_id: Some(reviewer.clone()),
    };
    assert_eq!(*events.lock().unwrap(), vec![expected.clone(), expected]);

    // A bad commit is an error before any event, and the reviewer reporting
    // back completes nothing of its own.
    assert!(dispatcher.dispatch(&worker, &completion("nothex!")).await.is_err());
    assert_eq!(dispatcher.dispatch(&reviewer, &completion("abcdef1")).await.unwrap(), None);
    assert_eq!(events.lock().unwrap().len(), 2);

    // Start a second review, then have the first reviewer report the second
    // commit. The second commit's record belongs to the worker; its presence
    // cannot turn this reviewer's skipped dispatch into a worker completion.
    dispatcher
        .dispatch(&worker, &completion("fedcba9"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        dispatcher
            .dispatch(&reviewer, &completion("fedcba9"))
            .await
            .unwrap(),
        None
    );
    let seen = events.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[2].worker_chat_id, worker);
    assert_eq!(seen[2].tested_sha, "fedcba9");
    drop(seen);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn blocked_fresh_and_replayed_reviews_report_to_the_parent_without_a_land_hook() {
    use mast_proto::DispatchState;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let rig = rig().await;
    let (manager, item, worker) = manager_with_worker(&rig, "blocked-hook").await;
    rig.core.orchestrator_wakes.note_user_activity(&manager, Some(true)).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    rig.core.review_dispatch.set_completion_hook(Arc::new(move |_| {
        seen.fetch_add(1, Ordering::SeqCst);
    }));

    let started_sha = "abcdef1";
    let claimed_sha = "abcdef2";
    let fresh_sha = "abcdef3";
    report_completion(&rig, &worker, started_sha).await;
    // An archived reviewer is not reused: the next commit launches a new one.
    // Its first turn ends first, so nothing running revives it after the archive.
    wait_for_first_role_turn(&rig, &reviewer_of(&item, started_sha)).await;
    rig.core.workspace.set_chat_archived(&reviewer_of(&item, started_sha), true).unwrap();
    rig.core.test_inject_work_item_launch_fault(LaunchStep::Assigned);
    report_completion(&rig, &worker, claimed_sha).await;
    let started = dispatch_state(&rig, &item, started_sha);
    assert!(matches!(started, DispatchState::Started { .. }));
    assert_eq!(dispatch_state(&rig, &item, claimed_sha), DispatchState::Claimed);
    assert!(rig.core.workspace.chat(&reviewer_of(&item, claimed_sha)).unwrap().is_some());
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    rig.core.workspace.connect_registry_url("ws://127.0.0.1:9/never");
    let before = all_chats(&rig);
    for sha in [started_sha, claimed_sha, fresh_sha] {
        let reply = rig.client.call(methods::REPORT_TO_PARENT, json!({
            "chatId": worker, "text": format!("completion {sha}"), "completion": completion(sha)
        })).await.unwrap();
        let line = dispatch_line(&reply);
        assert!(line.contains("blocked (user)") && line.contains("authoritative engine"), "{line}");
        let held = rig.core.orchestrator_wakes.status(&manager).held;
        assert!(held.iter().filter_map(|wake| wake.report.as_deref()).any(|report| {
            report.contains(&line) && report.contains(&format!("completion {sha}"))
        }));
    }
    assert_eq!(all_chats(&rig), before);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(dispatch_state(&rig, &item, started_sha), started);
    assert_eq!(dispatch_state(&rig, &item, claimed_sha), DispatchState::Claimed);
    assert!(matches!(dispatch_state(&rig, &item, fresh_sha), DispatchState::Blocked { .. }));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_manager_reads_the_dispatch_line_and_a_corrupt_store_is_kept_aside() {
    use mast_engine::review_dispatch::ReviewDispatcher;
    let rig = rig().await;
    let (manager, item, worker) = manager_with_worker(&rig, "rw").await;
    // A draft in the Manager's composer holds the wake, so it can be read.
    rig.core.orchestrator_wakes.note_user_activity(&manager, Some(true)).await;
    let first = report_completion(&rig, &worker, "abcdef1").await;
    let line = first["reviewDispatch"].as_str().unwrap().to_owned();
    let reports = |rig: &Rig| -> Vec<String> {
        rig.core.orchestrator_wakes.status(&manager).held.into_iter().filter_map(|e| e.report).collect()
    };
    assert!(reports(&rig).iter().any(|r| r.contains(&line)), "{:?}", reports(&rig));
    let again = report_completion(&rig, &worker, "abcdef1").await;
    assert_eq!(again["reviewDispatch"].as_str(), Some(line.as_str()));
    let record = rig.core.review_dispatch.records_for_item(&item).remove(0);

    // A reviewer that reports with a completion does not start another review.
    let DispatchStateStarted(reviewer) = started(&record);
    let before = all_chats(&rig);
    let via_reviewer = rig.core.review_dispatch.dispatch(&reviewer, &completion("fedcba9")).await.unwrap();
    assert_eq!(via_reviewer, None);
    assert_eq!(all_chats(&rig), before);

    // A corrupt store is moved aside, never overwritten.
    let store = rig.root.join("corrupt-store.json");
    std::fs::write(&store, b"{ not json").unwrap();
    let dispatcher = ReviewDispatcher::new(rig.core.workspace.clone(), service(&rig), Some(store.clone()));
    assert!(dispatcher.records_for_item(&item).is_empty());
    assert!(!store.exists());
    let kept = std::fs::read_dir(&rig.root).unwrap().filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().starts_with("corrupt-store.corrupt-"));
    assert!(kept, "the bad file is kept");

    // The fresh store dispatches normally.
    let line = dispatcher.dispatch(&worker, &completion("0a0a0a0")).await.unwrap().unwrap();
    assert!(line.contains("Review dispatched"), "{line}");

    // Too-long text and lines keep the dispatch line inside the report cap.
    let long = "x".repeat(6000);
    let combined = mast_engine::review_dispatch::with_dispatch_line_for_tests(&long, &"y".repeat(2000));
    assert!(combined.len() <= mast_proto::MAX_WORKER_REPORT_BYTES, "{}", combined.len());
    assert!(combined.contains("[report cut]"));
    rig.core.shutdown().await;
}

fn reviewer_of(item: &str, sha: &str) -> String {
    let op = mast_proto::dispatch_operation_id(mast_proto::DispatchKind::Review, item, sha);
    derive_id(&op, roles::CHAT)
}

fn dispatch_state(rig: &Rig, item: &str, sha: &str) -> mast_proto::DispatchState {
    rig.core
        .review_dispatch
        .records_for_item(item)
        .into_iter()
        .find(|record| record.commit_sha == sha)
        .unwrap_or_else(|| panic!("no record for {sha}"))
        .state
}

fn dispatch_line(reply: &Value) -> String {
    reply["reviewDispatch"].as_str().expect("a dispatch line").to_owned()
}

/// A review claimed but never given a chat is finished by its retry: the retry
/// checks the Manager and the blockers again, and replays the claimed launch
/// once nothing blocks it.
#[tokio::test(flavor = "multi_thread")]
async fn a_claimed_review_with_no_chat_starts_over_on_retry() {
    use mast_proto::DispatchState;
    let rig = rig().await;
    let (manager, item, worker) = manager_with_worker(&rig, "rc").await;
    let before = all_chats(&rig);

    rig.core.test_inject_work_item_launch_fault(LaunchStep::Validated);
    let line = dispatch_line(&report_completion(&rig, &worker, "abcdef1").await);
    assert!(line.contains("not started yet"), "{line}");
    assert_eq!(dispatch_state(&rig, &item, "abcdef1"), DispatchState::Claimed);
    let reviewer = reviewer_of(&item, "abcdef1");
    assert!(rig.core.workspace.chat(&reviewer).unwrap().is_none(), "no chat was made");
    assert_eq!(all_chats(&rig), before);

    // The retry starts the reviewer once, under the Manager.
    let line = dispatch_line(&report_completion(&rig, &worker, "abcdef1").await);
    assert!(line.contains("Review dispatched") && line.contains(&reviewer), "{line}");
    assert_eq!(all_chats(&rig), before + 1);
    assert_eq!(
        rig.core.workspace.chat(&reviewer).unwrap().unwrap().parent_chat_id.as_deref(),
        Some(manager.as_str())
    );
    assert_eq!(dispatch_state(&rig, &item, "abcdef1"), DispatchState::Started { chat_id: reviewer.clone() });
    // An archived reviewer is not reused: the next commit claims a new one.
    // Its first turn ends first, so nothing running revives it after the archive.
    wait_for_first_role_turn(&rig, &reviewer).await;
    rig.core.workspace.set_chat_archived(&reviewer, true).unwrap();

    // A claim with no chat meets a blocker that appeared since: it is recorded
    // as blocked and starts nothing.
    rig.core.test_inject_work_item_launch_fault(LaunchStep::Validated);
    let line = dispatch_line(&report_completion(&rig, &worker, "1234567").await);
    assert!(line.contains("not started yet"), "{line}");
    assert_eq!(dispatch_state(&rig, &item, "1234567"), DispatchState::Claimed);
    rig.core.workspace.connect_registry_url("ws://127.0.0.1:9/never");
    let chats = all_chats(&rig);
    let line = dispatch_line(&report_completion(&rig, &worker, "1234567").await);
    assert!(line.contains("blocked (user)"), "{line}");
    assert!(matches!(dispatch_state(&rig, &item, "1234567"), DispatchState::Blocked { .. }));
    assert_eq!(all_chats(&rig), chats, "nothing starts");
    rig.core.shutdown().await;
}

// A commit that was blocked while an earlier commit's reviewer was live goes
// to that reviewer once the blocker clears, keeping its first report's
// evidence, instead of starting a second reviewer.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_blocked_earlier_goes_to_the_live_reviewer_once_the_blocker_clears() {
    use mast_proto::DispatchState;
    let rig = rig().await;
    let (manager, item, worker) = manager_with_worker(&rig, "bl").await;
    report_completion(&rig, &worker, "abcdef1").await;
    let reviewer = reviewer_of(&item, "abcdef1");
    assert_eq!(dispatch_state(&rig, &item, "abcdef1"), DispatchState::Started { chat_id: reviewer.clone() });

    rig.core.workspace.set_chat_archived(&manager, true).unwrap();
    let line = rig.core.review_dispatch.dispatch(&worker, &completion("abcdef2")).await.unwrap().unwrap();
    assert!(line.contains("blocked"), "{line}");
    assert!(matches!(dispatch_state(&rig, &item, "abcdef2"), DispatchState::Blocked { .. }));
    rig.core.workspace.set_chat_archived(&manager, false).unwrap();

    let before = all_chats(&rig);
    let retry = mast_proto::ReportCompletion { evidence: "a later report".into(), ..completion("abcdef2") };
    let line = rig.core.review_dispatch.dispatch(&worker, &retry).await.unwrap().unwrap();
    assert!(line.contains("existing reviewer chat") && line.contains(&reviewer), "{line}");
    assert_eq!(all_chats(&rig), before, "no second reviewer starts");
    assert!(rig.core.workspace.chat(&reviewer_of(&item, "abcdef2")).unwrap().is_none());
    let record = rig.core.review_dispatch.records_for_item(&item).into_iter()
        .find(|record| record.commit_sha == "abcdef2").unwrap();
    assert_eq!(record.state, DispatchState::Started { chat_id: reviewer });
    assert_eq!(record.evidence, "nextest: 120 passed", "the first report's evidence is kept");
    rig.core.shutdown().await;
}

/// A blocked claim that resumes is Claimed again before its launch runs, so a
/// reviewer whose launch failed after queuing its first turn is still known
/// as a reviewer and its own report dispatches nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_review_is_claimed_again_so_its_reviewer_never_dispatches_another() {
    use mast_proto::DispatchState;
    let rig = rig().await;
    let (manager, item, worker) = manager_with_worker(&rig, "rr").await;
    rig.core.test_inject_work_item_launch_fault(LaunchStep::Validated);
    let line = dispatch_line(&report_completion(&rig, &worker, "abcdef2").await);
    assert!(line.contains("not started yet"), "{line}");

    // A report to an archived parent is refused before dispatch, so the
    // blocked attempt goes to the engine's dispatcher directly.
    rig.core.workspace.set_chat_archived(&manager, true).unwrap();
    let line = rig.core.review_dispatch.dispatch(&worker, &completion("abcdef2")).await.unwrap().unwrap();
    assert!(line.contains("blocked"), "{line}");
    assert!(matches!(dispatch_state(&rig, &item, "abcdef2"), DispatchState::Blocked { .. }));
    rig.core.workspace.set_chat_archived(&manager, false).unwrap();

    // The resumed launch fails after its first turn is queued.
    rig.core.test_inject_work_item_launch_fault(LaunchStep::TurnQueued);
    let line = dispatch_line(&report_completion(&rig, &worker, "abcdef2").await);
    assert!(line.contains("not started yet"), "{line}");
    assert_eq!(dispatch_state(&rig, &item, "abcdef2"), DispatchState::Claimed);
    let reviewer = reviewer_of(&item, "abcdef2");
    assert!(rig.core.workspace.chat(&reviewer).unwrap().is_some(), "the reviewer chat exists");

    let chats = all_chats(&rig);
    let reply = report_completion(&rig, &reviewer, "abcdef3").await;
    assert!(reply["reviewDispatch"].is_null(), "a reviewer's report dispatches nothing: {reply}");
    assert_eq!(all_chats(&rig), chats);
    rig.core.shutdown().await;
}

/// A report that overlaps a resumed launch leaves that launch's record alone.
/// The resume is held by the launch guard after it registers as running and
/// before it makes its chat; the worker, now archived, reports again; then the
/// resume goes on and fails after queuing its reviewer's first turn.
#[tokio::test(flavor = "multi_thread")]
async fn an_overlapping_report_never_blocks_a_resumed_review_or_hides_its_reviewer() {
    use mast_proto::DispatchState;
    let rig = rig().await;
    let (_, item, worker) = manager_with_worker(&rig, "ro").await;
    rig.core.test_inject_work_item_launch_fault(LaunchStep::Validated);
    let line = dispatch_line(&report_completion(&rig, &worker, "abcdef4").await);
    assert!(line.contains("not started yet"), "{line}");

    rig.core.test_inject_work_item_launch_fault(LaunchStep::TurnQueued);
    let dispatcher = rig.core.review_dispatch.clone();
    let op = mast_proto::dispatch_operation_id(mast_proto::DispatchKind::Review, &item, "abcdef4");
    let launch_guard = rig.core.test_work_item_launch_guard().await;
    let resume = {
        let dispatcher = dispatcher.clone();
        let worker = worker.clone();
        tokio::spawn(async move { dispatcher.dispatch(&worker, &completion("abcdef4")).await })
    };
    wait_for(|| dispatcher.test_is_launching(&op), "the resume to register and wait at the launch guard").await;
    let record = |dispatcher: &mast_engine::review_dispatch::ReviewDispatcher| {
        dispatcher.records_for_item(&item).into_iter().find(|record| record.commit_sha == "abcdef4").unwrap()
    };
    let held = record(&dispatcher);
    assert_eq!(held.state, DispatchState::Claimed);

    // The overlapping report, from the now archived worker, writes nothing.
    rig.core.workspace.set_chat_archived(&worker, true).unwrap();
    let overlapping = dispatcher.dispatch(&worker, &completion("abcdef4")).await.unwrap().unwrap();
    assert!(overlapping.contains("already starting"), "{overlapping}");
    assert_eq!(record(&dispatcher), held, "the running launch keeps its record");

    // The resume goes on and fails after its reviewer's first turn is queued.
    drop(launch_guard);
    let line = resume.await.unwrap().unwrap().unwrap();
    assert!(line.contains("not started yet"), "{line}");
    let reviewer = reviewer_of(&item, "abcdef4");
    assert!(rig.core.workspace.chat(&reviewer).unwrap().is_some(), "the reviewer chat exists");
    assert!(!matches!(dispatch_state(&rig, &item, "abcdef4"), DispatchState::Blocked { .. }));
    let records_before = dispatcher.records_for_item(&item).len();
    assert_eq!(dispatcher.dispatch(&reviewer, &completion("abcdef5")).await.unwrap(), None);
    assert_eq!(dispatcher.records_for_item(&item).len(), records_before);
    rig.core.shutdown().await;
}

/// Every way a dispatch can go wrong reaches the Manager as a line on the
/// report, and the report itself is still delivered.
#[tokio::test(flavor = "multi_thread")]
async fn dispatch_failures_reach_the_manager_as_lines_on_the_report() {
    use mast_proto::DispatchState;
    let rig = rig().await;
    let (manager, item, worker) = manager_with_worker(&rig, "re").await;
    rig.core.orchestrator_wakes.note_user_activity(&manager, Some(true)).await;
    let reports = |rig: &Rig| -> Vec<String> {
        rig.core.orchestrator_wakes.status(&manager).held.into_iter().filter_map(|e| e.report).collect()
    };
    let before = all_chats(&rig);

    // A completion the engine rejects.
    let reply = rig
        .client
        .call(
            methods::REPORT_TO_PARENT,
            json!({ "chatId": worker, "text": "STATUS: done",
                    "completion": { "testedSha": "nothex!", "evidence": "ok" } }),
        )
        .await
        .unwrap();
    let line = dispatch_line(&reply);
    assert!(line.starts_with("Review not dispatched: testedSha must be"), "{line}");
    assert!(reports(&rig).iter().any(|r| r.contains(&line)), "{:?}", reports(&rig));
    assert!(rig.core.review_dispatch.records_for_item(&item).is_empty());

    // A first save that fails: nothing is recorded or started, and a retry
    // after the disk recovers dispatches.
    // The dispatcher's store is data/review-dispatches.json; its save writes
    // `review-dispatches.tmp` first, so a directory there fails every save.
    let blocked_tmp = rig.root.join("data").join("review-dispatches.tmp");
    std::fs::create_dir(&blocked_tmp).unwrap();
    let line = dispatch_line(&report_completion(&rig, &worker, "abcdef1").await);
    assert!(line.starts_with("Review not dispatched: could not save dispatch records"), "{line}");
    assert!(reports(&rig).iter().any(|r| r.contains(&line)), "{:?}", reports(&rig));
    assert!(rig.core.review_dispatch.records_for_item(&item).is_empty(), "the claim was rolled back");
    assert_eq!(all_chats(&rig), before);
    std::fs::remove_dir(&blocked_tmp).unwrap();

    // A launch that fails leaves a claim and says it is retried.
    rig.core.test_inject_work_item_launch_fault(LaunchStep::Assigned);
    let line = dispatch_line(&report_completion(&rig, &worker, "abcdef1").await);
    assert!(line.starts_with("Review not started yet"), "{line}");
    assert!(line.contains("retried when this report is delivered again"), "{line}");
    assert_eq!(dispatch_state(&rig, &item, "abcdef1"), DispatchState::Claimed);

    // The retry starts the reviewer, but the state cannot be saved: the line
    // says so, and the answer in memory is still the truthful one.
    std::fs::create_dir(&blocked_tmp).unwrap();
    let line = dispatch_line(&report_completion(&rig, &worker, "abcdef1").await);
    let reviewer = reviewer_of(&item, "abcdef1");
    assert!(line.contains("Review dispatched") && line.contains(&reviewer), "{line}");
    assert!(line.contains("The record was not saved") && line.contains("a restart may start it again"), "{line}");
    assert!(reports(&rig).iter().any(|r| r.contains("The record was not saved")), "{:?}", reports(&rig));
    assert_eq!(dispatch_state(&rig, &item, "abcdef1"), DispatchState::Started { chat_id: reviewer });
    assert_eq!(all_chats(&rig), before + 1, "one reviewer");
    std::fs::remove_dir(&blocked_tmp).unwrap();
    rig.core.shutdown().await;
}

struct DispatchStateStarted(String);
fn started(record: &mast_proto::DispatchRecord) -> DispatchStateStarted {
    match &record.state {
        mast_proto::DispatchState::Started { chat_id } => DispatchStateStarted(chat_id.clone()),
        other => panic!("not started: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Required Actions answer delivery: one delivery per operation, whichever path
// (held queue row or idle turn) a retry takes
// ---------------------------------------------------------------------------

fn answer_turns(rig: &Rig) -> usize {
    rig.mock.turns().iter().filter(|turn| turn.prompt.contains("Re: the answer")).count()
}

/// A busy Chat holds the answer as a queue row. A lost reply replays the same
/// row, the idle path (the Chat went idle before the retry) finds that row
/// instead of starting a second turn, even after the user edited the held
/// text; once the row drained the idle path reports the id as taken and the
/// queue send replays it without a second turn.
#[tokio::test(flavor = "multi_thread")]
async fn answer_delivery_is_one_turn_across_queue_and_idle_retries() {
    let rig = rig().await;
    let chat = launch(&rig, &params(&rig, "op-answer-chat", "start")).await.unwrap().chat_id;
    settle(&rig, &chat).await;
    continue_chat(&rig, &chat, "op-answer-busy", "Working [hold]").await.unwrap();
    wait_for(|| rig.core.sessions.turn_in_flight(&chat), "the busy turn").await;

    let message_id = derive_id("op-answer", roles::MESSAGE);
    let send = json!({ "chatId": chat, "messageId": message_id, "text": "Re: the answer", "attachments": [], "holdForTurnEnd": true });
    let queue = || rig.client.call(methods::QUEUE_MESSAGE, send.clone());
    assert_eq!(queue().await.unwrap()["id"], message_id);
    assert_eq!(queue().await.unwrap()["id"], message_id, "a lost reply replays the row");
    let held = || rig.core.doc_host.open(&chat).unwrap().doc().read_queue().unwrap();
    assert_eq!(held().len(), 1);

    let again = continue_chat(&rig, &chat, "op-answer", "Re: the answer").await.unwrap();
    assert_eq!(again["state"], "queued");
    assert_eq!(again["messageId"], message_id);
    assert_eq!(held().len(), 1, "the idle path did not queue a second copy");
    assert!(
        commands(&rig, &chat).iter().all(|command| !format!("{:?}", command.payload).contains(&message_id)),
        "the idle path did not write a command for the held row"
    );
    // The user edits the held row; the retry still finds it as the delivery.
    rig.client.call(methods::UPDATE_QUEUED_MESSAGE, json!({ "chatId": chat, "id": message_id, "text": "Re: the answer (edited)" })).await.unwrap();
    let edited = continue_chat(&rig, &chat, "op-answer", "Re: the answer").await.unwrap();
    assert_eq!(edited["state"], "queued");

    rig.mock.release();
    wait_for(|| answer_turns(&rig) == 1, "the held answer to run").await;
    settle(&rig, &chat).await;
    let drained = continue_chat(&rig, &chat, "op-answer", "Re: the answer").await.unwrap_err();
    assert!(drained.contains("Cannot verify"), "the idle path does not guess: {drained}");
    assert_eq!(queue().await.unwrap()["id"], message_id, "the queue send replays the drained row");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(answer_turns(&rig), 1, "exactly one turn for the answer");
    rig.core.shutdown().await;
}

/// A command the host rejected delivered nothing, so a queue send under its
/// message id says so instead of answering "already sent".
#[tokio::test(flavor = "multi_thread")]
async fn queue_send_does_not_treat_a_rejected_command_as_delivered() {
    let rig = rig().await;
    let chat = launch(&rig, &params(&rig, "op-reject-chat", "start")).await.unwrap().chat_id;
    settle(&rig, &chat).await;
    continue_chat(&rig, &chat, "op-reject-busy", "Working [hold]").await.unwrap();
    wait_for(|| rig.core.sessions.turn_in_flight(&chat), "the busy turn").await;
    // Keep the command pending until the test rejects it: a drain could
    // otherwise steer it into the busy turn first.
    let held = chat.clone();
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, chat| {
        event == "hold_command_drain" && chat == held
    })));
    let pending = continue_chat(&rig, &chat, "op-rejected", "Re: the answer").await.unwrap();
    let command_id = pending["commandId"].as_str().unwrap().to_owned();
    let doc = rig.core.doc_host.open(&chat).unwrap();
    doc.doc().set_command_status(&command_id, SessionCommandStatus::Rejected, Some("test rejection")).unwrap();
    let message_id = derive_id("op-rejected", roles::MESSAGE);
    let send = json!({ "chatId": chat, "messageId": message_id, "text": "Re: the answer", "attachments": [], "holdForTurnEnd": true });
    let error = rig.client.call(methods::QUEUE_MESSAGE, send).await.unwrap_err().to_string();
    assert!(error.contains("was rejected"), "{error}");
    assert!(doc.doc().read_queue().unwrap().is_empty(), "nothing was queued under the rejected id");
    rig.mock.release();
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// Runs rebuilt from an earlier run (steer fallback, retry, restart) follow the
// setting when they start, not the sandbox the earlier run happened to have
// ---------------------------------------------------------------------------

/// A project's Manager that has finished its first turn under the default
/// (read-only on).
async fn settled_manager(rig: &Rig) -> String {
    mark_project(rig).await;
    let chat = launch(rig, &manager_params(rig, "rebuilt-manager", "Start managing")).await.unwrap().chat_id;
    wait_for(|| manager_chat(rig).as_deref() == Some(chat.as_str()), "Manager role").await;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Start managing")), "first run").await;
    settle(rig, &chat).await;
    assert_eq!(follow_up_run(rig, "Start managing").sandbox, SandboxLevel::ReadOnly, "default on");
    chat
}

/// Queue a turn that kills the harness child, so no live run is left to steer.
async fn crash_turn(rig: &Rig, chat: &str, prompt: &str) {
    let cwd = rig.repo.to_string_lossy().into_owned();
    queue_run(rig, chat, prompt, &cwd);
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains(prompt)), "the crashing turn").await;
    wait_for(|| !rig.core.sessions.has_live_run(chat), "the child to die").await;
}

fn steer(rig: &Rig, chat: &str, prompt: &str) -> String {
    rig.core
        .doc_host
        .queue_command(
            chat,
            SessionCommandPayload::Steer { prompt: prompt.into(), message_id: Some(format!("msg-{prompt}")) },
        )
        .expect("queue steer")
}

fn error_entry_ids(rig: &Rig, chat: &str) -> Vec<String> {
    rig.core
        .doc_host
        .open(chat)
        .ok()
        .and_then(|handle| handle.doc().read_entries().ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| entry.parts.iter().any(|part| matches!(part, mast_doc::MessagePart::Error { .. })))
        .map(|entry| entry.id)
        .collect()
}

/// Sandboxes of the runs that carried `prompt`, oldest first.
fn sandboxes_of(rig: &Rig, prompt: &str) -> Vec<SandboxLevel> {
    rig.mock.runs().into_iter().filter(|run| run.prompt.contains(prompt)).map(|run| run.sandbox).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_manager_steer_that_starts_a_new_turn_follows_the_setting_in_both_directions() {
    let rig = rig().await;
    let chat = settled_manager(&rig).await;
    crash_turn(&rig, &chat, "[crash] while on").await;
    assert_eq!(follow_up_run(&rig, "[crash] while on").sandbox, SandboxLevel::ReadOnly);

    // Off after the run died: the steer's new turn is not stuck with that run's sandbox.
    set_manager_read_only(&rig, false, "steer-off").await;
    steer(&rig, &chat, "steer after off");
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("steer after off")), "the steer's new turn").await;
    settle(&rig, &chat).await;
    assert_ne!(follow_up_run(&rig, "steer after off").sandbox, SandboxLevel::ReadOnly);

    // On again: a run that began unrestricted is restricted for the next one.
    crash_turn(&rig, &chat, "[crash] while off").await;
    assert_ne!(follow_up_run(&rig, "[crash] while off").sandbox, SandboxLevel::ReadOnly);
    set_manager_read_only(&rig, true, "steer-on").await;
    steer(&rig, &chat, "steer after on");
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("steer after on")), "the second steer's new turn").await;
    settle(&rig, &chat).await;
    assert_eq!(follow_up_run(&rig, "steer after on").sandbox, SandboxLevel::ReadOnly);
    rig.core.shutdown().await;
}

/// A Manager chat with no stored config gets one stamped from its first run.
/// The stamp holds what the sender asked for, not the read-only restriction
/// applied on top of it, or turning the setting off would never loosen it.
#[tokio::test(flavor = "multi_thread")]
async fn a_config_less_manager_stores_the_requested_sandbox_not_the_restriction() {
    let rig = rig().await;
    mark_project(&rig).await;
    let chat = "config-less-manager";
    rig.core.workspace.create_chat(chat, Some(SPACE), None, None, None).unwrap();
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "assignChatToWorkItem", "chatId": chat,
                    "workItemId": rig.item, "operationId": "config-less-assign" }),
        )
        .await
        .unwrap();
    rig.core.workspace.adopt_standing_role(mast_proto::StandingRoleKind::Manager, &rig.item, chat, &[]).unwrap();
    assert!(rig.core.workspace.chat_config(chat).is_none(), "the chat starts with no config");

    let cwd = rig.repo.to_string_lossy().into_owned();
    queue_run(&rig, chat, "first run", &cwd);
    wait_for(|| rig.core.workspace.chat_config(chat).is_some(), "the stamped config").await;
    // The config is stamped before the run starts: wait for its turn, or
    // `settle` can return while nothing is in flight yet.
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("first run")), "the first run").await;
    settle(&rig, chat).await;
    assert_eq!(follow_up_run(&rig, "first run").sandbox, SandboxLevel::ReadOnly, "the run itself is restricted");
    assert_eq!(
        rig.core.workspace.chat_config(chat).unwrap().sandbox,
        SandboxLevel::WorkspaceWrite,
        "the stored config keeps what was asked for"
    );

    // A run that died read-only, then off: the rebuilt run (a steer) is not
    // stuck with that run's sandbox.
    crash_turn(&rig, chat, "[crash] while on").await;
    assert_eq!(follow_up_run(&rig, "[crash] while on").sandbox, SandboxLevel::ReadOnly);
    set_manager_read_only(&rig, false, "config-less-off").await;
    steer(&rig, chat, "steer after off");
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("steer after off")), "the steer's new turn").await;
    settle(&rig, chat).await;
    assert_ne!(follow_up_run(&rig, "steer after off").sandbox, SandboxLevel::ReadOnly);
    rig.core.shutdown().await;
}

/// Sandboxes of every run of `prompt`, once at least `at_least` have started
/// and the automatic retries of a failing start have stopped.
async fn runs_once_quiet(rig: &Rig, chat: &str, prompt: &str, at_least: usize) -> Vec<SandboxLevel> {
    let mut stable = 0;
    let mut seen = 0;
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(400)).await;
        let now = sandboxes_of(rig, prompt).len();
        stable = if now == seen { stable + 1 } else { 0 };
        seen = now;
        if seen >= at_least && stable >= 2 && !rig.core.sessions.turn_in_flight(chat) {
            return sandboxes_of(rig, prompt);
        }
    }
    panic!("the runs of {prompt:?} never settled: {:?}", sandboxes_of(rig, prompt));
}

/// Retry the chat's latest errored turn by hand and wait for it to fail again
/// (the prompt fails before its session starts); the sandboxes of the runs
/// that retry started, the first being the manual retry's own.
async fn retry_to_failure(rig: &Rig, chat: &str) -> Vec<SandboxLevel> {
    let before = sandboxes_of(rig, "retry me").len();
    let error = error_entry_ids(rig, chat).pop().expect("an errored turn to retry");
    assert!(rig.core.sessions.retry_errored_turn(chat, &error).await.unwrap());
    runs_once_quiet(rig, chat, "retry me", before + 1).await.split_off(before)
}

fn all_are(sandboxes: &[SandboxLevel], read_only: bool) -> bool {
    !sandboxes.is_empty() && sandboxes.iter().all(|sandbox| (*sandbox == SandboxLevel::ReadOnly) == read_only)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retried_manager_turn_follows_the_setting_when_it_runs_and_after_a_restart() {
    let rig = rig().await;
    let chat = settled_manager(&rig).await;
    // Kill the child so the next turn starts a session, which is where the mock fails.
    crash_turn(&rig, &chat, "[crash] before the failure").await;
    let cwd = rig.repo.to_string_lossy().into_owned();
    queue_run(&rig, &chat, "[fail-before-start] retry me", &cwd);
    // A failing start is also retried automatically; those runs are read-only too.
    let first = runs_once_quiet(&rig, &chat, "retry me", 1).await;
    assert!(all_are(&first, true), "{first:?}");

    // Turned off between the failure and the retry: the retry runs with the chat's own sandbox.
    set_manager_read_only(&rig, false, "retry-off").await;
    let retried = retry_to_failure(&rig, &chat).await;
    assert!(all_are(&retried, false), "{retried:?}");
    // Turned on again: the next retry is restricted.
    set_manager_read_only(&rig, true, "retry-on").await;
    let retried = retry_to_failure(&rig, &chat).await;
    assert!(all_are(&retried, true), "{retried:?}");

    // A restart leaves no last request to reuse: the retry is built from the
    // chat's row, and follows the setting in both directions.
    set_manager_read_only(&rig, false, "retry-off-2").await;
    let rig = restarted(rig).await;
    let retried = retry_to_failure(&rig, &chat).await;
    assert!(all_are(&retried, false), "{retried:?}");
    set_manager_read_only(&rig, true, "retry-on-2").await;
    let retried = retry_to_failure(&rig, &chat).await;
    assert!(all_are(&retried, true), "{retried:?}");
    rig.core.shutdown().await;
}

/// The engine re-opened over the same data, with a fresh RPC client.
async fn restarted(rig: Rig) -> Rig {
    let Rig { _tmp, core, mock, client: _, root, repo, item } = rig;
    core.shutdown().await;
    // The data directory's lock goes with the core.
    drop(core);
    let harnesses = HarnessRegistry::new();
    harnesses.register(Arc::new(mock.clone()));
    let core = EngineCore::assemble(&root.join("data"), Arc::new(harnesses), HarnessId::Mock, None)
        .expect("engine core re-assembles");
    let client = mast_rpc::memory_client(core.rpc_service());
    Rig { _tmp, core, mock, client, root, repo, item }
}

/// A Required Action answer queued at a Manager that then handed off: the row
/// is still at the source (its forward is held, as when the host stopped before
/// reaching it). A retry through the idle path follows the chain to the
/// successor, finds that row under the delivery's message id and answers
/// "queued" without a second turn, a second command or a second copy at the
/// successor, even though the retry's text differs from the held row's.
#[tokio::test(flavor = "multi_thread")]
async fn answer_delivery_finds_a_row_held_at_the_source_before_a_handoff() {
    let rig = rig().await;
    let (source, successor) = handed_off_manager(&rig, "held-source").await;
    rig.core.sessions.agent_tokens().manager_status()
        .set_test_hook(Some(Arc::new(|event, _| event == "handoff_queue_forward")));
    let message_id = derive_id("op-held-source-answer", roles::MESSAGE);
    rig.core.doc_host.open(&source).unwrap().doc()
        .push_queued(&left_behind(&message_id, "Re: the answer")).unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(queue_ids(&rig.core, &source), vec![message_id.clone()], "the row waits at the source");

    for text in ["Re: the answer", "Re: the answer (the request was edited)"] {
        let reply = continue_chat(&rig, &source, "op-held-source-answer", text).await.unwrap();
        assert_eq!(reply["state"], "queued", "{reply}");
        assert_eq!(reply["chatId"], source, "the held row is at the source");
        assert_eq!(reply["messageId"], message_id);
    }
    assert_eq!(queue_ids(&rig.core, &source), vec![message_id.clone()], "no second row at the source");
    assert!(queue_ids(&rig.core, &successor).is_empty(), "no copy queued at the successor");
    for chat in [&source, &successor] {
        assert!(
            commands(&rig, chat).iter().all(|command| !format!("{:?}", command.payload).contains(&message_id)),
            "no command was written for the held row at {chat}"
        );
    }
    assert_eq!(entries_with(&rig.core, &successor, &message_id), 0);
    assert_eq!(mock_turns_with(&rig.mock, "Re: the answer"), 0, "no turn ran for the held answer");
    rig.core.shutdown().await;
}

fn peer_report(parent: &str) -> mast_proto::peer_link::PeerReportItem {
    mast_proto::peer_link::PeerReportItem {
        id: "peer-report-1".into(),
        chat_id: "remote-worker".into(),
        title: Some("Remote build".into()),
        parent_chat_id: parent.into(),
        text: "built on the peer".into(),
        created_at_ms: 1,
        lead_item_id: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_report_for_an_archived_parent_goes_to_the_items_manager() {
    let rig = rig().await;
    let manager = settled_manager(&rig).await;
    let parent = launch(&rig, &params(&rig, "peer-parent", "Do the work")).await.unwrap().chat_id;
    settle(&rig, &parent).await;
    rig.core.workspace.set_chat_archived(&parent, true).unwrap();
    let outcome = rig.core.orchestrator_wakes.report_from_peer("fedora", &peer_report(&parent)).await;
    assert_eq!(outcome, Ok(mast_engine::orchestrator_wakes::PeerReportOutcome::Queued), "an archived parent is not retried forever");
    assert_eq!(rig.core.orchestrator_wakes.status(&manager).held.len(), 1, "the Manager holds the report");
    assert!(rig.core.orchestrator_wakes.status(&parent).held.is_empty(), "the archived parent holds nothing");
    rig.core.orchestrator_wakes.deliver_now(&manager).await;
    wait_for(
        || rig.mock.turns().iter().any(|turn| turn.prompt.contains("built on the peer") && turn.prompt.contains(&format!("Its parent chat {parent} is archived, so it came to you as the Manager"))),
        "the report reaching the Manager with the archived parent named",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_report_for_an_archived_parent_with_no_manager_is_dropped() {
    let rig = rig().await;
    let parent = launch(&rig, &params(&rig, "peer-orphan", "Do the work")).await.unwrap().chat_id;
    settle(&rig, &parent).await;
    rig.core.workspace.set_chat_archived(&parent, true).unwrap();
    let outcome = rig.core.orchestrator_wakes.report_from_peer("fedora", &peer_report(&parent)).await;
    assert!(matches!(outcome, Ok(mast_engine::orchestrator_wakes::PeerReportOutcome::Dropped(_))), "got {outcome:?}");
}

/// The first-prompt channel the Pi, Grok, Devin, Hermes and opencode adapters
/// declare (`InstructionChannel::FirstTurnPrompt`, the planned
/// `ManagedPromptHeader`): a work-item launch through the normal
/// `create_chat_for_work_item` entrypoint delivers the pinned revision on the
/// new session's first turn, under the `FreshSession` replace strategy.
#[tokio::test(flavor = "multi_thread")]
async fn a_first_turn_channel_launch_delivers_the_pinned_revision_on_its_fresh_session() {
    let rig = rig_with(
        InstructionMockHarness::new(mast_harness::InstructionSupport::Supported {
            channel: mast_harness::InstructionChannel::FirstTurnPrompt,
            replace_strategy: mast_harness::InstructionReplaceStrategy::FreshSession,
            max_bytes: 256 * 1024,
        }),
        true,
    )
    .await;
    let p = params(&rig, "op-first-turn", "first turn launch");
    let reply = launch(&rig, &p).await.expect("launch");
    wait_for(
        || turns_with(&rig, "first turn launch").len() == 1,
        "the first turn",
    )
    .await;
    let turns = turns_with(&rig, "first turn launch");
    assert_eq!(turns[0].revision_id.as_deref(), reply.revision_id.as_deref());
    assert!(turns[0].envelope_sha256.is_some(), "the envelope rode the first turn");
    settle(&rig, &reply.chat_id).await;
}

// ── W3-T3: path leases, WorkspaceWrite-only worktrees, DirectSingleAgent ──

/// A Space with worker worktrees on, a parent chat, and a repo whose default
/// branch resolves for `git worktree add`.
async fn lease_rig() -> Rig {
    let rig = rig().await;
    rig.client.call(methods::MUTATE, json!({"op":"createChat", "chatId":"parent",
        "spaceId":SPACE, "deviceId":DEVICE})).await.unwrap();
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({"op":"setWorkerAutomation",
        "spaceId":SPACE, "workerWorktrees":true, "operationId":"enable-worker-worktrees"})).await.unwrap();
    git(&rig.repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(&rig.repo, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
    rig
}

/// A new item with a task spec: `role`, `complexity`, `owned` paths.
async fn spec_item(rig: &Rig, title: &str, role: &str, complexity: &str, owned: &[&str], hot: bool) -> String {
    let created = rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({"op":"createWorkItem", "spaceId":SPACE,
        "title":title, "operationId":format!("create-{title}")})).await.unwrap();
    let id = created["workItemId"].as_str().unwrap().to_owned();
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({"op":"updateWorkItem", "workItemId":id,
        "changes":{"taskSpec":{"taskClass":{"role":role, "complexity":complexity}, "ownedPaths":owned,
            "touchesHotPaths":hot}},
        "operationId":format!("spec-{title}")})).await.unwrap();
    id
}

async fn launch_worker(rig: &Rig, item: &str, op: &str) -> Result<CreateChatForWorkItemReply, WorkOutlineError> {
    let mut p = params(rig, op, "go");
    p.work_item_id = item.into();
    p.parent_chat_id = Some("parent".into());
    launch(rig, &p).await
}

fn worktree_count(rig: &Rig) -> usize {
    git(&rig.repo, &["worktree", "list", "--porcelain"]).lines().filter(|l| l.starts_with("worktree ")).count()
}

#[tokio::test(flavor = "multi_thread")]
async fn four_disjoint_workers_run_on_work_branches_and_a_fifth_waits() {
    let rig = lease_rig().await;
    let mut chats = Vec::new();
    for n in 0..4 {
        let item = spec_item(&rig, &format!("Disjoint {n}"), "implementer", "standard", &[&format!("crates/c{n}/**")], false).await;
        let reply = launch_worker(&rig, &item, &format!("disjoint-{n}")).await.unwrap();
        let path = rig.repo.join(format!(".worktrees/workspace/disjoint-{n}"));
        let chat = rig.core.workspace.chat(&reply.chat_id).unwrap().unwrap();
        assert_eq!(chat.cwd.as_deref(), Some(&*path.to_string_lossy()));
        assert_eq!(git(&path, &["branch", "--show-current"]), format!("work/disjoint-{n}"));
        assert_eq!(chat.branch.as_deref(), Some(&*format!("work/disjoint-{n}")));
        chats.push(reply.chat_id);
    }
    let fifth = spec_item(&rig, "Disjoint 4", "implementer", "standard", &["crates/c4/**"], false).await;
    let wait = launch_worker(&rig, &fifth, "disjoint-4").await.unwrap_err();
    assert!(wait.message.contains("Path lease: queued behind") && wait.message.contains("workers already hold leases"), "{}", wait.message);
    assert_eq!(worktree_count(&rig), 5, "the refused launch created no worktree");
    // A finished (archived) holder frees its place.
    rig.core.workspace.set_chat_archived(&chats[0], true).unwrap();
    launch_worker(&rig, &fifth, "disjoint-4").await.unwrap();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_and_second_hot_path_launches_queue_behind_the_holder() {
    let rig = lease_rig().await;
    let holder = spec_item(&rig, "Holder", "implementer", "standard", &["crates/engine/src/{a.rs,b.rs}", "Cargo.lock"], false).await;
    launch_worker(&rig, &holder, "holder").await.unwrap();
    let overlap = spec_item(&rig, "Overlap", "implementer", "standard", &["crates/engine/src/b.rs"], false).await;
    let refused = launch_worker(&rig, &overlap, "overlap").await.unwrap_err();
    assert!(refused.message.contains("queued behind") && refused.message.contains("overlaps `crates/engine/src/{a.rs,b.rs}`"), "{}", refused.message);
    let hot = spec_item(&rig, "Hot", "implementer", "standard", &["crates/proto/src/lib.rs"], false).await;
    let refused = launch_worker(&rig, &hot, "hot").await.unwrap_err();
    assert!(refused.message.contains("only one worker at a time may own hot path"), "{}", refused.message);
    let disjoint = spec_item(&rig, "Cold", "implementer", "standard", &["docs/guide/x.md"], false).await;
    launch_worker(&rig, &disjoint, "cold").await.unwrap();
    assert_eq!(worktree_count(&rig), 3, "only the holder and the disjoint worker got worktrees");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn read_only_and_non_implementation_launches_create_no_worktree() {
    let rig = lease_rig().await;
    // A ReadOnly chat on an implementation item.
    let item = spec_item(&rig, "Read only", "implementer", "standard", &["docs/a.md"], false).await;
    let mut read_only = params(&rig, "read-only", "look");
    read_only.work_item_id = item.clone();
    read_only.parent_chat_id = Some("parent".into());
    read_only.config.as_mut().unwrap().sandbox = SandboxLevel::ReadOnly;
    let reply = launch(&rig, &read_only).await.unwrap();
    assert_eq!(rig.core.workspace.chat(&reply.chat_id).unwrap().unwrap().cwd.as_deref(), Some(&*rig.repo.to_string_lossy()));
    // WorkspaceWrite chats whose task is a review, a lead integration or a spec audit.
    for (n, role) in ["reviewer", "lead_integrator", "spec_auditor"].into_iter().enumerate() {
        let item = spec_item(&rig, &format!("Role {n}"), role, "standard", &[&format!("docs/r{n}.md")], false).await;
        let reply = launch_worker(&rig, &item, &format!("role-{n}")).await.unwrap();
        assert_eq!(rig.core.workspace.chat(&reply.chat_id).unwrap().unwrap().cwd.as_deref(), Some(&*rig.repo.to_string_lossy()), "{role}");
    }
    assert_eq!(worktree_count(&rig), 1, "no launch created a worktree");
    assert!(!rig.repo.join(".worktrees").exists());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_trivial_task_launches_directly_with_a_pre_bound_worktree() {
    let rig = lease_rig().await;
    let item = spec_item(&rig, "Typo fix", "doc_writer", "trivial", &["docs/a.md", "docs/b.md"], false).await;
    let reply = launch_worker(&rig, &item, "trivial").await.unwrap();
    let path = rig.repo.join(".worktrees/workspace/typo-fix");
    assert_eq!(rig.core.workspace.chat(&reply.chat_id).unwrap().unwrap().cwd.as_deref(), Some(&*path.to_string_lossy()));
    assert_eq!(git(&path, &["branch", "--show-current"]), "work/typo-fix");
    // A retry of the same launch is the same chat and does not create a second worktree.
    assert_eq!(launch_worker(&rig, &item, "trivial").await.unwrap().chat_id, reply.chat_id);
    assert_eq!(worktree_count(&rig), 2);
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// Lead tier: Manager -> Lead -> Worker (W5-T1 stage A)
// ---------------------------------------------------------------------------

use mast_proto::StandingRoleKind::Lead;

/// A project with a running Manager chat.
async fn lead_rig() -> (Rig, String) {
    let rig = rig().await;
    mark_project(&rig).await;
    let manager = launch(&rig, &manager_params(&rig, "lead-manager", "Manage")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(manager.as_str()), "Manager role").await;
    settle(&rig, &manager).await;
    (rig, manager)
}

/// An item under `parent` (the project when `None`) with a task spec.
async fn lead_item(rig: &Rig, title: &str, parent: Option<&str>, spec: Value) -> String {
    let op = format!("lead-item-{title}");
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "createWorkItem", "spaceId": SPACE, "parentWorkItemId": parent.unwrap_or(&rig.item),
                    "title": title, "operationId": op }),
        )
        .await
        .unwrap();
    let id = derive_id(&op, roles::ITEM);
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "updateWorkItem", "workItemId": id, "changes": { "taskSpec": spec },
                    "operationId": format!("lead-spec-{title}") }),
        )
        .await
        .unwrap();
    id
}

async fn start_lead(rig: &Rig, item: &str, op: &str, parent: Option<&str>) -> Result<String, WorkOutlineError> {
    let mut p = params(rig, op, "Lead this slice");
    p.work_item_id = item.into();
    p.parent_chat_id = parent.map(str::to_owned);
    p.standing_role = Some(Lead);
    let chat = launch(rig, &p).await?.chat_id;
    wait_for(|| rig.core.workspace.standing_role_chat(Lead, item).as_deref() == Some(chat.as_str()), "Lead role").await;
    Ok(chat)
}

async fn start_worker(rig: &Rig, item: &str, op: &str, parent: &str) -> Result<String, WorkOutlineError> {
    let mut p = params(rig, op, "Do the leaf work");
    p.work_item_id = item.into();
    p.parent_chat_id = Some(parent.into());
    Ok(launch(rig, &p).await?.chat_id)
}

/// Item orchestration is an explicit grant, the Coordinator item role: a
/// worker on an item that merely has child items keeps the Worker catalog and
/// can neither run those items' chats nor grant itself the role, while the
/// Coordinator a Manager starts on the item lists its subtree and starts chats
/// for its descendants, never for an item outside it.
#[tokio::test(flavor = "multi_thread")]
async fn item_orchestration_needs_the_coordinator_role_a_manager_grants() {
    use mast_proto::agent_tools::{AUTHENTICATE_METHOD, TOOL_CALL_METHOD};

    let (rig, manager) = lead_rig().await;
    // A worker's item: an implementer spec that wants a report.
    let item = lead_item(&rig, "Bugs", None, json!({ "requiredReport": true, "ownedPaths": ["crates/bugs/**"] })).await;
    let bug = lead_item(&rig, "A bug", Some(&item), json!({ "ownedPaths": ["crates/bugs/a/**"] })).await;
    let elsewhere = lead_item(&rig, "Elsewhere", None, json!({ "ownedPaths": ["crates/else/**"] })).await;
    let tokens = rig.core.sessions.agent_tokens();
    let call = |token: String, tool: &'static str, arguments: Value| {
        let client = &rig.client;
        async move { client.call(TOOL_CALL_METHOD, json!({ "token": token, "tool": tool, "arguments": arguments })).await }
    };
    let role_of = |token: String| {
        let client = &rig.client;
        async move { client.call(AUTHENTICATE_METHOD, json!({ "token": token })).await.unwrap()["catalogRole"].clone() }
    };
    let launch_args = |key: &str, item: &str, standing: Option<&str>| {
        let mut args = json!({
            "idempotencyKey": key, "workItemId": item, "prompt": "go",
            "config": { "harness": "mock", "model": null, "reasoning": null,
                        "modelOptions": {}, "sandbox": "workspace-write", "autoApprove": false },
        });
        if let Some(role) = standing {
            args["standingRole"] = json!(role);
        }
        args
    };

    // Ungranted: a worker on the item with a child item.
    let worker = start_worker(&rig, &item, "bugs-worker", &manager).await.unwrap();
    rig.core.workspace.set_chat_launch_role_if_absent(&worker, mast_proto::LaunchRole::Worker).unwrap();
    let worker_token = tokens.mint(&worker, "bugs-worker-run", SPACE, &rig.core.device_id);
    assert_eq!(role_of(worker_token.token().to_owned()).await, "worker");
    let refused = call(worker_token.token().to_owned(), "work_outline_read_subtree", json!({})).await.unwrap_err();
    assert!(refused.to_string().contains("not available to this role"), "{refused}");
    let refused = call(worker_token.token().to_owned(), "chat_launch_child_for_item", launch_args("w-bug", &bug, None))
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("not available to this role"), "{refused}");
    // Nor can it grant the role, to itself or a new chat.
    let refused = call(worker_token.token().to_owned(), "chat_launch_child_for_item", launch_args("w-coord", &item, Some("coordinator")))
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("not available to this role"), "{refused}");
    assert!(rig.core.workspace.standing_role_chat(Coordinator, &item).is_none());

    // Granted: the Manager starts the item's Coordinator.
    let manager_token = tokens.mint(&manager, "manager-run", SPACE, &rig.core.device_id);
    let started = call(manager_token.token().to_owned(), "chat_launch_child_for_item", launch_args("m-coord", &item, Some("coordinator")))
        .await
        .unwrap();
    let coordinator = started["chatId"].as_str().unwrap().to_owned();
    wait_for(|| rig.core.workspace.standing_role_chat(Coordinator, &item).as_deref() == Some(coordinator.as_str()), "Coordinator role").await;
    let token = tokens.mint(&coordinator, "coordinator-run", SPACE, &rig.core.device_id);
    assert_eq!(role_of(token.token().to_owned()).await, "coordinator");
    let subtree = call(token.token().to_owned(), "work_outline_read_subtree", json!({})).await.unwrap();
    assert!(subtree.to_string().contains(&bug), "{subtree}");
    call(token.token().to_owned(), "list_friction", json!({})).await.unwrap();
    let launched = call(token.token().to_owned(), "chat_launch_child_for_item", launch_args("c-bug", &bug, None)).await.unwrap();
    let bug_worker = launched["chatId"].as_str().unwrap();
    assert_eq!(rig.core.workspace.chat(bug_worker).unwrap().unwrap().parent_chat_id.as_deref(), Some(coordinator.as_str()));
    // Reach stays inside its own item subtree.
    let chats_before = rig.core.workspace.read_chats().unwrap().len();
    let refused = call(token.token().to_owned(), "chat_launch_child_for_item", launch_args("c-else", &elsewhere, None))
        .await
        .unwrap_err();
    // Refused by the item scope or, first, by the subtree's path lease.
    let refused = refused.to_string();
    assert!(
        refused.contains("their own work item, its descendants") || refused.contains("outside the Lead's subtree lease"),
        "{refused}"
    );
    assert_eq!(rig.core.workspace.read_chats().unwrap().len(), chats_before, "no chat starts outside it");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn lead_launch_is_read_only_under_the_manager_and_refused_elsewhere() {
    let (rig, manager) = lead_rig().await;
    let item = lead_item(&rig, "Slice A", None, json!({ "ownedPaths": ["crates/a/**"] })).await;
    // Not under the Manager: no parent, or a non-Manager parent.
    for parent in [None, Some("nobody")] {
        let refused = start_lead(&rig, &item, "lead-no-manager", parent).await.unwrap_err();
        assert!(refused.message.contains("must be started by the project's Manager"), "{}", refused.message);
    }
    let lead = start_lead(&rig, &item, "lead-a", Some(&manager)).await.unwrap();
    let chat = rig.core.workspace.chat(&lead).unwrap().unwrap();
    assert_eq!(chat.config.as_ref().unwrap().sandbox, SandboxLevel::WorkspaceWrite, "the stored config is the cap for its Workers");
    wait_for(|| rig.mock.turns().iter().any(|t| t.prompt.contains("Lead this slice")), "the Lead's first turn").await;
    assert_eq!(follow_up_run(&rig, "Lead this slice").sandbox, SandboxLevel::ReadOnly, "a Lead's own run never writes");
    assert_eq!(chat.parent_chat_id.as_deref(), Some(manager.as_str()));
    // A Worker the Lead owns keeps its own write access.
    let leaf = lead_item(&rig, "Leaf A", Some(&item), json!({ "ownedPaths": ["crates/a/x.rs"] })).await;
    start_worker(&rig, &leaf, "leaf-a", &lead).await.unwrap();
    wait_for(|| rig.mock.turns().iter().any(|t| t.prompt.contains("Do the leaf work")), "the Worker's first turn").await;
    assert_eq!(follow_up_run(&rig, "Do the leaf work").sandbox, SandboxLevel::WorkspaceWrite, "a Lead's Worker can edit and run commands");
    // A project is not a Lead's slice.
    let project = start_lead(&rig, &rig.item.clone(), "lead-project", Some(&manager)).await.unwrap_err();
    assert!(project.message.contains("takes a work item inside a project"), "{}", project.message);
    // A Lead may start a sub-role inside its own item, never outside it.
    let nested = lead_item(&rig, "Nested", Some(&item), json!({})).await;
    start_lead(&rig, &nested, "lead-nested", Some(&lead)).await.unwrap();
    let outside = lead_item(&rig, "Outside", None, json!({})).await;
    let refused = start_lead(&rig, &outside, "lead-outside", Some(&lead)).await.unwrap_err();
    assert!(refused.message.contains("must be inside its parent role's item"), "{}", refused.message);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_project_takes_a_coordinator_only_in_coordinator_mode() {
    let rig = rig().await;
    mark_project(&rig).await;
    // Off and Manager both refuse a Coordinator on the project.
    for (op, mode) in [("off", json!({"kind": "off"})), ("manager", json!({"kind": "manager", "delegate": false}))] {
        set_coordination(&rig, &format!("coordination-{op}"), mode).await.unwrap();
        let refused = start_role(&rig, Coordinator, &rig.item, &format!("coordinator-while-{op}"), None).await.unwrap_err();
        assert!(refused.message.contains("only when its coordination is Coordinator"), "{op}: {}", refused.message);
        assert!(rig.core.workspace.standing_role_chat(mast_proto::StandingRoleKind::Coordinator, &rig.item).is_none());
    }
    set_coordination(&rig, "coordination-coordinator", json!({"kind": "coordinator"})).await.unwrap();
    // The project's Coordinator is its top role: it reports to no other role.
    let parented = start_role(&rig, Coordinator, &rig.item, "coordinator-with-parent", Some("someone")).await.unwrap_err();
    assert!(parented.message.contains("reports to no other role"), "{}", parented.message);
    let chat = start_role(&rig, Coordinator, &rig.item, "coordinator-start", None).await.unwrap();
    assert!(rig.core.workspace.chat(&chat).unwrap().unwrap().parent_chat_id.is_none());
    // A Manager stays refused, and the mode cannot change under the Coordinator.
    assert!(launch(&rig, &manager_params(&rig, "manager-under-coordinator", "start")).await.is_err());
    let switch = set_coordination(&rig, "coordination-back-to-off", json!({"kind": "off"})).await.unwrap_err();
    assert!(switch.to_string().contains("Coordinator must end"), "{switch}");
    // A second start finds the role already held.
    assert!(start_role(&rig, Coordinator, &rig.item, "coordinator-second", None).await.is_err());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_project_has_at_most_four_leads_and_a_released_slot_is_reusable() {
    let (rig, manager) = lead_rig().await;
    let mut leads = Vec::new();
    for n in 0..4 {
        let item = lead_item(&rig, &format!("Slice {n}"), None, json!({ "ownedPaths": [format!("crates/s{n}/**")] })).await;
        leads.push(start_lead(&rig, &item, &format!("lead-{n}"), Some(&manager)).await.unwrap());
    }
    let fifth = lead_item(&rig, "Slice 4", None, json!({ "ownedPaths": ["crates/s4/**"] })).await;
    let refused = start_lead(&rig, &fifth, "lead-4", Some(&manager)).await.unwrap_err();
    assert!(refused.message.contains("already has 4 Leads"), "{}", refused.message);
    rig.core.workspace.set_chat_archived(&leads[0], true).unwrap();
    start_lead(&rig, &fifth, "lead-4", Some(&manager)).await.unwrap();
    rig.core.shutdown().await;
}

/// "Use an existing chat" for a project's own Coordinator follows the same
/// mode rule as a start: accepted only in Coordinator mode, with no parent;
/// refused in Off and Manager modes, leaving the slot and the chat as they were.
#[tokio::test(flavor = "multi_thread")]
async fn an_existing_chat_becomes_a_projects_coordinator_only_in_coordinator_mode() {
    let rig = rig().await;
    mark_project(&rig).await;
    let chat = ordinary_chat(&rig, "adopt-top-ordinary").await;
    for (op, mode) in [("off", json!({"kind": "off"})), ("manager", json!({"kind": "manager", "delegate": false}))] {
        set_coordination(&rig, &format!("adopt-top-coordination-{op}"), mode).await.unwrap();
        let refused = adopt_item_role(&rig, &rig.item.clone(), &chat, "coordinator", &format!("adopt-top-{op}")).await.unwrap_err();
        assert!(refused.to_string().contains("Coordinator"), "{op}: {refused}");
        assert!(rig.core.workspace.standing_role_chat(Coordinator, &rig.item).is_none(), "{op}");
        assert!(rig.core.workspace.chat(&chat).unwrap().unwrap().parent_chat_id.is_none(), "{op}");
    }
    set_coordination(&rig, "adopt-top-coordination-coordinator", json!({"kind": "coordinator"})).await.unwrap();
    let reply = adopt_item_role(&rig, &rig.item.clone(), &chat, "coordinator", "adopt-top-coordinator").await.unwrap();
    assert_eq!(reply["replayed"], false);
    assert_eq!(rig.core.workspace.standing_role_chat(Coordinator, &rig.item).as_deref(), Some(chat.as_str()));
    assert!(rig.core.workspace.chat(&chat).unwrap().unwrap().parent_chat_id.is_none(), "the project's Coordinator reports to no role");
    rig.core.shutdown().await;
}

async fn adopt_item_role(rig: &Rig, item: &str, chat: &str, role: &str, op: &str) -> Result<Value, mast_rpc::RpcError> {
    rig.client
        .call(
            methods::ADOPT_MANAGER_CHAT,
            json!({ "projectItemId": item, "chatId": chat, "operationId": op, "role": role }),
        )
        .await
}

/// A plain top-level chat in the project, to be adopted.
async fn ordinary_chat(rig: &Rig, op: &str) -> String {
    let chat = launch(rig, &params(rig, op, "An ordinary chat")).await.unwrap().chat_id;
    settle(rig, &chat).await;
    chat
}

/// "Use an existing chat" for an item role runs a launch's checks: the chat
/// takes the slot under the nearest Manager, a retry replays, and the
/// project, a second role on the item, a chat already in a role and the
/// project's Lead cap are each refused, leaving the slot as it was.
#[tokio::test(flavor = "multi_thread")]
async fn an_existing_chat_fills_an_item_role_with_the_launch_checks() {
    let (rig, manager) = lead_rig().await;
    let item = lead_item(&rig, "Adopted slice", None, json!({ "ownedPaths": ["crates/adopted/**"] })).await;
    let chat = ordinary_chat(&rig, "adopt-ordinary").await;
    // Refused: the project is not an item role's slot.
    let project = adopt_item_role(&rig, &rig.item.clone(), &chat, "lead", "adopt-project").await.unwrap_err();
    assert!(project.to_string().contains("takes a work item inside a project"), "{project}");
    // Accepted: the chat holds the Lead and now reports to the Manager.
    let reply = adopt_item_role(&rig, &item, &chat, "lead", "adopt-lead").await.unwrap();
    assert_eq!(reply["replayed"], false);
    assert_eq!(rig.core.workspace.standing_role_chat(Lead, &item).as_deref(), Some(chat.as_str()));
    assert_eq!(rig.core.workspace.chat(&chat).unwrap().unwrap().parent_chat_id.as_deref(), Some(manager.as_str()));
    assert_eq!(adopt_item_role(&rig, &item, &chat, "lead", "adopt-lead").await.unwrap()["replayed"], true);
    // Refused: a second role on the same item, and a chat that holds a role.
    let second = ordinary_chat(&rig, "adopt-second").await;
    let taken = adopt_item_role(&rig, &item, &second, "coordinator", "adopt-second-role").await.unwrap_err();
    assert!(taken.to_string().contains("already has a Lead or Coordinator"), "{taken}");
    let other = lead_item(&rig, "Other slice", None, json!({ "ownedPaths": ["crates/other/**"] })).await;
    let held = adopt_item_role(&rig, &other, &chat, "coordinator", "adopt-held").await.unwrap_err();
    assert!(held.to_string().contains("only an ordinary chat"), "{held}");
    // Refused at the cap: three more Leads fill the project's four.
    for n in 0..3 {
        let slice = lead_item(&rig, &format!("Cap slice {n}"), None, json!({ "ownedPaths": [format!("crates/cap{n}/**")] })).await;
        start_lead(&rig, &slice, &format!("adopt-cap-{n}"), Some(&manager)).await.unwrap();
    }
    let capped = adopt_item_role(&rig, &other, &second, "coordinator", "adopt-capped").await.unwrap_err();
    assert!(capped.to_string().contains("already has 4 Leads"), "{capped}");
    assert!(rig.core.workspace.standing_role_chat(Coordinator, &other).is_none());
    assert!(rig.core.workspace.chat(&second).unwrap().unwrap().parent_chat_id.is_none(), "a refusal moves nothing");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn leads_hold_disjoint_subtree_leases_and_carved_budgets() {
    let (rig, manager) = lead_rig().await;
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "updateWorkItem", "workItemId": rig.item,
                    "changes": { "taskSpec": { "itemBudget": { "maxTokens": 1000 } } }, "operationId": "project-budget" }),
        )
        .await
        .unwrap();
    let a = lead_item(&rig, "Budget A", None, json!({ "ownedPaths": ["crates/engine/**"], "itemBudget": { "maxTokens": 600 } })).await;
    start_lead(&rig, &a, "budget-a", Some(&manager)).await.unwrap();
    let over = lead_item(&rig, "Budget B", None, json!({ "ownedPaths": ["crates/ui/**"], "itemBudget": { "maxTokens": 401 } })).await;
    let refused = start_lead(&rig, &over, "budget-b", Some(&manager)).await.unwrap_err();
    assert!(refused.message.contains("token budget of 401 exceeds the 400 left"), "{}", refused.message);
    let overlap = lead_item(&rig, "Overlap", None, json!({ "ownedPaths": ["crates/engine/src"], "itemBudget": { "maxTokens": 100 } })).await;
    let refused = start_lead(&rig, &overlap, "overlap", Some(&manager)).await.unwrap_err();
    assert!(refused.message.contains("Lead subtree lease") && refused.message.contains("overlaps"), "{}", refused.message);
    let fits = lead_item(&rig, "Fits", None, json!({ "ownedPaths": ["crates/ui/**"], "itemBudget": { "maxTokens": 400 } })).await;
    start_lead(&rig, &fits, "fits", Some(&manager)).await.unwrap();
    rig.core.shutdown().await;
}

// A dispatched reviewer (launched as a Reviewer, with no standing role) is
// not admitted against the Lead's Worker slots, so it does not take one.
#[tokio::test(flavor = "multi_thread")]
async fn a_dispatched_reviewer_under_a_lead_takes_no_worker_slot() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    for n in 0..5 {
        let item = lead_item(&rig, &format!("Leaf {n}"), Some(&slice), json!({})).await;
        start_worker(&rig, &item, &format!("leaf-{n}"), &lead).await.unwrap();
    }
    let reviewer = "dispatched-reviewer";
    rig.core.workspace.create_chat_with_parent(reviewer, Some(SPACE), Some(DEVICE), None, None, Some(lead.clone())).unwrap();
    assert!(rig.core.workspace.set_chat_launch_role_if_absent(reviewer, mast_proto::LaunchRole::Reviewer).unwrap());
    let sixth = lead_item(&rig, "Leaf 5", Some(&slice), json!({})).await;
    start_worker(&rig, &sixth, "leaf-5", &lead).await.expect("the reviewer leaves the sixth slot free");
    let seventh = lead_item(&rig, "Leaf 6", Some(&slice), json!({})).await;
    let refused = start_worker(&rig, &seventh, "leaf-6", &lead).await.unwrap_err();
    assert!(refused.message.contains("already has 6 Workers"), "{}", refused.message);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lead_runs_six_workers_and_depth_three_is_refused() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    let mut workers = Vec::new();
    for n in 0..6 {
        let item = lead_item(&rig, &format!("Leaf {n}"), Some(&slice), json!({})).await;
        workers.push(start_worker(&rig, &item, &format!("leaf-{n}"), &lead).await.unwrap());
    }
    let seventh = lead_item(&rig, "Leaf 6", Some(&slice), json!({})).await;
    let refused = start_worker(&rig, &seventh, "leaf-6", &lead).await.unwrap_err();
    assert!(refused.message.contains("already has 6 Workers"), "{}", refused.message);
    // Depth 3: a Worker of a Worker of a Lead.
    let deeper = lead_item(&rig, "Deeper", Some(&slice), json!({})).await;
    let refused = start_worker(&rig, &deeper, "deeper", &workers[0]).await.unwrap_err();
    assert!(refused.message.contains("depth 4 is over the limit of 3"), "{}", refused.message);
    // An archived Worker frees its place.
    rig.core.workspace.set_chat_archived(&workers[0], true).unwrap();
    start_worker(&rig, &seventh, "leaf-6", &lead).await.unwrap();
    // A Manager's own Worker (no Lead above) is unaffected by the tier.
    let plain = lead_item(&rig, "Plain", None, json!({})).await;
    start_worker(&rig, &plain, "plain", &manager).await.unwrap();
    rig.core.shutdown().await;
}

/// A project item inside `rig.item`.
async fn child_project(rig: &Rig, op: &str) -> String {
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({ "op": "createWorkItem", "spaceId": SPACE, "title": op, "parentWorkItemId": rig.item, "operationId": op })).await.unwrap();
    let id = derive_id(op, roles::ITEM);
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({ "op": "updateWorkItem", "workItemId": id, "changes": { "isProject": true }, "operationId": format!("{op}-mark") })).await.unwrap();
    id
}

#[tokio::test(flavor = "multi_thread")]
async fn a_parented_manager_runs_its_own_lead_tier_from_depth_zero() {
    use mast_engine::manager_controls::{Actor, reparent_chat};
    let (rig, manager) = lead_rig().await;
    // A sub-Manager started by the Manager: Manager → Manager → Lead → Worker.
    let child = child_project(&rig, "nested-child").await;
    let mut sub = manager_params(&rig, "nested-sub-manager", "Manage the child");
    sub.work_item_id = child.clone();
    sub.parent_chat_id = Some(manager.clone());
    let sub = launch(&rig, &sub).await.unwrap().chat_id;
    wait_for(|| rig.core.workspace.standing_role_chat(mast_proto::StandingRoleKind::Manager, &child).as_deref() == Some(sub.as_str()), "sub-Manager role").await;
    let slice = lead_item(&rig, "Nested slice", Some(&child), json!({})).await;
    let lead = start_lead(&rig, &slice, "nested-lead", Some(&sub)).await.unwrap();
    let leaf = lead_item(&rig, "Nested leaf", Some(&slice), json!({})).await;
    let worker = start_worker(&rig, &leaf, "nested-leaf", &lead).await.unwrap();
    // The limit still applies below the Lead.
    let deeper = lead_item(&rig, "Nested deeper", Some(&slice), json!({})).await;
    let refused = start_worker(&rig, &deeper, "nested-deeper", &worker).await.unwrap_err();
    assert!(refused.message.contains("depth 4 is over the limit of 3"), "{}", refused.message);
    // A Manager the user moved under another Manager behaves the same.
    let other = child_project(&rig, "moved-child").await;
    let mut moved = manager_params(&rig, "moved-manager", "Manage the other child");
    moved.work_item_id = other.clone();
    let moved = launch(&rig, &moved).await.unwrap().chat_id;
    wait_for(|| rig.core.workspace.standing_role_chat(mast_proto::StandingRoleKind::Manager, &other).as_deref() == Some(moved.as_str()), "moved Manager role").await;
    let outline = mast_engine::work_outline::WorkOutlineService::new(rig.core.workspace.clone());
    reparent_chat(&rig.core.workspace, &outline, Actor::User, &reparent_params(&moved, Some(&manager), "moved-under")).unwrap();
    assert_eq!(rig.core.workspace.chat(&moved).unwrap().unwrap().parent_chat_id.as_deref(), Some(manager.as_str()));
    let slice = lead_item(&rig, "Moved slice", Some(&other), json!({})).await;
    let lead = start_lead(&rig, &slice, "moved-lead", Some(&moved)).await.unwrap();
    let leaf = lead_item(&rig, "Moved leaf", Some(&slice), json!({})).await;
    let worker = start_worker(&rig, &leaf, "moved-leaf", &lead).await.unwrap();
    let deeper = lead_item(&rig, "Moved deeper", Some(&slice), json!({})).await;
    let refused = start_worker(&rig, &deeper, "moved-deeper", &worker).await.unwrap_err();
    assert!(refused.message.contains("depth 4 is over the limit of 3"), "{}", refused.message);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn lead_workers_stay_inside_the_leads_paths_and_budget() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({ "ownedPaths": ["crates/engine/**"], "itemBudget": { "maxTokens": 500 } })).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    let outside = lead_item(&rig, "Outside", Some(&slice), json!({ "ownedPaths": ["crates/ui/a.rs"] })).await;
    let refused = start_worker(&rig, &outside, "outside", &lead).await.unwrap_err();
    assert!(refused.message.contains("`crates/ui/a.rs` is outside the Lead's subtree lease"), "{}", refused.message);
    let big = lead_item(&rig, "Big", Some(&slice), json!({ "itemBudget": { "maxTokens": 501 } })).await;
    let refused = start_worker(&rig, &big, "big", &lead).await.unwrap_err();
    assert!(refused.message.contains("budget of 501 exceeds the 500 left"), "{}", refused.message);
    // Inside the Lead's own lease the Worker is not blocked by it.
    let inside = lead_item(&rig, "Inside", Some(&slice), json!({ "ownedPaths": ["crates/engine/src/a.rs"], "itemBudget": { "maxTokens": 500 } })).await;
    start_worker(&rig, &inside, "inside", &lead).await.unwrap();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_manager_hears_a_lead_digest_and_never_a_leaf_workers_events() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    let leaf = lead_item(&rig, "Leaf", Some(&slice), json!({})).await;
    let worker = start_worker(&rig, &leaf, "leaf", &lead).await.unwrap();
    // The chat rows reach the wake router (it learns who is a Lead from them).
    let chats = rig.core.workspace.read_chats().unwrap();
    rig.core.orchestrator_wakes.ingest_chats(&chats).await;
    rig.core.orchestrator_wakes.report_to_parent(&worker, "LEAF-NOISE tests green on my branch").await.unwrap();
    let to_lead = rig.core.orchestrator_wakes.status(&lead);
    assert!(to_lead.held.iter().any(|e| e.report.as_deref().is_some_and(|r| r.contains("LEAF-NOISE"))), "{to_lead:?}");
    let to_manager = rig.core.orchestrator_wakes.status(&manager);
    // The Lead's own routine events may reach the Manager; nothing from the leaf does.
    assert!(to_manager.held.iter().chain(&to_manager.recent).all(|e| e.worker_chat_id != worker && !e.summary.contains("LEAF-NOISE")), "{to_manager:?}");
    // Even with the Lead archived the leaf does not fall through to the Manager:
    // an error is sent while the Lead is archived.
    rig.core.workspace.set_chat_archived(&lead, true).unwrap();
    let chats = rig.core.workspace.read_chats().unwrap();
    rig.core.orchestrator_wakes.ingest_chats(&chats).await;
    rig.core.orchestrator_wakes.ingest_sessions(&[leaf_session(&worker, mast_proto::SessionStatus::Errored)]).await;
    assert_manager_hears_nothing_of(&rig, &manager, &worker);
    rig.core.workspace.set_chat_archived(&lead, false).unwrap();
    let chats = rig.core.workspace.read_chats().unwrap();
    rig.core.orchestrator_wakes.ingest_chats(&chats).await;
    // The Lead reports up: one bounded digest.
    let long = format!("Slice merged, 2 PRs open.\n{}", "internal detail ".repeat(3_000));
    rig.core.orchestrator_wakes.report_to_parent(&lead, &long).await.unwrap();
    let held = rig.core.orchestrator_wakes.status(&manager).held;
    let reports: Vec<_> = held.iter().filter(|e| e.worker_chat_id == lead && e.report.is_some()).collect();
    assert_eq!(reports.len(), 1, "{held:?}");
    let report = reports[0].report.clone().unwrap();
    assert!(report.starts_with("[Lead digest, item "), "{report}");
    assert!(report.contains("Slice merged, 2 PRs open."));
    assert!(mast_proto::approx_tokens(&report) <= mast_proto::MAX_LEAD_DIGEST_TOKENS, "{} bytes", report.len());
    assert!(!report.contains("LEAF-NOISE"));
    assert_manager_hears_nothing_of(&rig, &manager, &worker);
    rig.core.shutdown().await;
}

fn leaf_session(chat: &str, status: mast_proto::SessionStatus) -> mast_proto::Session {
    mast_proto::Session {
        last_completed_turn: None,
        awaiting_input: None,
        last_turn_tool_failures: None,
        todo_progress: None, job_wait: None,
        chat_id: chat.into(),
        device_id: "d".into(),
        status,
        started_at: None,
        updated_at: chrono::Utc::now(),
    }
}

/// Nothing from `worker`, and no leaf text, in any event the Manager holds or has seen.
fn assert_manager_hears_nothing_of(rig: &Rig, manager: &str, worker: &str) {
    let status = rig.core.orchestrator_wakes.status(manager);
    for e in status.held.iter().chain(&status.recent) {
        assert!(e.worker_chat_id != worker, "{e:?}");
        assert!(!e.summary.contains("LEAF-NOISE"), "{e:?}");
        assert!(e.report.as_deref().is_none_or(|r| !r.contains("LEAF-NOISE")), "{e:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leaf_approval_urgent_approval_and_error_never_reach_the_manager() {
    use mast_engine::sessions::WorkerSignal;
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    // One plain leaf, one autonomous leaf (`requiredReport`) whose approval is urgent.
    let plain = lead_item(&rig, "Plain leaf", Some(&slice), json!({})).await;
    let plain_worker = start_worker(&rig, &plain, "plain-leaf", &lead).await.unwrap();
    let auto = lead_item(&rig, "Auto leaf", Some(&slice), json!({ "requiredReport": true })).await;
    let auto_worker = start_worker(&rig, &auto, "auto-leaf", &lead).await.unwrap();
    let chats = rig.core.workspace.read_chats().unwrap();
    rig.core.orchestrator_wakes.ingest_chats(&chats).await;
    let question = |command: &str| mast_proto::UserInputQuestion {
        id: "q1".into(),
        header: "Approve command".into(),
        question: format!("Run `{command}` LEAF-NOISE?"),
        options: vec!["Yes".into(), "No".into()],
        multi_select: false,
        allow_custom: false,
        approval_scope: None,
        command_approval: Some(mast_proto::CommandApproval { command: command.into(), cwd: None, reason: None, sandbox_permissions: None }),
        permission: None,
    };
    for (chat, request) in [(&plain_worker, "plain-req"), (&auto_worker, "auto-req")] {
        let input = mast_proto::AwaitingInput { request_id: request.into(), questions: vec![question("cargo clean")] };
        rig.core.orchestrator_wakes.ingest_worker_signal(WorkerSignal::Input { chat_id: chat.clone(), input }).await;
        rig.core.orchestrator_wakes.ingest_sessions(&[leaf_session(chat, mast_proto::SessionStatus::Errored)]).await;
    }
    // Both reached the Lead (the parent), neither the Manager.
    let to_lead = rig.core.orchestrator_wakes.status(&lead);
    for worker in [&plain_worker, &auto_worker] {
        assert!(to_lead.held.iter().chain(&to_lead.recent).any(|e| &e.worker_chat_id == worker), "{worker}: {to_lead:?}");
        assert_manager_hears_nothing_of(&rig, &manager, worker);
    }
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lead_digest_stays_bounded_on_the_tool_report_path() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    let chats = rig.core.workspace.read_chats().unwrap();
    rig.core.orchestrator_wakes.ingest_chats(&chats).await;
    let long = format!("Slice merged.\n{}", "internal detail ".repeat(3_000));
    rig.core.orchestrator_wakes.report_to_parent_with(&lead, &long, None).await.unwrap();
    let held = rig.core.orchestrator_wakes.status(&manager).held;
    let report = held.iter().find(|e| e.worker_chat_id == lead && e.report.is_some()).and_then(|e| e.report.clone()).expect("a digest");
    assert!(report.starts_with("[Lead digest, item "), "{report}");
    assert!(mast_proto::approx_tokens(&report) <= mast_proto::MAX_LEAD_DIGEST_TOKENS, "{} bytes", report.len());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lead_can_start_workers_through_create_chat_only_within_the_caps() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    let make = |id: String, parent: String| {
        let client = &rig.client;
        async move {
            client
                .call(methods::MUTATE, json!({ "op": "createChat", "chatId": id, "spaceId": SPACE, "deviceId": DEVICE, "parentChatId": parent }))
                .await
        }
    };
    for n in 0..6 {
        make(format!("plain-{n}"), lead.clone()).await.unwrap();
    }
    let seventh = format!("{:?}", make("plain-6".into(), lead.clone()).await.unwrap_err());
    assert!(seventh.contains("already has 6 Workers"), "{seventh}");
    let deeper = format!("{:?}", make("plain-deep".into(), "plain-0".into()).await.unwrap_err());
    assert!(deeper.contains("depth 4 is over the limit of 3"), "{deeper}");
    // A Manager's plain children are not a Lead's concern.
    make("under-manager".into(), manager.clone()).await.unwrap();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_under_a_budgeted_lead_must_name_its_own_budget() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({ "itemBudget": { "maxTokens": 500 } })).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    let leaf = lead_item(&rig, "Leaf", Some(&slice), json!({})).await;
    let refused = start_worker(&rig, &leaf, "leaf", &lead).await.unwrap_err();
    assert!(refused.message.contains("needs its own token budget"), "{}", refused.message);
    let named = lead_item(&rig, "Named", Some(&slice), json!({ "itemBudget": { "maxTokens": 200 } })).await;
    start_worker(&rig, &named, "named", &lead).await.unwrap();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_leads_own_workers_are_exempt_from_its_subtree_lease() {
    let (rig, manager) = lead_rig().await;
    rig.client
        .call(methods::WORK_OUTLINE_MUTATE, json!({ "op": "setWorkerAutomation", "spaceId": SPACE, "workerWorktrees": true, "operationId": "enable-worker-worktrees" }))
        .await
        .unwrap();
    git(&rig.repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(&rig.repo, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
    let class = json!({ "role": "implementer", "complexity": "standard" });
    let slice = lead_item(&rig, "Slice", None, json!({ "taskClass": class, "ownedPaths": ["crates/engine/**"] })).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    let own = lead_item(&rig, "Own", Some(&slice), json!({ "taskClass": class, "ownedPaths": ["crates/engine/src/a.rs"] })).await;
    start_worker(&rig, &own, "own", &lead).await.unwrap();
    // A Manager-parented Worker on another leaf in the slice is not exempt.
    let other = lead_item(&rig, "Other", Some(&slice), json!({ "taskClass": class, "ownedPaths": ["crates/engine/src/b.rs"] })).await;
    let refused = start_worker(&rig, &other, "other", &manager).await.unwrap_err();
    assert!(refused.message.contains("Path lease"), "{}", refused.message);
    rig.core.shutdown().await;
}

/// C42 for a Lead: a manual hand-off that failed after reserving and making
/// its successor (a Lead's Workers move only at the commit), and whose
/// reserved successor was then archived, recovers like a Manager's. The
/// same key runs a fresh attempt; a new key releases the dead reservation and
/// starts over. Either way the Worker follows the new Lead and nothing is left
/// reserved.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_lead_handoff_is_retried_with_the_same_key_or_a_new_one() {
    for same_key in [true, false] {
        let (rig, manager) = lead_rig().await;
        let slice = lead_item(&rig, "Slice", None, json!({ "ownedPaths": ["crates/engine/**"] })).await;
        let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
        settle(&rig, &lead).await;
        let leaf = lead_item(&rig, "Leaf", Some(&slice), json!({ "ownedPaths": ["crates/engine/src/a.rs"] })).await;
        let worker = start_worker(&rig, &leaf, "leaf", &lead).await.unwrap();
        let op = "lead-failed-handoff";
        rig.core.test_inject_work_item_launch_fault(LaunchStep::TurnQueued);
        assert!(rig.client.call(methods::HAND_OFF_ORCHESTRATOR, json!({
            "chatId": lead, "summary": "Continue the slice", "operationId": op, "archive": true,
        })).await.is_err());
        let failed = derive_id(op, roles::CHAT);
        assert_eq!(rig.core.workspace.standing_role_chat(Lead, &slice).as_deref(), Some(lead.as_str()));
        if rig.core.workspace.chat(&failed).unwrap().is_some() {
            rig.core.workspace.set_chat_archived(&failed, true).unwrap();
        }

        let retry = if same_key { op } else { "lead-failed-handoff-new" };
        let reply = rig.client.call(methods::HAND_OFF_ORCHESTRATOR, json!({
            "chatId": lead, "summary": "Continue the slice", "operationId": retry, "archive": true,
        })).await.unwrap_or_else(|err| panic!("same key {same_key}: the retry recovers: {err:?}"));
        let fresh = reply["chatId"].as_str().unwrap().to_owned();
        assert_ne!(fresh, failed, "same key {same_key}: the dead successor is never the result");
        if !same_key {
            assert_eq!(fresh, derive_id(retry, roles::CHAT));
        }
        assert!(!rig.core.workspace.chat(&fresh).unwrap().unwrap().archived);
        wait_for(|| rig.core.workspace.standing_role_chat(Lead, &slice).as_deref() == Some(fresh.as_str()), "the new Lead").await;
        assert_eq!(rig.core.workspace.live_parent(&worker).as_deref(), Some(fresh.as_str()), "the Worker follows the new Lead");
        assert!(rig.core.workspace.pending_standing_hand_off(Lead, &slice).is_none());
        rig.core.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lead_handed_off_keeps_its_role_slice_and_workers() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({ "ownedPaths": ["crates/engine/**"] })).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    settle(&rig, &lead).await;
    let leaf = lead_item(&rig, "Leaf", Some(&slice), json!({ "ownedPaths": ["crates/engine/src/a.rs"] })).await;
    let worker = start_worker(&rig, &leaf, "leaf", &lead).await.unwrap();
    // The existing hand-off path, as an agent calls it. It adds no Lead and
    // carries the Lead's stored sandbox (read-only runs) and parent over.
    rig.client
        .call(methods::HAND_OFF_ORCHESTRATOR, json!({ "chatId": lead, "summary": "Continue the slice", "operationId": "lead-handoff" }))
        .await
        .unwrap();
    wait_for(|| rig.core.workspace.standing_role_chat(Lead, &slice).is_some_and(|chat| chat != lead), "Lead successor").await;
    let successor = rig.core.workspace.standing_role_chat(Lead, &slice).unwrap();
    let chat = rig.core.workspace.chat(&successor).unwrap().unwrap();
    assert_eq!(chat.config.as_ref().unwrap().sandbox, SandboxLevel::WorkspaceWrite);
    wait_for(|| rig.mock.turns().iter().any(|t| t.prompt.contains("Continue the slice")), "the successor's first turn").await;
    assert_eq!(follow_up_run(&rig, "Continue the slice").sandbox, SandboxLevel::ReadOnly, "the successor's run is read-only too");
    assert_eq!(chat.parent_chat_id.as_deref(), Some(manager.as_str()));
    assert!(rig.core.workspace.chat(&lead).unwrap().unwrap().archived);
    assert_eq!(rig.core.workspace.standing_role(Lead, &slice).unwrap().chain, vec![lead.clone(), successor.clone()]);
    assert_eq!(rig.core.workspace.live_parent(&worker).as_deref(), Some(successor.as_str()), "the Worker follows its Lead");
    // The Worker's reports now reach the successor, still never the Manager.
    let chats = rig.core.workspace.read_chats().unwrap();
    rig.core.orchestrator_wakes.ingest_chats(&chats).await;
    rig.core.orchestrator_wakes.report_to_parent(&worker, "LEAF-NOISE after handoff").await.unwrap();
    let to_manager = rig.core.orchestrator_wakes.status(&manager);
    assert!(to_manager.held.iter().chain(&to_manager.recent).all(|e| e.worker_chat_id != worker), "{to_manager:?}");
    let to_successor = rig.core.orchestrator_wakes.status(&successor);
    assert!(to_successor.held.iter().any(|e| e.worker_chat_id == worker), "{to_successor:?}");
    // The role is still one Lead: a fifth item has room for three more.
    for n in 0..3 {
        let item = lead_item(&rig, &format!("More {n}"), None, json!({ "ownedPaths": [format!("crates/m{n}/**")] })).await;
        start_lead(&rig, &item, &format!("more-{n}"), Some(&manager)).await.unwrap();
    }
    rig.core.shutdown().await;
}

/// The mock, presented as Antigravity: installed, but with no read-only mode.
struct NoReadOnlyHarness(InstructionMockHarness);

#[async_trait::async_trait]
impl mast_harness::Harness for NoReadOnlyHarness {
    fn id(&self) -> HarnessId {
        HarnessId::Antigravity
    }
    fn display_name(&self) -> &str {
        "Antigravity (test)"
    }
    fn capabilities(&self) -> mast_harness::HarnessCapabilities {
        mast_harness::capabilities(HarnessId::Antigravity)
    }
    fn reasoning_levels(&self) -> &[mast_proto::ReasoningLevel] {
        &[mast_proto::ReasoningLevel::Medium]
    }
    fn instruction_support(&self) -> mast_harness::InstructionSupport {
        self.0.instruction_support()
    }
    async fn models(&self) -> Result<Vec<mast_proto::Model>, mast_harness::HarnessError> {
        self.0.models().await
    }
    async fn run(
        &self,
        request: RunRequest,
        controls: mast_harness::RunControls,
    ) -> Result<futures::stream::BoxStream<'static, Result<mast_proto::AgentEvent, mast_harness::HarnessError>>, mast_harness::HarnessError> {
        self.0.run(request, controls).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_launch_refuses_an_unsupported_read_only_sandbox_before_creating_a_chat() {
    let mock = InstructionMockHarness::default();
    let rig = rig_with_extra(mock.clone(), true, Some(Arc::new(NoReadOnlyHarness(mock)))).await;
    let mut request = params(&rig, "worker-read-only", "Read the work item");
    let config = request.config.as_mut().unwrap();
    config.harness = HarnessId::Antigravity;
    config.sandbox = SandboxLevel::ReadOnly;
    config.auto_approve = false;

    let chats_before = all_chats(&rig);
    let error = launch(&rig, &request).await.unwrap_err();
    assert_eq!(error.code, WorkOutlineErrorCode::Capability);
    assert!(error.message.contains("cannot enforce the read-only sandbox"), "{error:?}");
    let target = derive_id(&request.operation_id, roles::CHAT);
    assert!(rig.core.workspace.chat(&target).unwrap().is_none());
    assert_eq!(all_chats(&rig), chats_before);

    request.config.as_mut().unwrap().harness = HarnessId::Mock;
    assert_eq!(launch(&rig, &request).await.unwrap().chat_id, target);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lead_is_refused_on_a_harness_with_no_read_only_mode() {
    let mock = InstructionMockHarness::default();
    let rig = rig_with_extra(mock.clone(), true, Some(Arc::new(NoReadOnlyHarness(mock)))).await;
    mark_project(&rig).await;
    let manager = launch(&rig, &manager_params(&rig, "lead-manager", "Manage")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(manager.as_str()), "Manager role").await;
    settle(&rig, &manager).await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let mut p = params(&rig, "lead-ag", "Lead this slice");
    p.work_item_id = slice.clone();
    p.parent_chat_id = Some(manager.clone());
    p.standing_role = Some(Lead);
    p.config.as_mut().unwrap().harness = HarnessId::Antigravity;
    let refused = launch(&rig, &p).await.unwrap_err();
    assert!(refused.message.contains("has no read-only mode"), "{}", refused.message);
    assert!(rig.core.workspace.standing_role_chat(Lead, &slice).is_none());
    // The same Lead on a harness that can enforce it starts.
    start_lead(&rig, &slice, "lead-mock", Some(&manager)).await.unwrap();
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// Lead tier, stage B: peer-hosted Leads, digest on the peer link, race, leak
// ---------------------------------------------------------------------------

fn lead_report(parent: &str, lead_item: Option<&str>, text: &str) -> mast_proto::peer_link::PeerReportItem {
    mast_proto::peer_link::PeerReportItem {
        id: format!("lead-report-{}", text.len()),
        chat_id: "remote-lead".into(),
        title: Some("Remote lead".into()),
        parent_chat_id: parent.into(),
        text: text.into(),
        created_at_ms: 1,
        lead_item_id: lead_item.map(str::to_owned),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_leaf_report_for_an_archived_lead_never_reaches_the_manager() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    settle(&rig, &lead).await;
    let chats = rig.core.workspace.read_chats().unwrap();
    rig.core.orchestrator_wakes.ingest_chats(&chats).await;
    rig.core.workspace.set_chat_archived(&lead, true).unwrap();
    let outcome = rig.core.orchestrator_wakes.report_from_peer("fedora", &peer_report(&lead)).await;
    assert!(matches!(outcome, Ok(mast_engine::orchestrator_wakes::PeerReportOutcome::Dropped(_))), "got {outcome:?}");
    let to_manager = rig.core.orchestrator_wakes.status(&manager);
    assert!(to_manager.held.iter().chain(&to_manager.recent).all(|e| !e.summary.contains("built on the peer")), "{to_manager:?}");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_leads_report_reaches_the_manager_as_a_bounded_digest_whoever_sent_it() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let long = format!("Slice merged on the peer.\n{}", "internal detail ".repeat(3_000));
    let outcome = rig.core.orchestrator_wakes.report_from_peer("fedora", &lead_report(&manager, Some(&slice), &long)).await;
    assert_eq!(outcome, Ok(mast_engine::orchestrator_wakes::PeerReportOutcome::Queued));
    let held = rig.core.orchestrator_wakes.status(&manager).held;
    let report = held.iter().filter_map(|e| e.report.clone()).find(|r| r.contains("remote-lead")).expect("the digest");
    assert!(report.contains("[Lead digest, item "), "{report}");
    assert!(report.contains("Slice merged on the peer."));
    assert!(report.len() < 2_000, "{} bytes", report.len());
    // An item that is not in the Manager's Space, or a parent that is not a
    // Manager, is delivered with a warning, never silently dropped.
    let mut unknown = lead_report(&manager, Some("no-such-item"), "x done");
    unknown.id = "unknown-item".into();
    let outcome = rig.core.orchestrator_wakes.report_from_peer("fedora", &unknown).await;
    assert_eq!(outcome, Ok(mast_engine::orchestrator_wakes::PeerReportOutcome::Queued));
    let plain = launch(&rig, &params(&rig, "not-a-manager", "Do the work")).await.unwrap().chat_id;
    settle(&rig, &plain).await;
    let mut to_plain = lead_report(&plain, Some(&slice), "y done");
    to_plain.id = "plain-parent".into();
    let outcome = rig.core.orchestrator_wakes.report_from_peer("fedora", &to_plain).await;
    assert_eq!(outcome, Ok(mast_engine::orchestrator_wakes::PeerReportOutcome::Queued));
    let held = rig.core.orchestrator_wakes.status(&plain).held;
    assert!(held.iter().filter_map(|e| e.report.as_deref()).any(|r| r.contains("not a project Manager")), "{held:?}");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_managers_device_warns_when_peer_leads_pass_the_limit_or_share_paths() {
    let (rig, manager) = lead_rig().await;
    let mut items = Vec::new();
    for n in 0..4 {
        let item = lead_item(&rig, &format!("Local {n}"), None, json!({ "ownedPaths": [format!("crates/l{n}/**")] })).await;
        start_lead(&rig, &item, &format!("local-{n}"), Some(&manager)).await.unwrap();
        items.push(item);
    }
    let fifth = lead_item(&rig, "Remote", None, json!({ "ownedPaths": ["crates/l0/src"] })).await;
    let outcome = rig.core.orchestrator_wakes.report_from_peer("fedora", &lead_report(&manager, Some(&fifth), "started")).await;
    assert_eq!(outcome, Ok(mast_engine::orchestrator_wakes::PeerReportOutcome::Queued));
    let held = rig.core.orchestrator_wakes.status(&manager).held;
    let report = held.iter().filter_map(|e| e.report.clone()).find(|r| r.contains("remote-lead")).expect("the digest");
    assert!(report.contains("[Lead tier warning:"), "{report}");
    assert!(report.contains("already has 4 Leads") && report.contains("lease"), "{report}");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_completed_lead_releases_its_slot_and_its_lease() {
    let (rig, manager) = lead_rig().await;
    let mut items = Vec::new();
    for n in 0..4 {
        let item = lead_item(&rig, &format!("Slice {n}"), None, json!({ "ownedPaths": [format!("crates/s{n}/**")] })).await;
        start_lead(&rig, &item, &format!("lead-{n}"), Some(&manager)).await.unwrap();
        items.push(item);
    }
    let fifth = lead_item(&rig, "Slice 5", None, json!({ "ownedPaths": ["crates/s0/src"] })).await;
    let refused = start_lead(&rig, &fifth, "lead-5", Some(&manager)).await.unwrap_err();
    assert!(refused.message.contains("already has 4 Leads"), "{}", refused.message);
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "updateWorkItem", "workItemId": items[0], "changes": { "status": "completed" }, "operationId": "complete-0" }),
        )
        .await
        .unwrap();
    // Its chat is not archived, but the slot and the `crates/s0` lease are free.
    start_lead(&rig, &fifth, "lead-5-again", Some(&manager)).await.unwrap();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn parallel_create_chat_calls_under_a_lead_cannot_pass_six_workers() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    let calls = (0..10).map(|n| {
        let (client, lead) = (&rig.client, lead.clone());
        async move {
            client
                .call(methods::MUTATE, json!({ "op": "createChat", "chatId": format!("race-{n}"), "spaceId": SPACE, "deviceId": DEVICE, "parentChatId": lead }))
                .await
        }
    });
    let results = futures::future::join_all(calls).await;
    let admitted = results.iter().filter(|r| r.is_ok()).count();
    assert_eq!(admitted, 6, "exactly the Lead's six Workers are admitted: {results:?}");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_completed_lead_report_digests_as_done() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    let chats = rig.core.workspace.read_chats().unwrap();
    rig.core.orchestrator_wakes.ingest_chats(&chats).await;
    let completion = mast_proto::ReportCompletion { tested_sha: "abcdef1".into(), evidence: "ok".into(), ..Default::default() };
    rig.core.orchestrator_wakes.report_to_parent_with(&lead, "All merged.", Some(&completion)).await.unwrap();
    let held = rig.core.orchestrator_wakes.status(&manager).held;
    let report = held.iter().find(|e| e.worker_chat_id == lead && e.report.is_some()).and_then(|e| e.report.clone()).expect("a digest");
    assert!(report.contains("status: Done"), "{report}");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn model_fit_captures_a_completion_rpc_once_without_scoring_its_evidence() {
    let (rig, manager) = lead_rig().await;
    let item = lead_item(&rig, "Capture", None, json!({})).await;
    let worker = start_lead(&rig, &item, "lead-capture", Some(&manager)).await.unwrap();
    let chats = rig.core.workspace.read_chats().unwrap();
    rig.core.orchestrator_wakes.ingest_chats(&chats).await;

    for (text, sha) in [("Invalid completion.", "broken"), ("First delivery.", "ABCDEF1")] {
        rig.client.call(methods::REPORT_TO_PARENT, json!({
            "chatId": worker,
            "text": text,
            "completion": { "testedSha": sha, "evidence": "Tests passed." }
        })).await.unwrap();
    }

    let Rig { _tmp, core, mock, client, root, .. } = rig;
    drop(client);
    core.shutdown().await;
    drop(core);

    let org = std::env::var("MAST_ORG_ID").unwrap_or_else(|_| "dev-org".into());
    let user = std::env::var("MAST_USER_ID").unwrap_or_else(|_| "dev-user".into());
    let profile = mast_engine::EngineProfile::development(&root.join("data"), &org, &user);
    let db = rusqlite::Connection::open(profile.store_root().join("model-fit.sqlite3")).unwrap();
    // Simulate a settled reporting turn whose usage snapshot was interrupted
    // before it committed. The worker has no live session on the fresh engine.
    db.execute("DELETE FROM run_usage_snapshots", []).unwrap();
    db.execute("UPDATE run_records SET turns=NULL WHERE chat_id=?1", [&worker]).unwrap();

    let registry = HarnessRegistry::new();
    registry.register(Arc::new(mock));
    let restarted = EngineCore::assemble(&root.join("data"), Arc::new(registry), HarnessId::Mock, None).unwrap();
    wait_for(|| db.query_row(
        "SELECT EXISTS(SELECT 1 FROM run_usage_snapshots)", [], |row| row.get(0),
    ).unwrap(), "startup settles the pending usage snapshot").await;
    let chats = restarted.workspace.read_chats().unwrap();
    restarted.orchestrator_wakes.ingest_chats(&chats).await;
    let client = mast_rpc::memory_client(restarted.rpc_service());
    for (text, sha) in [
        ("Retried after a lost reply.", "abcdef1"),
        ("Revised after review.", "abcdef2"),
        ("Replayed old completion.", "ABCDEF1"),
    ] {
        client.call(methods::REPORT_TO_PARENT, json!({
            "chatId": worker,
            "text": text,
            "completion": { "testedSha": sha, "evidence": "Tests passed." }
        })).await.unwrap();
    }

    let stored: (u32, String, Option<String>) = db.query_row(
        "SELECT COUNT(*), tested_sha, outcome FROM model_fit_runs WHERE chat_id=?1",
        [&worker],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).unwrap();
    assert_eq!(stored, (1, "abcdef2".into(), None));
    let report_count: u32 = db.query_row(
        "SELECT COUNT(*) FROM run_observations WHERE kind='report'", [],
        |row| row.get(0),
    ).unwrap();
    assert_eq!(report_count, 2);
    assert_eq!(db.query_row("SELECT COUNT(*) FROM model_outcomes", [], |row| row.get::<_, u32>(0)).unwrap(), 0);
    restarted.shutdown().await;
}

// ---------------------------------------------------------------------------
// A Lead on a paired device is admitted by the Manager's own engine.
// ---------------------------------------------------------------------------

const PEER_SPACE: &str = "space-peer";
const PEER_CONFIG: fn() -> Value = || json!({ "harness": "claude-code", "model": null, "reasoning": null, "sandbox": "workspace-write" });

struct PeerB {
    _tmp: tempfile::TempDir,
    core: EngineCore,
    url: String,
    token: String,
}

/// A second engine paired with the rig's: listening, saved in the rig's peer links as `fedora`.
async fn start_peer_b(rig: &Rig) -> PeerB {
    use mast_engine::peer_link::{PAIRING_PREFIX, PEER_PAIR_METHOD, PeerRegistry};
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let harnesses = HarnessRegistry::new();
    harnesses.register(Arc::new(InstructionMockHarness::default()));
    let core = EngineCore::assemble(&data, Arc::new(harnesses), HarnessId::Mock, None).expect("peer engine assembles");
    let repo = root.join("repo");
    init_repo(&repo, "README");
    let admin = mast_rpc::memory_client(core.rpc_service());
    admin
        .call(methods::MUTATE, json!({ "op": "createSpace", "spaceId": PEER_SPACE, "deviceId": core.device_id, "path": repo.to_string_lossy() }))
        .await
        .unwrap();
    let registry = PeerRegistry::open(&data).unwrap();
    core.orchestrator_wakes.set_remote_reports(registry.clone());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let url = format!("ws://127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(mast_rpc::serve_ws_listener_authed(listener, registry.authenticator(core.rpc_service())));
    let code = registry.open_pairing().unwrap();
    let pairing = mast_rpc::connect_ws_bearer(&url, Some(&format!("{PAIRING_PREFIX}{code}"))).await.unwrap();
    let token = pairing.call(PEER_PAIR_METHOD, json!({ "label": "mac" })).await.unwrap()["token"].as_str().unwrap().to_string();
    mast_engine::peer_outbound::save_links(
        &rig.root.join("data"),
        &mast_engine::peer_outbound::Links { peers: vec![mast_engine::peer_outbound::SavedPeer { name: "fedora".into(), url: url.clone(), token: token.clone() }] },
    )
    .unwrap();
    PeerB { _tmp: tmp, core, url, token }
}

/// The Manager (or any chat) asks its engine to start a Lead for `item` on the paired device.
async fn peer_lead(rig: &Rig, caller: &str, key: &str, item: &str) -> Result<Value, String> {
    let lease = rig.core.sessions.agent_tokens().mint(caller, key, SPACE, &rig.core.device_id);
    rig.client
        .call(
            mast_proto::agent_tools::TOOL_CALL_METHOD,
            json!({ "token": lease.token(), "tool": mast_proto::agent_tools::tools::LAUNCH_PEER_LEAD, "arguments": {
                "idempotencyKey": key, "workItemId": item, "peer": "fedora", "spaceId": PEER_SPACE, "config": PEER_CONFIG() } }),
        )
        .await
        .map_err(|e| e.to_string())
}

fn peer_lead_chats(b: &PeerB) -> Vec<String> {
    b.core
        .workspace
        .read_chats()
        .unwrap()
        .into_iter()
        .filter(|chat| b.core.workspace.peer_lead_item(&chat.id).is_some())
        .map(|chat| chat.id)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retried_hand_off_of_a_peer_lead_names_the_same_role_and_replays_its_launch() {
    let (rig, manager) = lead_rig().await;
    let b = start_peer_b(&rig).await;
    let slice = lead_item(&rig, "Slice", None, json!({ "ownedPaths": ["crates/a/**"] })).await;
    let lead = peer_lead(&rig, &manager, "pl-ho", &slice).await.unwrap()["chatId"].as_str().unwrap().to_owned();
    let client = mast_rpc::memory_client(b.core.rpc_service());
    // The peer registers only the mock harness, so each hand-off names it.
    let hand_off = |chat: &str, op: &str| {
        json!({ "chatId": chat, "summary": "Continue the slice", "operationId": op, "archive": true, "harness": "mock" })
    };
    let first = client.call(methods::HAND_OFF_ORCHESTRATOR, hand_off(&lead, "peer-lead-ho")).await.unwrap();
    let successor = derive_id("peer-lead-ho", roles::CHAT);
    assert_eq!(first["chatId"], successor.as_str());
    // The retry runs after the Lead's registration moved: it must name the
    // same launch role, or its inputs no longer hash the same.
    let again = client.call(methods::HAND_OFF_ORCHESTRATOR, hand_off(&lead, "peer-lead-ho")).await.expect("the retry replays the first launch");
    assert_eq!(again["chatId"], successor.as_str());
    // The successor hands off again; a late retry of the first hand-off still
    // names the role its first attempt did.
    let third = derive_id("peer-lead-ho-2", roles::CHAT);
    let next = client.call(methods::HAND_OFF_ORCHESTRATOR, hand_off(&successor, "peer-lead-ho-2")).await.unwrap();
    assert_eq!(next["chatId"], third.as_str());
    let late = client.call(methods::HAND_OFF_ORCHESTRATOR, hand_off(&lead, "peer-lead-ho")).await.expect("a late retry replays too");
    assert_eq!(late["chatId"], successor.as_str());
    let chats = b.core.workspace.read_chats().unwrap();
    assert_eq!(chats.iter().filter(|chat| chat.id == successor).count(), 1);
    assert_eq!(chats.iter().filter(|chat| chat.id == third).count(), 1);
    b.core.shutdown().await;
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_lead_is_admitted_by_the_managers_engine_and_a_bare_create_chat_cannot_start_one() {
    let (rig, manager) = lead_rig().await;
    let b = start_peer_b(&rig).await;
    let slice = lead_item(&rig, "Slice", None, json!({ "ownedPaths": ["crates/a/**"] })).await;
    let made = peer_lead(&rig, &manager, "pl-1", &slice).await.unwrap();
    let chat = made["chatId"].as_str().unwrap().to_owned();
    let row = b.core.workspace.chat(&chat).unwrap().unwrap();
    assert_eq!(row.config.unwrap().sandbox, SandboxLevel::WorkspaceWrite, "the stored config is the cap for its Workers");
    assert_eq!(b.core.workspace.peer_lead_item(&chat).as_deref(), Some(slice.as_str()));
    // A retry of the same launch is the same Lead.
    assert_eq!(peer_lead(&rig, &manager, "pl-1", &slice).await.unwrap()["chatId"], chat.as_str());
    assert_eq!(peer_lead_chats(&b), vec![chat.clone()]);

    // The peer honours a Lead only on the engine's path: the token a paired
    // MCP server holds cannot start one with a plain createChat.
    let bare = mast_rpc::connect_ws_peer(&b.url, Some(&b.token), Some(mast_engine::peer_link::CLIENT_ENGINE_LINK)).await.unwrap();
    for lead in [json!({ "leadItemId": "sneaky-item" }), json!({ "leadOwnedPaths": ["crates/**"] })] {
        let mut create = json!({ "op": "createChat", "chatId": "sneaky", "spaceId": PEER_SPACE, "deviceId": b.core.device_id,
                                 "parentChatId": manager, "config": PEER_CONFIG() });
        create.as_object_mut().unwrap().extend(lead.as_object().unwrap().clone());
        let refused = bare.call(methods::MUTATE, create).await.unwrap_err().to_string();
        assert!(refused.contains("started by the Manager's engine"), "{refused}");
    }
    assert!(b.core.workspace.chat("sneaky").unwrap().is_none());
    // Its Lead-ness shows on the peer's own gate: a Lead is never writable.
    let refused = bare
        .call("PeerLeadCreate", json!({ "chatId": "no-config", "deviceId": b.core.device_id, "spaceId": PEER_SPACE, "parentChatId": manager,
                                        "leadItemId": "item-x", "config": null }))
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("needs a config"), "{refused}");
    assert!(b.core.workspace.chat("no-config").unwrap().is_none(), "no partial config is made up");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_manager_can_start_a_peer_lead_not_a_lead_or_a_worker_under_one() {
    let (rig, manager) = lead_rig().await;
    let b = start_peer_b(&rig).await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let leaf = lead_item(&rig, "Leaf", Some(&slice), json!({})).await;
    let other = lead_item(&rig, "Other", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    let worker = start_worker(&rig, &leaf, "worker", &lead).await.unwrap();
    // A Lead reaches the engine's admission and is refused there; a depth-2
    // Worker is turned away by its role. Neither starts anything on the peer.
    let refused = peer_lead(&rig, &lead, "by-lead", &other).await.unwrap_err();
    assert!(refused.contains("must be inside its parent role's item"), "{refused}");
    let refused = peer_lead(&rig, &worker, "by-worker", &other).await.unwrap_err();
    assert!(refused.contains("not available to this role") || refused.contains("must be started by the project's Manager"), "{refused}");
    assert!(peer_lead_chats(&b).is_empty());
    peer_lead(&rig, &manager, "by-manager", &other).await.unwrap();
    assert_eq!(peer_lead_chats(&b).len(), 1);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn four_leads_across_local_and_peer_is_the_limit_and_the_count_survives_a_manager_handoff() {
    let (rig, manager) = lead_rig().await;
    let b = start_peer_b(&rig).await;
    let mut items = Vec::new();
    for n in 0..6 {
        items.push(lead_item(&rig, &format!("Slice {n}"), None, json!({ "ownedPaths": [format!("crates/s{n}/**")] })).await);
    }
    start_lead(&rig, &items[0], "local-0", Some(&manager)).await.unwrap();
    start_lead(&rig, &items[1], "local-1", Some(&manager)).await.unwrap();
    peer_lead(&rig, &manager, "peer-2", &items[2]).await.unwrap();
    peer_lead(&rig, &manager, "peer-3", &items[3]).await.unwrap();
    let fifth = peer_lead(&rig, &manager, "peer-4", &items[4]).await.unwrap_err();
    assert!(fifth.contains("already has 4 Leads"), "{fifth}");
    // A fifth local Lead is refused for the same reason: the two on the peer count.
    let fifth_local = start_lead(&rig, &items[4], "local-4", Some(&manager)).await.unwrap_err();
    assert!(fifth_local.message.contains("already has 4 Leads"), "{}", fifth_local.message);

    // The Manager hands off; its successor inherits the project, and the count with it.
    rig.client
        .call(methods::HAND_OFF_ORCHESTRATOR, json!({ "chatId": manager, "summary": "Continue", "operationId": "lead-count-handoff", "archive": true }))
        .await
        .unwrap();
    wait_for(|| manager_chat(&rig).is_some_and(|chat| chat != manager), "successor Manager").await;
    let successor = manager_chat(&rig).unwrap();
    settle(&rig, &successor).await;
    let still = peer_lead(&rig, &successor, "peer-4-again", &items[4]).await.unwrap_err();
    assert!(still.contains("already has 4 Leads"), "{still}");
    let still_local = start_lead(&rig, &items[5], "local-5", Some(&successor)).await.unwrap_err();
    assert!(still_local.message.contains("already has 4 Leads"), "{}", still_local.message);
    // A peer Lead archived on its device frees its slot.
    let freed = peer_lead_chats(&b)[0].clone();
    b.core.workspace.set_chat_archived(&freed, true).unwrap();
    peer_lead(&rig, &successor, "peer-4-freed", &items[4]).await.unwrap();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_lead_and_a_local_lead_never_hold_overlapping_paths() {
    let (rig, manager) = lead_rig().await;
    let _b = start_peer_b(&rig).await;
    let local = lead_item(&rig, "Local slice", None, json!({ "ownedPaths": ["crates/a/**"] })).await;
    let overlapping = lead_item(&rig, "Overlapping peer slice", None, json!({ "ownedPaths": ["crates/a/src"] })).await;
    let disjoint = lead_item(&rig, "Disjoint peer slice", None, json!({ "ownedPaths": ["crates/b/**"] })).await;
    let local_overlap = lead_item(&rig, "Overlapping local slice", None, json!({ "ownedPaths": ["crates/b/lib"] })).await;
    start_lead(&rig, &local, "local", Some(&manager)).await.unwrap();
    let refused = peer_lead(&rig, &manager, "peer-overlap", &overlapping).await.unwrap_err();
    assert!(refused.contains("Lead subtree lease"), "{refused}");
    peer_lead(&rig, &manager, "peer-disjoint", &disjoint).await.unwrap();
    // And the other way round: a local Lead against the one on the peer.
    let refused = start_lead(&rig, &local_overlap, "local-overlap", Some(&manager)).await.unwrap_err();
    assert!(refused.message.contains("Lead subtree lease"), "{}", refused.message);
    rig.core.shutdown().await;
}

/// A paired device that does not advertise `lead-tier-v1`: answers an engine-info
/// call and records everything else.
struct OldPeer {
    calls: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl mast_rpc::RpcService for OldPeer {
    async fn handle(&self, method: &str, _params: Value) -> Result<mast_rpc::RpcReply, mast_rpc::RpcError> {
        self.calls.lock().unwrap().push(method.to_owned());
        match method {
            methods::ENGINE_INFO => mast_rpc::RpcReply::value(&json!({ "deviceId": "old-device", "workspaceScope": "local", "capabilities": ["standing-role-launch-v1"] })),
            methods::LOCAL_DEVICE => mast_rpc::RpcReply::value(&json!({ "deviceId": "old-device" })),
            _ => mast_rpc::RpcReply::value(&json!({ "leads": [] })),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_without_lead_tier_v1_is_refused_at_create() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let url = format!("ws://127.0.0.1:{}", listener.local_addr().unwrap().port());
    // An open stub: it checks no token, as it never claims to be the real gate.
    tokio::spawn(mast_rpc::serve_ws_listener_authed(
        listener,
        Arc::new({
            let service: Arc<dyn mast_rpc::RpcService> = Arc::new(OldPeer { calls: calls.clone() });
            move |_token: Option<&str>, _tag: Option<&str>| Some(mast_rpc::PeerSession { service: service.clone(), revoked: Arc::new(tokio::sync::Notify::new()) })
        }),
    ));
    mast_engine::peer_outbound::save_links(
        &rig.root.join("data"),
        &mast_engine::peer_outbound::Links { peers: vec![mast_engine::peer_outbound::SavedPeer { name: "fedora".into(), url, token: "t".into() }] },
    )
    .unwrap();
    let refused = peer_lead(&rig, &manager, "old", &slice).await.unwrap_err();
    assert!(refused.contains("lead-tier-v1"), "{refused}");
    assert!(!calls.lock().unwrap().iter().any(|m| m == "PeerLeadCreate" || m == methods::MUTATE), "{:?}", calls.lock().unwrap());
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// The firewall holds for scheduled runs.
// ---------------------------------------------------------------------------

async fn scheduled_run_parent(rig: &Rig, id: &str, item: &str) -> Option<String> {
    let draft = mast_proto::ScheduledTaskDraft {
        name: format!("Task {id}"), prompt: format!("Scheduled work {id}"),
        cwd: rig.repo.to_string_lossy().into_owned(), space_id: Some(SPACE.into()),
        config: params(rig, "unused", "unused").config.unwrap(),
        schedule: mast_proto::TaskSchedule::Cron { expression: "0 8 * * 1-5".into(), timezone: "UTC".into() },
        enabled: false, grace_minutes: 360, cutover_confirmed: false, work_item_id: Some(item.to_owned()),
        output: Default::default(), after_success: Default::default(), chat_mode: Default::default(), refresh: Default::default(), write_to_notion: None,
    };
    rig.core.scheduled_tasks.request(mast_proto::ScheduledTasksRequest::Save { id: id.into(), expected_revision: 0, draft, operation_id: format!("save-{id}") }).await.unwrap();
    rig.core.scheduled_tasks.request(mast_proto::ScheduledTasksRequest::RunNow { id: id.into(), operation_id: format!("run-{id}") }).await.unwrap();
    rig.core.scheduled_tasks.tick(chrono::Utc::now().timestamp_millis()).await.unwrap();
    let snapshot = rig.core.scheduled_tasks.request(mast_proto::ScheduledTasksRequest::List).await.unwrap();
    let chat = snapshot.runs.iter().find(|run| run.task_id == id).and_then(|run| run.chat_id.clone())?;
    // The run names its chat before the dispatch that `RunNow` started creates it.
    wait_for(|| rig.core.workspace.chat(&chat).unwrap().is_some(), "the scheduled run's chat").await;
    rig.core.workspace.chat(&chat).unwrap().unwrap().parent_chat_id
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scheduled_run_inside_a_leads_slice_reports_to_that_lead_and_any_other_to_the_manager() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let inside = lead_item(&rig, "Inside the slice", Some(&slice), json!({})).await;
    let outside = lead_item(&rig, "Outside", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    settle(&rig, &lead).await;
    assert_eq!(scheduled_run_parent(&rig, "inside-task", &inside).await.as_deref(), Some(lead.as_str()));
    assert_eq!(scheduled_run_parent(&rig, "outside-task", &outside).await.as_deref(), Some(manager.as_str()));
    // Once the Lead is archived its slice is the Manager's again.
    rig.core.workspace.set_chat_archived(&lead, true).unwrap();
    assert_eq!(scheduled_run_parent(&rig, "after-task", &inside).await.as_deref(), Some(manager.as_str()));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spec_audit_starts_one_read_only_cross_family_auditor_per_commit() {
    use mast_engine::review_dispatch::{ReviewerCandidate, SpecAuditRequest};
    use mast_proto::{DispatchKind, DispatchState, HarnessId, SandboxLevel, dispatch_operation_id};
    let rig = rig().await;
    let (manager, item, _worker) = manager_with_worker(&rig, "sa").await;
    let request = |sha: &str| SpecAuditRequest {
        project_item_id: item.clone(),
        manager_chat_id: manager.clone(),
        integrated_sha: sha.into(),
        spec_text: "REQ-1 orders list.".into(),
        req_ids: vec!["REQ-1".into()],
        diff_range: format!("base..{sha}"),
        updated_docs: vec!["repo:ARCHITECTURE.md".into()],
        pr_review_evidence: "pr-review: CLEAR".into(),
        // The rig only runs the mock harness, so the model id names the family:
        // a GPT implementer and a Claude auditor.
        implementer_harness: HarnessId::Mock,
        implementer_model: Some("gpt-test".into()),
        candidates: vec![ReviewerCandidate { harness: HarnessId::Mock, model: Some("claude-test".into()) }],
        packet: mast_engine::spec_audit::SpecAuditPacket { window_tokens: 200_000, ..Default::default() },
    };
    let dispatcher = records_at(&rig, Some(rig.root.join("spec-audit-test.json")));
    let before = all_chats(&rig);
    let first = dispatcher.dispatch_spec_audit(&request("abcdef1")).await.unwrap();
    assert!(!first.replayed && first.choice.is_cross_family());
    let shard = mast_engine::spec_audit::AuditShard {
        index: 0,
        total: 1,
        req_ids: vec!["REQ-1".into()],
        matrix: vec![],
        test_logs: String::new(),
    };
    let key = shard.sha_key("abcdef1");
    assert_eq!(first.operation_id, dispatch_operation_id(DispatchKind::SpecAudit, &item, &key));
    assert_eq!(all_chats(&rig), before + 1);
    wait_for(|| turns_with(&rig, "You are the spec auditor").len() == 1, "the auditor's first turn").await;
    let prompt = &turns_with(&rig, "You are the spec auditor")[0].prompt;
    assert!(prompt.contains("<spec>\nREQ-1 orders list.\n</spec>") && prompt.contains("pr-review: CLEAR"), "{prompt}");

    let records = dispatcher.records_for_item(&item);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].kind, DispatchKind::SpecAudit);
    assert_eq!(records[0].state, DispatchState::Started { chat_id: first.chat_id.clone() });
    let config = records[0].launch.as_ref().and_then(|l| l.config.as_ref()).expect("a launch config");
    assert_eq!((config.model.as_deref(), config.sandbox), (Some("claude-test"), SandboxLevel::ReadOnly));

    // A repeat, and a restarted dispatcher, start nothing new.
    let again = dispatcher.dispatch_spec_audit(&request("abcdef1")).await.unwrap();
    assert!(again.replayed && again.chat_id == first.chat_id);
    let restarted = records_at(&rig, Some(rig.root.join("spec-audit-test.json")));
    assert!(restarted.dispatch_spec_audit(&request("abcdef1")).await.unwrap().replayed);
    assert_eq!(all_chats(&rig), before + 1);
    // A new integrated commit is a new audit.
    assert!(!restarted.dispatch_spec_audit(&request("abcdef2")).await.unwrap().replayed);
    assert_eq!(restarted.records_for_item(&item).len(), 2);
    rig.core.shutdown().await;
}

fn spec_audit_request(item: &str, manager: &str, auditors: &[&str]) -> mast_engine::review_dispatch::SpecAuditRequest {
    use mast_engine::review_dispatch::{ReviewerCandidate, SpecAuditRequest};
    SpecAuditRequest {
        project_item_id: item.into(),
        manager_chat_id: manager.into(),
        integrated_sha: "abcdef1".into(),
        spec_text: "REQ-1 orders list.".into(),
        req_ids: vec!["REQ-1".into()],
        diff_range: "base..abcdef1".into(),
        updated_docs: vec![],
        pr_review_evidence: "pr-review: CLEAR".into(),
        implementer_harness: mast_proto::HarnessId::Mock,
        implementer_model: Some("gpt-test".into()),
        candidates: auditors
            .iter()
            .map(|model| ReviewerCandidate { harness: mast_proto::HarnessId::Mock, model: Some((*model).into()) })
            .collect(),
        packet: mast_engine::spec_audit::SpecAuditPacket { window_tokens: 200_000, ..Default::default() },
    }
}

fn audit_model(record: &mast_proto::DispatchRecord) -> Option<String> {
    record.launch.as_ref().and_then(|l| l.config.as_ref()).and_then(|c| c.model.clone())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spec_audit_left_claimed_finishes_its_recorded_launch_and_starts_one_auditor() {
    use mast_proto::DispatchState;
    let rig = rig().await;
    let (manager, item, _worker) = manager_with_worker(&rig, "sc").await;
    let launch = service(&rig);
    let path = rig.root.join("spec-audit-claimed.json");
    let dispatcher = mast_engine::review_dispatch::ReviewDispatcher::new(rig.core.workspace.clone(), launch.clone(), Some(path.clone()));
    let before = all_chats(&rig);
    // The launch claims its inputs and then fails, as a crash would: the record stays Claimed.
    launch.inject_fault(Some(LaunchStep::Validated));
    assert!(dispatcher.dispatch_spec_audit(&spec_audit_request(&item, &manager, &["claude-test"])).await.is_err());
    let records = dispatcher.records_for_item(&item);
    assert_eq!((records.len(), records[0].state.clone()), (1, DispatchState::Claimed));
    // A retry with the same auditor (here after a restart) finishes the
    // recorded launch: the record is not overwritten and one auditor starts.
    let restarted = mast_engine::review_dispatch::ReviewDispatcher::new(rig.core.workspace.clone(), launch.clone(), Some(path));
    let started = restarted.dispatch_spec_audit(&spec_audit_request(&item, &manager, &["claude-test"])).await.unwrap();
    assert!(!started.replayed);
    let records = restarted.records_for_item(&item);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].state, DispatchState::Started { chat_id: started.chat_id.clone() });
    assert_eq!((records[0].attempt, audit_model(&records[0]).as_deref()), (0, Some("claude-test")));
    assert_eq!(all_chats(&rig), before + 1);
    // Once started, the audit is named again even with no independent auditor
    // signed in any more: the pending poll never blocks a running audit.
    let polled = restarted.dispatch_spec_audit(&spec_audit_request(&item, &manager, &[])).await.unwrap();
    assert!(polled.replayed && polled.chat_id == started.chat_id);
    assert_eq!(polled.choice.model.as_deref(), Some("claude-test"));
    assert_eq!(all_chats(&rig), before + 1);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spec_audit_whose_launch_made_a_chat_keeps_its_auditor_after_a_sign_out() {
    use mast_proto::DispatchState;
    let rig = rig().await;
    let (manager, item, _worker) = manager_with_worker(&rig, "sk").await;
    let launch = service(&rig);
    let dispatcher = mast_engine::review_dispatch::ReviewDispatcher::new(rig.core.workspace.clone(), launch.clone(), None);
    let before = all_chats(&rig);
    // The launch made the auditor's chat and then failed before the record saw it.
    launch.inject_fault(Some(LaunchStep::ChatCreated));
    assert!(dispatcher.dispatch_spec_audit(&spec_audit_request(&item, &manager, &["claude-test"])).await.is_err());
    assert_eq!(dispatcher.records_for_item(&item)[0].state, DispatchState::Claimed);
    assert_eq!(all_chats(&rig), before + 1);
    // Its auditor signed out (no candidate at all, so the gates would refuse),
    // but the chat exists: finish that launch, ahead of the gates.
    let started = dispatcher.dispatch_spec_audit(&spec_audit_request(&item, &manager, &[])).await.unwrap();
    assert_eq!(started.choice.model.as_deref(), Some("claude-test"), "the auditor that runs");
    let records = dispatcher.records_for_item(&item);
    assert_eq!((records[0].attempt, audit_model(&records[0]).as_deref()), (0, Some("claude-test")));
    assert_eq!(records[0].state, DispatchState::Started { chat_id: started.chat_id.clone() });
    assert_eq!(all_chats(&rig), before + 1);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_spec_audit_launch_with_no_chat_is_replaced_by_the_auditor_chosen_now() {
    use mast_proto::DispatchState;
    let rig = rig().await;
    let (manager, item, _worker) = manager_with_worker(&rig, "sr").await;
    let launch = service(&rig);
    let path = rig.root.join("spec-audit-replaced.json");
    let dispatcher = mast_engine::review_dispatch::ReviewDispatcher::new(rig.core.workspace.clone(), launch.clone(), Some(path.clone()));
    let before = all_chats(&rig);
    launch.inject_fault(Some(LaunchStep::Validated));
    assert!(dispatcher.dispatch_spec_audit(&spec_audit_request(&item, &manager, &["claude-test"])).await.is_err());
    let first_launch = dispatcher.records_for_item(&item)[0].launch.clone().expect("recorded launch");
    // The recorded auditor signed out and no chat was made: the auditor chosen
    // now replaces the record, under a launch operation of its own.
    let restarted = mast_engine::review_dispatch::ReviewDispatcher::new(rig.core.workspace.clone(), launch.clone(), Some(path));
    let started = restarted.dispatch_spec_audit(&spec_audit_request(&item, &manager, &["claude-other"])).await.unwrap();
    assert!(!started.replayed);
    assert_eq!(started.choice.model.as_deref(), Some("claude-other"), "the auditor that runs");
    let records = restarted.records_for_item(&item);
    assert_eq!(records.len(), 1);
    assert_eq!((records[0].attempt, audit_model(&records[0]).as_deref()), (1, Some("claude-other")));
    assert_eq!(records[0].reviewer.as_ref().and_then(|r| r.model.as_deref()), Some("claude-other"));
    assert_ne!(records[0].launch.as_ref().unwrap().operation_id, first_launch.operation_id);
    assert_eq!(records[0].state, DispatchState::Started { chat_id: started.chat_id.clone() });
    assert_eq!(all_chats(&rig), before + 1);
    // A repeat names that auditor and starts nothing.
    let again = restarted.dispatch_spec_audit(&spec_audit_request(&item, &manager, &["claude-test"])).await.unwrap();
    assert!(again.replayed && again.chat_id == started.chat_id);
    assert_eq!(again.choice.model.as_deref(), Some("claude-other"));
    assert_eq!(all_chats(&rig), before + 1);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_oversized_spec_audit_starts_one_read_only_auditor_per_shard() {
    use mast_engine::review_dispatch::{ReviewerCandidate, SpecAuditRequest};
    use mast_engine::spec_audit::{MatrixRow, SpecAuditPacket};
    use mast_proto::{HarnessId, SandboxLevel};
    let rig = rig().await;
    let (manager, item, _worker) = manager_with_worker(&rig, "sh").await;
    let row = |req: &str, sub: &str| MatrixRow {
        req_id: req.into(),
        subsystem: sub.into(),
        acceptance: "cargo test".into(),
        diff_tokens: 150,
    };
    let spec = "REQ-1 a. REQ-2 b.";
    let request = SpecAuditRequest {
        project_item_id: item.clone(),
        manager_chat_id: manager.clone(),
        integrated_sha: "abcdef1".into(),
        spec_text: spec.into(),
        req_ids: vec!["REQ-1".into(), "REQ-2".into()],
        diff_range: "base..abcdef1".into(),
        updated_docs: vec![],
        pr_review_evidence: "pr-review: CLEAR".into(),
        implementer_harness: HarnessId::Mock,
        implementer_model: Some("gpt-test".into()),
        candidates: vec![ReviewerCandidate { harness: HarnessId::Mock, model: Some("claude-test".into()) }],
        packet: SpecAuditPacket {
            spec_sha256: Some(mast_proto::artifacts::content_hash(spec.as_bytes())),
            window_tokens: 800,
            matrix: vec![row("REQ-1", "a"), row("REQ-2", "b")],
            manifest: vec!["repo:ARCHITECTURE.md: fresh".into()],
            test_logs: "ok 12 passed".into(),
        },
    };
    let dispatcher = records_at(&rig, None);
    let before = all_chats(&rig);
    let started = dispatcher.dispatch_spec_audit_shards(&request).await.unwrap();
    assert_eq!(started.len(), 2);
    assert_ne!(started[0].operation_id, started[1].operation_id);
    assert_eq!(all_chats(&rig), before + 2);
    wait_for(|| turns_with(&rig, "You are the spec auditor").len() == 2, "both auditors' first turns").await;
    let prompts: Vec<String> = turns_with(&rig, "You are the spec auditor").into_iter().map(|t| t.prompt).collect();
    assert!(prompts.iter().any(|p| p.contains("shard 1 of 2") && p.contains("Requirements: REQ-1") && !p.contains("Requirements: REQ-1, REQ-2")));
    assert!(prompts.iter().all(|p| p.contains("specSha256: ") && p.contains("repo:ARCHITECTURE.md: fresh") && p.contains("ok 12 passed")));
    for record in dispatcher.records_for_item(&item) {
        let config = record.launch.as_ref().and_then(|l| l.config.as_ref()).expect("a launch config");
        assert_eq!(config.sandbox, SandboxLevel::ReadOnly);
    }
    // A repeat starts nothing.
    assert!(dispatcher.dispatch_spec_audit_shards(&request).await.unwrap().iter().all(|d| d.replayed));
    assert_eq!(all_chats(&rig), before + 2);
    // The single-auditor entry point refuses a fresh sharded audit before launching any shard.
    let mut fresh = request.clone();
    fresh.integrated_sha = "abcdef2".into();
    assert!(dispatcher.dispatch_spec_audit(&fresh).await.is_err());
    assert_eq!(all_chats(&rig), before + 2, "no shard launched by the single-auditor call");
    // A spec that is not the pinned one is refused before anything starts.
    let mut tampered = request.clone();
    tampered.spec_text = "REQ-1 weakened.".into();
    let error = dispatcher.dispatch_spec_audit_shards(&tampered).await.unwrap_err();
    assert!(matches!(error, mast_engine::review_dispatch::SpecAuditError::Packet(_)), "{error}");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_spec_audit_port_waits_for_reports_then_resolves_one_verdict() {
    use async_trait::async_trait;
    use mast_engine::review_dispatch::{ReviewerCandidate, SpecAuditRequest};
    use mast_engine::spec_audit::{AuditReportSource, ReviewerSpecAuditPort, SpecAuditPort};
    use mast_engine::spec_orchestrator::AuditResult;
    use mast_proto::HarnessId;
    use std::sync::{Arc, Mutex};
    struct Reports(Mutex<Option<String>>);
    #[async_trait]
    impl AuditReportSource for Reports {
        async fn report(&self, _chat: &str) -> Result<Option<String>, String> {
            Ok(self.0.lock().unwrap().clone())
        }
    }
    let rig = rig().await;
    let (manager, item, _worker) = manager_with_worker(&rig, "sp").await;
    let request = |review: &str| SpecAuditRequest {
        project_item_id: item.clone(),
        manager_chat_id: manager.clone(),
        integrated_sha: "abcdef1".into(),
        spec_text: "REQ-1".into(),
        req_ids: vec!["REQ-1".into()],
        diff_range: "base..abcdef1".into(),
        updated_docs: vec![],
        pr_review_evidence: review.into(),
        implementer_harness: HarnessId::Mock,
        implementer_model: Some("gpt-test".into()),
        candidates: vec![ReviewerCandidate { harness: HarnessId::Mock, model: Some("claude-test".into()) }],
        packet: mast_engine::spec_audit::SpecAuditPacket { window_tokens: 200_000, ..Default::default() },
    };
    let reports = Arc::new(Reports(Mutex::new(None)));
    let port = ReviewerSpecAuditPort { dispatcher: Arc::new(records_at(&rig, None)), reports: reports.clone(), living_docs: None };
    let before = all_chats(&rig);
    assert!(matches!(port.audit(request("pr-review: CLEAR")).await.unwrap(), AuditResult::Pending(_)));
    assert!(matches!(port.audit(request("pr-review: CLEAR")).await.unwrap(), AuditResult::Pending(_)));
    assert_eq!(all_chats(&rig), before + 1, "asking again starts no second auditor");
    *reports.0.lock().unwrap() = Some("VERDICT: CLEAR".into());
    match port.audit(request("pr-review: CLEAR")).await.unwrap() {
        AuditResult::Verdict(v) => assert!(v.clear),
        other => panic!("{other:?}"),
    }
    match port.audit(request("pr-review: CHANGES REQUESTED")).await.unwrap() {
        AuditResult::Verdict(v) => assert!(!v.clear && v.gaps[0].starts_with("pr-review:")),
        other => panic!("{other:?}"),
    }
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_spec_audit_reads_the_auditors_own_report_to_parent() {
    use mast_engine::review_dispatch::{ReviewerCandidate, SpecAuditRequest};
    use mast_engine::spec_audit::{ReviewerSpecAuditPort, SpecAuditPort};
    use mast_engine::spec_orchestrator::AuditResult;
    use mast_proto::HarnessId;
    use std::sync::Arc;
    let rig = rig().await;
    let (manager, item, _worker) = manager_with_worker(&rig, "sr").await;
    let request = SpecAuditRequest {
        project_item_id: item.clone(),
        manager_chat_id: manager.clone(),
        integrated_sha: "abcdef2".into(),
        spec_text: "REQ-1".into(),
        req_ids: vec!["REQ-1".into()],
        diff_range: "base..abcdef2".into(),
        updated_docs: vec![],
        pr_review_evidence: "pr-review: CLEAR".into(),
        implementer_harness: HarnessId::Mock,
        implementer_model: Some("gpt-test".into()),
        candidates: vec![ReviewerCandidate { harness: HarnessId::Mock, model: Some("claude-test".into()) }],
        packet: mast_engine::spec_audit::SpecAuditPacket { window_tokens: 200_000, ..Default::default() },
    };
    let wakes = &rig.core.orchestrator_wakes;
    let dispatcher = Arc::new(records_at(&rig, None));
    let port = ReviewerSpecAuditPort { dispatcher: dispatcher.clone(), reports: Arc::new(wakes.latest_reports()), living_docs: None };
    assert!(matches!(port.audit(request.clone()).await.unwrap(), AuditResult::Pending(_)));
    let auditor = dispatcher.dispatch_spec_audit_shards(&request).await.unwrap()[0].chat_id.clone();
    // A progress note is not a verdict: still pending.
    let _ = wakes.report_to_parent(&auditor, "reading the diff").await;
    assert!(matches!(port.audit(request.clone()).await.unwrap(), AuditResult::Pending(_)));
    // The verdict comes from the report as sent, past the parent's 4 KiB cap.
    let long = format!("{}\nVERDICT: CLEAR", "checked.\n".repeat(1_000));
    let _ = wakes.report_to_parent(&auditor, &long).await;
    match port.audit(request.clone()).await.unwrap() {
        AuditResult::Verdict(v) => assert!(v.clear, "{v:?}"),
        other => panic!("{other:?}"),
    }
    // The newest report replaces the last.
    let _ = wakes.report_to_parent(&auditor, "GAP REQ-1: no test\nVERDICT: GAPS").await;
    match port.audit(request).await.unwrap() {
        AuditResult::Verdict(v) => assert_eq!(v.gaps, ["REQ-1: no test"]),
        other => panic!("{other:?}"),
    }
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spec_audit_is_never_started_without_an_independent_family() {
    use mast_engine::review_dispatch::{ReviewerCandidate, SpecAuditError, SpecAuditRequest};
    use mast_proto::HarnessId;
    let rig = rig().await;
    let (manager, item, _worker) = manager_with_worker(&rig, "sb").await;
    let request = |implementer: &str, auditors: &[&str]| SpecAuditRequest {
        project_item_id: item.clone(),
        manager_chat_id: manager.clone(),
        integrated_sha: "abcdef1".into(),
        spec_text: "REQ-1".into(),
        req_ids: vec!["REQ-1".into()],
        diff_range: "base..abcdef1".into(),
        updated_docs: vec![],
        pr_review_evidence: "CLEAR".into(),
        implementer_harness: HarnessId::Mock,
        implementer_model: Some(implementer.into()),
        candidates: auditors
            .iter()
            .map(|m| ReviewerCandidate { harness: HarnessId::Mock, model: Some((*m).into()) })
            .collect(),
        packet: mast_engine::spec_audit::SpecAuditPacket { window_tokens: 200_000, ..Default::default() },
    };
    let dispatcher = records_at(&rig, None);
    let before = all_chats(&rig);
    // Only the implementer's own family is signed in, an unknown family is no
    // proof of independence, and no candidate at all: none starts an auditor.
    for case in [request("gpt-test", &["gpt-other"]), request("gpt-test", &["mystery-model"]), request("gpt-test", &[])] {
        let error = dispatcher.dispatch_spec_audit(&case).await.unwrap_err();
        assert!(matches!(error, SpecAuditError::NoIndependentAuditor(_)), "{error}");
    }
    assert_eq!(all_chats(&rig), before, "no auditor chat");
    assert!(dispatcher.records_for_item(&item).is_empty(), "nothing recorded");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn spec_audit_dispatch_is_refused_while_docs_are_owed() {
    use mast_engine::living_docs::{DocDriftStatus, LivingDocRow, LivingDocStore};
    use mast_engine::review_dispatch::{ReviewerCandidate, SpecAuditError, SpecAuditRequest};
    use mast_proto::HarnessId;
    let rig = rig().await;
    let (manager, item, _worker) = manager_with_worker(&rig, "sd").await;
    let request = SpecAuditRequest {
        project_item_id: item.clone(),
        manager_chat_id: manager.clone(),
        integrated_sha: "abcdef1".into(),
        spec_text: "REQ-1".into(),
        req_ids: vec!["REQ-1".into()],
        diff_range: "base..abcdef1".into(),
        updated_docs: vec![],
        pr_review_evidence: "CLEAR".into(),
        implementer_harness: HarnessId::Mock,
        implementer_model: Some("gpt-test".into()),
        candidates: vec![ReviewerCandidate { harness: HarnessId::Mock, model: Some("claude-test".into()) }],
        packet: mast_engine::spec_audit::SpecAuditPacket { window_tokens: 200_000, ..Default::default() },
    };
    let dir = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(LivingDocStore::open(dir.path()).unwrap());
    store
        .update(&item, |ledger| {
            ledger.rows.push(LivingDocRow {
                doc_id: "repo:docs/mcp.md".into(),
                drift_status: DocDriftStatus::OwedUpdate,
                ..LivingDocRow::default()
            })
        })
        .unwrap();
    let dispatcher = records_at(&rig, None).with_living_docs(Some(store.clone()));
    let before = all_chats(&rig);
    let error = dispatcher.dispatch_spec_audit(&request).await.unwrap_err();
    assert!(matches!(&error, SpecAuditError::DocsOwed(text) if text.contains("repo:docs/mcp.md") && text.contains("no override")), "{error}");
    assert_eq!(all_chats(&rig), before, "no auditor chat while docs are owed");
    // Clearing the debt lets the audit start.
    store.update(&item, |ledger| ledger.rows[0].drift_status = DocDriftStatus::Fresh).unwrap();
    assert!(dispatcher.dispatch_spec_audit(&request).await.is_ok());
    rig.core.shutdown().await;
}

// ---- Coordinator auto hand-off (absolute token limit, quiet point) ----

fn coordinator_nudges(mock: &InstructionMockHarness) -> usize {
    mock.turns().iter().filter(|turn| turn.prompt.contains("for the Coordinator status")).count()
}

async fn set_coordinator_limit(rig: &Rig, tokens: Option<u64>, key: &str) {
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({
        "op": "setCoordinatorHandoffTokens", "spaceId": SPACE, "tokens": tokens, "operationId": key,
    })).await.unwrap();
}

/// A chat on the project's item with one worker it started, past its first turn.
async fn coordinator_with_worker(rig: &Rig, op: &str) -> (String, String) {
    let source = launch(rig, &params(rig, op, "Start coordinating")).await.unwrap().chat_id;
    settle(rig, &source).await;
    let mut worker = params(rig, &format!("{op}-worker"), "Do the work");
    worker.parent_chat_id = Some(source.clone());
    let worker = launch(rig, &worker).await.unwrap().chat_id;
    settle(rig, &worker).await;
    (source, worker)
}

/// Finish one turn of `chat` that ends with `tokens` of a 1M window in use.
async fn finish_turn_at(rig: &Rig, chat: &str, op: &str, tokens: u64, hold_next: Option<&str>) {
    rig.mock.hold_matching(Some(op));
    continue_chat(rig, chat, op, op).await.unwrap();
    wait_for_prompt(rig, op, "the turn to start").await;
    rig.core.doc_host.open(chat).unwrap().doc().update_context_usage(Some(tokens), Some(1_000_000)).unwrap();
    rig.mock.hold_matching(hold_next);
    rig.mock.release();
}

async fn publish_coordinator_status(rig: &Rig, chat: &str, key: &str, body: &str) {
    let lease = rig.core.sessions.agent_tokens().mint(chat, key, SPACE, &rig.core.device_id);
    rig.client.call(mast_proto::agent_tools::TOOL_CALL_METHOD, json!({"token": lease.token(), "tool": "artifact_publish", "arguments": {
        "title": "Coordinator status", "role": "coordinator-status", "content": body, "note": key, "idempotencyKey": key
    }})).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_coordinating_chat_hands_off_at_the_absolute_limit_from_its_status_with_its_workers() {
    let rig = rig().await;
    let (source, worker) = coordinator_with_worker(&rig, "abs-coord").await;
    // The status request is held wherever it lands (its own turn, or steered into
    // the running one) by the pattern, and the limit turn by its `[hold]`, so no
    // pattern is swapped while a turn is starting.
    rig.mock.hold_matching(Some("for the Coordinator status"));
    continue_chat(&rig, &source, "abs-turn", "abs-turn [hold]").await.unwrap();
    wait_for_prompt(&rig, "abs-turn [hold]", "the limit turn to start").await;
    // 250k of a 1M window is 25%: only the absolute limit has fired.
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(250_000), Some(1_000_000)).unwrap();
    rig.mock.release();
    wait_for(|| coordinator_nudges(&rig.mock) == 1, "the status request").await;
    // Published after the request, before its turn ends: newer than the request.
    publish_coordinator_status(&rig, &source, "abs-status", "Updated: now\n\n## Goal\ncoordinator-status-evidence\n").await;
    rig.mock.hold_matching(None);
    rig.mock.release();
    wait_for(|| rig.core.workspace.chat(&source).unwrap().unwrap().archived, "the predecessor to be archived").await;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("coordinator-status-evidence")), "the successor to start from the status").await;
    let successor = rig.core.workspace.chat(&worker).unwrap().unwrap().parent_chat_id.unwrap();
    assert_ne!(successor, source, "the worker now reports to the successor");
    assert_eq!(coordinator_nudges(&rig.mock), 1);
    // The wakes moved too: the worker's report reaches the successor.
    assert_eq!(rig.core.orchestrator_wakes.report_to_parent(&worker, "finished").await.unwrap().parent_chat_id, successor);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chat_with_no_live_workers_is_not_a_coordinator() {
    let rig = rig().await;
    let source = launch(&rig, &params(&rig, "alone", "Start")).await.unwrap().chat_id;
    settle(&rig, &source).await;
    let evaluations = Evaluations::watch(&rig.core, &source);
    finish_turn_at(&rig, &source, "alone-turn", 900_000, None).await;
    evaluations.wait_for_more_than(0, "the turn to be judged").await;
    settle(&rig, &source).await;
    assert!(!rig.core.workspace.chat(&source).unwrap().unwrap().archived);
    assert_eq!(coordinator_nudges(&rig.mock), 0);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_zero_space_limit_leaves_only_the_percentage_rule() {
    let rig = rig().await;
    set_coordinator_limit(&rig, Some(0), "limit-off").await;
    let (source, _worker) = coordinator_with_worker(&rig, "off-coord").await;
    let evaluations = Evaluations::watch(&rig.core, &source);
    finish_turn_at(&rig, &source, "off-turn", 400_000, None).await;
    evaluations.wait_for_more_than(0, "the turn to be judged").await;
    assert_eq!(coordinator_nudges(&rig.mock), 0);
    assert!(!rig.core.workspace.chat(&source).unwrap().unwrap().archived);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_running_command_defers_a_due_hand_off_but_not_a_critical_one() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "quiet-manager", "Start managing")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(source.as_str()), "Manager role").await;
    settle(&rig, &source).await;
    let deferred = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (seen, owner) = (deferred.clone(), source.clone());
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, chat| {
        if event == "handoff_deferred" && chat == owner { seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst); }
        false
    })));
    let command = mast_engine::agent_tools::track_running_command_for_test(&source, "quiet-run");
    // 250k of 1M: the absolute limit is due, not critical.
    finish_turn_at(&rig, &source, "quiet-turn", 250_000, None).await;
    wait_for(|| deferred.load(std::sync::atomic::Ordering::SeqCst) > 0, "the gate to hold the request").await;
    assert_eq!(status_nudges(&rig.mock), 0, "nothing is asked while a command runs");
    drop(command);
    wait_for(|| status_nudges(&rig.mock) == 1, "the status request at the quiet point").await;
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chat_past_the_ceiling_is_handed_off_despite_a_running_command() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "ceiling-manager", "Start managing")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(source.as_str()), "Manager role").await;
    settle(&rig, &source).await;
    let _command = mast_engine::agent_tools::track_running_command_for_test(&source, "ceiling-run");
    finish_turn_at(&rig, &source, "ceiling-turn", 300_000, None).await;
    wait_for(|| manager_chat(&rig).is_some_and(|chat| chat != source), "a hand-off past a running command").await;
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_manager_that_ignores_the_absolute_limit_request_is_still_handed_off() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "ignoring-manager", "Start managing")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(source.as_str()), "Manager role").await;
    settle(&rig, &source).await;
    // A status from before the request: it must not be handed over as current.
    publish_manager_status(&rig.core, &rig.client, &source, "ignoring-old-status").await;
    finish_turn_at(&rig, &source, "ignoring-turn", 250_000, None).await;
    // Exactly one request is made, and it is counted before the successor
    // exists, so only the source's own prompts are in the count.
    wait_for(|| status_nudges(&rig.mock) == 1, "the status request").await;
    wait_for(|| manager_chat(&rig).is_some_and(|chat| chat != source), "the hand-off once the request turn is over").await;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Continue this project")), "the successor's first turn").await;
    assert!(!rig.mock.turns().iter().any(|turn| turn.prompt.contains("checkpoint evidence")), "an older status is never presented as current");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_coordinator_handed_off_past_the_ceiling_names_its_running_commands_and_keeps_its_latest_status() {
    let rig = rig().await;
    let (source, worker) = coordinator_with_worker(&rig, "orphan-coord").await;
    publish_coordinator_status(&rig, &source, "orphan-status", "Updated: now\n\n## Goal\nlatest-evidence\n").await;
    let _command = mast_engine::agent_tools::track_running_command_for_test(&source, "orphan-run");
    // Past the ceiling with no request made: the latest status is all there is.
    finish_turn_at(&rig, &source, "orphan-turn", 300_000, None).await;
    wait_for(|| rig.core.workspace.chat(&source).unwrap().unwrap().archived, "the predecessor to be archived").await;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("latest-evidence") && turn.prompt.contains("run orphan-run")), "the successor's first turn").await;
    assert_ne!(rig.core.workspace.chat(&worker).unwrap().unwrap().parent_chat_id.unwrap(), source);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_coordinator_that_publishes_nothing_new_hands_off_without_its_old_status() {
    let rig = rig().await;
    let (source, worker) = coordinator_with_worker(&rig, "silent-coord").await;
    // A status from an earlier generation of this chat.
    publish_coordinator_status(&rig, &source, "old-status", "Updated: before\n\n## Goal\nstale-evidence\n").await;
    finish_turn_at(&rig, &source, "silent-turn", 250_000, None).await;
    wait_for(|| rig.core.workspace.chat(&source).unwrap().unwrap().archived, "the predecessor to be archived").await;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("published no Coordinator status")), "the successor's first turn").await;
    assert!(!rig.mock.turns().iter().any(|turn| turn.prompt.contains("stale-evidence")), "an older status is never presented as current");
    let successor = rig.core.workspace.chat(&worker).unwrap().unwrap().parent_chat_id.unwrap();
    assert_ne!(successor, source);
    // The wakes moved too: the worker's report reaches the successor.
    assert_eq!(rig.core.orchestrator_wakes.report_to_parent(&worker, "finished").await.unwrap().parent_chat_id, successor);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_workers_status_on_the_same_item_never_seeds_the_successor() {
    let rig = rig().await;
    let (source, worker) = coordinator_with_worker(&rig, "spoof-coord").await;
    // A worker with nothing to coordinate may not publish a Coordinator status.
    let lease = rig.core.sessions.agent_tokens().mint(&worker, "spoof-refused", SPACE, &rig.core.device_id);
    let refused = rig.client.call(mast_proto::agent_tools::TOOL_CALL_METHOD, json!({"token": lease.token(), "tool": "artifact_publish", "arguments": {
        "title": "Coordinator status", "role": "coordinator-status", "content": "spoof-evidence", "note": "x", "idempotencyKey": "spoof-refused"
    }})).await;
    assert!(refused.is_err(), "a chat with no workers and no role is not a coordinator");
    // The role is never taken from a file publish, even by the coordinator.
    let lease = rig.core.sessions.agent_tokens().mint(&source, "spoof-path", SPACE, &rig.core.device_id);
    let by_path = rig.client.call(mast_proto::agent_tools::TOOL_CALL_METHOD, json!({"token": lease.token(), "tool": "artifact_publish", "arguments": {
        "path": "status.md", "title": "Other title", "role": "coordinator-status", "note": "x", "idempotencyKey": "spoof-path"
    }})).await;
    assert!(by_path.is_err(), "the coordinator-status role needs inline content");
    // One that does coordinate may, on the same item, and the artifact is shared.
    let mut sub = params(&rig, "spoof-sub", "Sub work");
    sub.parent_chat_id = Some(worker.clone());
    let sub = launch(&rig, &sub).await.unwrap().chat_id;
    settle(&rig, &sub).await;
    publish_coordinator_status(&rig, &worker, "spoof-status", "Updated: now\n\n## Goal\nspoof-evidence\n").await;
    finish_turn_at(&rig, &source, "spoof-turn", 300_000, None).await;
    wait_for(|| rig.core.workspace.chat(&source).unwrap().unwrap().archived, "the predecessor to be archived").await;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("published no Coordinator status")), "the successor's first turn").await;
    assert!(!rig.mock.turns().iter().any(|turn| turn.prompt.contains("spoof-evidence")), "only the source's own status seeds its successor");
    rig.core.shutdown().await;
}

// ---- Manager controls: Use Existing Chat (`AdoptManagerChat`) ----

async fn adopt(rig: &Rig, project: &str, chat: &str, op: &str) -> Result<Value, String> {
    rig.client
        .call(methods::ADOPT_MANAGER_CHAT, json!({ "projectItemId": project, "chatId": chat, "operationId": op }))
        .await
        .map_err(|e| e.to_string())
}

fn adopt_params(project: &str, chat: &str) -> mast_proto::AdoptManagerChatParams {
    mast_proto::AdoptManagerChatParams { project_item_id: project.into(), chat_id: chat.into(), operation_id: "adopt-op".into(), target_device_id: None, role: None }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retried_roleless_hand_off_keeps_its_coordinator_role_after_the_successor_becomes_the_manager() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &params(&rig, "rl-source", "Coordinate this")).await.unwrap().chat_id;
    let request = json!({ "chatId": source, "summary": "Keep coordinating", "operationId": "rl-ho", "archive": true });
    let successor = derive_id("rl-ho", roles::CHAT);
    let first = rig.client.call(methods::HAND_OFF_ORCHESTRATOR, request.clone()).await.unwrap();
    assert_eq!(first["chatId"], successor.as_str());
    // The successor later takes the project's vacant Manager slot.
    adopt(&rig, &rig.item, &successor, "rl-adopt").await.unwrap();
    assert_eq!(manager_chat(&rig).as_deref(), Some(successor.as_str()));
    // A retry of the original hand-off still names the coordinator role its
    // first attempt did, so its inputs match and it replays.
    let again = rig.client.call(methods::HAND_OFF_ORCHESTRATOR, request).await.expect("the retry replays");
    assert_eq!(again["chatId"], successor.as_str());
    assert_eq!(rig.core.workspace.read_chats().unwrap().iter().filter(|chat| chat.id == successor).count(), 1);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn adopting_an_existing_chat_fills_a_vacant_slot_once_and_refuses_a_second_holder() {
    let rig = rig().await;
    mark_project(&rig).await;
    let first = launch(&rig, &params(&rig, "adopt-first", "Existing chat one")).await.unwrap().chat_id;
    let second = launch(&rig, &params(&rig, "adopt-second", "Existing chat two")).await.unwrap().chat_id;
    let reply = adopt(&rig, &rig.item, &first, "adopt-1").await.unwrap();
    assert_eq!(reply["replayed"], false);
    assert_eq!(reply["role"]["currentChatId"], first.as_str());
    assert_eq!(reply["role"]["chain"], json!([first]));
    assert_eq!(manager_chat(&rig).as_deref(), Some(first.as_str()));
    // A retry or a second click succeeds without change.
    let again = adopt(&rig, &rig.item, &first, "adopt-1").await.unwrap();
    assert_eq!(again["replayed"], true);
    assert_eq!(rig.core.workspace.standing_role(mast_proto::StandingRoleKind::Manager, &rig.item).unwrap().chain, [first.clone()]);
    // A live holder is replaced by a hand-off, never by adoption.
    let error = adopt(&rig, &rig.item, &second, "adopt-2").await.unwrap_err();
    assert!(error.contains("rotate"), "{error}");
    assert_eq!(manager_chat(&rig).as_deref(), Some(first.as_str()));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn adopting_refuses_a_non_project_a_worker_a_role_chat_and_a_missing_chat() {
    let rig = rig().await;
    mark_project(&rig).await;
    rig.client.call(methods::MUTATE, json!({"op":"createChat", "chatId":"parent", "spaceId":SPACE, "deviceId":DEVICE})).await.unwrap();
    let mut worker = params(&rig, "adopt-worker", "A worker");
    worker.parent_chat_id = Some("parent".into());
    let worker = launch(&rig, &worker).await.unwrap().chat_id;
    let ordinary = launch(&rig, &params(&rig, "adopt-ordinary", "An ordinary chat")).await.unwrap().chat_id;
    assert!(adopt(&rig, &rig.item, &worker, "w").await.unwrap_err().contains("ordinary chat"));
    assert!(adopt(&rig, &rig.item, "no-such-chat", "m").await.unwrap_err().contains("does not exist"));
    // An item that is not a project has no Manager slot.
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({ "op": "createWorkItem", "spaceId": SPACE, "title": "Plain", "operationId": "adopt-plain" })).await.unwrap();
    let plain = derive_id("adopt-plain", roles::ITEM);
    assert!(adopt(&rig, &plain, &ordinary, "p").await.unwrap_err().contains("only a project"));
    // A chat that holds another project's Manager role cannot take this slot too.
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({ "op": "createWorkItem", "spaceId": SPACE, "title": "Other project", "operationId": "adopt-other" })).await.unwrap();
    let other = derive_id("adopt-other", roles::ITEM);
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({ "op": "updateWorkItem", "workItemId": other, "changes": { "isProject": true }, "operationId": "adopt-mark-other" })).await.unwrap();
    adopt(&rig, &other, &ordinary, "o").await.unwrap();
    assert!(adopt(&rig, &rig.item, &ordinary, "o2").await.unwrap_err().contains("ordinary chat"));
    assert_eq!(manager_chat(&rig), None);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_manager_of_an_enclosing_project_may_adopt_for_a_descendant() {
    use mast_engine::manager_controls::{Actor, adopt_manager_chat};
    let rig = rig().await;
    mark_project(&rig).await;
    // A descendant project inside `rig.item`.
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({ "op": "createWorkItem", "spaceId": SPACE, "title": "Child project", "parentWorkItemId": rig.item, "operationId": "adopt-child" })).await.unwrap();
    let child = derive_id("adopt-child", roles::ITEM);
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({ "op": "updateWorkItem", "workItemId": child, "changes": { "isProject": true }, "operationId": "adopt-mark-child" })).await.unwrap();
    // An unrelated project with its own Manager.
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({ "op": "createWorkItem", "spaceId": SPACE, "title": "Unrelated", "operationId": "adopt-unrelated" })).await.unwrap();
    let unrelated = derive_id("adopt-unrelated", roles::ITEM);
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({ "op": "updateWorkItem", "workItemId": unrelated, "changes": { "isProject": true }, "operationId": "adopt-mark-unrelated" })).await.unwrap();
    let parent_manager = launch(&rig, &manager_params(&rig, "adopt-parent-manager", "Parent manager")).await.unwrap().chat_id;
    let mut other = manager_params(&rig, "adopt-unrelated-manager", "Unrelated manager");
    other.work_item_id = unrelated.clone();
    let unrelated_manager = launch(&rig, &other).await.unwrap().chat_id;
    let target = launch(&rig, &params(&rig, "adopt-target", "Chat for the child slot")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(parent_manager.as_str()), "parent Manager role").await;
    let outline = mast_engine::work_outline::WorkOutlineService::new(rig.core.workspace.clone());
    let ask = |actor: Actor<'_>, project: &str, chat: &str| adopt_manager_chat(&rig.core.workspace, &outline, actor, &adopt_params(project, chat));
    // Refused: an ordinary chat, a Manager of an unrelated project, and a Manager for its own slot.
    for caller in [target.as_str(), unrelated_manager.as_str()] {
        assert_eq!(ask(Actor::Chat(caller), &child, &target).unwrap_err(), mast_proto::AdoptRefusal::NotAncestor, "{caller}");
    }
    assert_eq!(ask(Actor::Chat(&parent_manager), &rig.item, &target).unwrap_err(), mast_proto::AdoptRefusal::NotAncestor);
    assert!(rig.core.workspace.standing_role(mast_proto::StandingRoleKind::Manager, &child).and_then(|role| role.current_chat_id).is_none());
    // Refused for the enclosing Manager: an unparented, unassigned chat of the Space, and a chat
    // of another project. Allowed: the Manager's own child, which keeps it as its parent.
    rig.core.workspace.create_chat("adopt-loose", Some(SPACE), None, None, None).unwrap();
    assert_eq!(ask(Actor::Chat(&parent_manager), &child, "adopt-loose").unwrap_err(), mast_proto::AdoptRefusal::NotInCallerScope);
    let mut elsewhere = params(&rig, "adopt-elsewhere", "Chat of another project");
    elsewhere.work_item_id = unrelated.clone();
    let elsewhere = launch(&rig, &elsewhere).await.unwrap().chat_id;
    assert_eq!(ask(Actor::Chat(&parent_manager), &child, &elsewhere).unwrap_err(), mast_proto::AdoptRefusal::NotInCallerScope);
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({ "op": "createWorkItem", "spaceId": SPACE, "title": "Second child project", "parentWorkItemId": rig.item, "operationId": "adopt-child-2" })).await.unwrap();
    let child_2 = derive_id("adopt-child-2", roles::ITEM);
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({ "op": "updateWorkItem", "workItemId": child_2, "changes": { "isProject": true }, "operationId": "adopt-mark-child-2" })).await.unwrap();
    // A chat hosted on another device is adopted from there, never written here by a Manager.
    rig.core.workspace.create_chat_with_parent("adopt-remote", Some(SPACE), None, None, None, Some(parent_manager.clone())).unwrap();
    let local = rig.core.workspace.chat("adopt-remote").unwrap().unwrap();
    rig.core.workspace.import_chat_row(&mast_proto::Chat { device_id: "other-device".into(), ..local }).unwrap();
    assert!(matches!(ask(Actor::Chat(&parent_manager), &child_2, "adopt-remote").unwrap_err(), mast_proto::AdoptRefusal::Other(m) if m.contains("another device")));
    assert!(rig.core.workspace.standing_role(mast_proto::StandingRoleKind::Manager, &child_2).and_then(|role| role.current_chat_id).is_none());
    rig.core.workspace.create_chat_with_parent("adopt-own-child", Some(SPACE), None, None, None, Some(parent_manager.clone())).unwrap();
    let reply = ask(Actor::Chat(&parent_manager), &child_2, "adopt-own-child").unwrap();
    assert_eq!(reply.role.current_chat_id.as_deref(), Some("adopt-own-child"));
    assert_eq!(rig.core.workspace.chat("adopt-own-child").unwrap().unwrap().parent_chat_id.as_deref(), Some(parent_manager.as_str()));
    // Allowed: the enclosing project's Manager, and the user.
    let reply = ask(Actor::Chat(&parent_manager), &child, &target).unwrap();
    assert!(!reply.replayed);
    assert_eq!(reply.role.current_chat_id.as_deref(), Some(target.as_str()));
    // The adopting Manager becomes the parent of a chat that had none.
    assert_eq!(rig.core.workspace.chat(&target).unwrap().unwrap().parent_chat_id.as_deref(), Some(parent_manager.as_str()));
    // A retry repairs a parent write that did not happen.
    assert!(rig.core.workspace.set_chat_parent(&target, None, "test", 1).unwrap());
    assert!(ask(Actor::Chat(&parent_manager), &child, &target).unwrap().replayed);
    assert_eq!(rig.core.workspace.chat(&target).unwrap().unwrap().parent_chat_id.as_deref(), Some(parent_manager.as_str()));
    assert!(ask(Actor::User, &child, &target).unwrap().replayed);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn adopting_an_assigned_worker_moves_its_assignment_to_the_project() {
    use mast_engine::manager_controls::{Actor, adopt_manager_chat};
    let rig = rig().await;
    mark_project(&rig).await;
    let manager = launch(&rig, &manager_params(&rig, "aw-manager", "Manager")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(manager.as_str()), "Manager role").await;
    let child = child_project(&rig, "aw-child").await;
    // The Manager's Worker on a task item of its project.
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({ "op": "createWorkItem", "spaceId": SPACE, "title": "Task", "parentWorkItemId": rig.item, "operationId": "aw-task" })).await.unwrap();
    let task = derive_id("aw-task", roles::ITEM);
    let mut worker = params(&rig, "aw-worker", "Do the task");
    worker.work_item_id = task.clone();
    worker.parent_chat_id = Some(manager.clone());
    let worker = launch(&rig, &worker).await.unwrap().chat_id;
    assert_eq!(rig.core.workspace.chat_assigned_work_item(&worker, SPACE).as_deref(), Some(task.as_str()));
    let outline = mast_engine::work_outline::WorkOutlineService::new(rig.core.workspace.clone());
    let ask = |op: &str| adopt_manager_chat(&rig.core.workspace, &outline, Actor::Chat(&manager), &mast_proto::AdoptManagerChatParams { operation_id: op.into(), ..adopt_params(&child, &worker) });
    assert!(!ask("aw-adopt").unwrap().replayed);
    // It no longer holds the Worker's item: it sits on the project it manages.
    assert_eq!(rig.core.workspace.chat_assigned_work_item(&worker, SPACE).as_deref(), Some(child.as_str()));
    assert_eq!(rig.core.workspace.chat(&worker).unwrap().unwrap().parent_chat_id.as_deref(), Some(manager.as_str()));
    // A retry with another operationId replays and leaves it there.
    assert!(ask("aw-adopt-again").unwrap().replayed);
    assert_eq!(rig.core.workspace.chat_assigned_work_item(&worker, SPACE).as_deref(), Some(child.as_str()));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_manager_started_by_a_chat_keeps_that_chat_as_its_parent() {
    let rig = rig().await;
    mark_project(&rig).await;
    rig.client.call(methods::MUTATE, json!({"op":"createChat", "chatId":"above", "spaceId":SPACE, "deviceId":DEVICE})).await.unwrap();
    let mut started = manager_params(&rig, "keeps-parent", "Manage this project");
    started.parent_chat_id = Some("above".into());
    let chat = launch(&rig, &started).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(chat.as_str()), "Manager role").await;
    assert_eq!(rig.core.workspace.chat(&chat).unwrap().unwrap().parent_chat_id.as_deref(), Some("above"));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_manager_started_from_the_ui_has_no_parent() {
    let rig = rig().await;
    mark_project(&rig).await;
    let chat = launch(&rig, &manager_params(&rig, "ui-manager", "Manage this project")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(chat.as_str()), "Manager role").await;
    assert_eq!(rig.core.workspace.chat(&chat).unwrap().unwrap().parent_chat_id, None);
    rig.core.shutdown().await;
}

fn reparent_params(chat: &str, parent: Option<&str>, op: &str) -> mast_proto::ReparentChatParams {
    mast_proto::ReparentChatParams { chat_id: chat.into(), parent_chat_id: parent.map(Into::into), operation_id: op.into(), target_device_id: None }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_user_reparents_a_chat_replays_a_retry_and_refuses_a_cycle() {
    use mast_engine::manager_controls::{Actor, reparent_chat};
    let rig = rig().await;
    mark_project(&rig).await;
    let a = launch(&rig, &params(&rig, "rp-a", "Chat a")).await.unwrap().chat_id;
    let b = launch(&rig, &params(&rig, "rp-b", "Chat b")).await.unwrap().chat_id;
    let outline = mast_engine::work_outline::WorkOutlineService::new(rig.core.workspace.clone());
    let ask = |chat: &str, parent: Option<&str>, op: &str| reparent_chat(&rig.core.workspace, &outline, Actor::User, &reparent_params(chat, parent, op));
    assert!(!ask(&b, Some(&a), "rp-1").unwrap().replayed);
    assert_eq!(rig.core.workspace.chat(&b).unwrap().unwrap().parent_chat_id.as_deref(), Some(a.as_str()));
    assert!(ask(&b, Some(&a), "rp-1").unwrap().replayed);
    // a under its own child b would close a loop; so would a under itself.
    assert!(matches!(ask(&a, Some(&b), "rp-2").unwrap_err(), mast_proto::ReparentRefusal::Other(m) if m.contains("cycle")));
    assert!(ask(&a, Some(&a), "rp-3").is_err());
    assert!(matches!(ask("no-such-chat", Some(&a), "rp-4").unwrap_err(), mast_proto::ReparentRefusal::ChatMissing));
    assert!(!ask(&b, None, "rp-5").unwrap().replayed);
    assert_eq!(rig.core.workspace.chat(&b).unwrap().unwrap().parent_chat_id, None);
    // A chat hosted on another device is moved by that device, never written here.
    rig.core.workspace.create_chat_with_parent("rp-remote", Some(SPACE), None, None, None, None).unwrap();
    let local = rig.core.workspace.chat("rp-remote").unwrap().unwrap();
    rig.core.workspace.import_chat_row(&mast_proto::Chat { device_id: "other-device".into(), ..local }).unwrap();
    assert!(matches!(ask("rp-remote", Some(&a), "rp-6").unwrap_err(), mast_proto::ReparentRefusal::Other(m) if m.contains("another device")));
    assert_eq!(rig.core.workspace.chat("rp-remote").unwrap().unwrap().parent_chat_id, None);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_manager_reparents_only_chats_inside_its_project_under_itself_or_a_project_chat() {
    use mast_engine::manager_controls::{Actor, reparent_chat};
    let rig = rig().await;
    mark_project(&rig).await;
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({ "op": "createWorkItem", "spaceId": SPACE, "title": "Unrelated", "operationId": "rp-unrelated" })).await.unwrap();
    let unrelated = derive_id("rp-unrelated", roles::ITEM);
    let manager = launch(&rig, &manager_params(&rig, "rp-manager", "Manager")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(manager.as_str()), "Manager role").await;
    let inside_a = launch(&rig, &params(&rig, "rp-in-a", "Inside a")).await.unwrap().chat_id;
    let inside_b = launch(&rig, &params(&rig, "rp-in-b", "Inside b")).await.unwrap().chat_id;
    let mut elsewhere = params(&rig, "rp-out", "Outside");
    elsewhere.work_item_id = unrelated;
    let outside = launch(&rig, &elsewhere).await.unwrap().chat_id;
    let outline = mast_engine::work_outline::WorkOutlineService::new(rig.core.workspace.clone());
    let ask = |actor: Actor<'_>, chat: &str, parent: Option<&str>, op: &str| reparent_chat(&rig.core.workspace, &outline, actor, &reparent_params(chat, parent, op));
    let denied = |r: Result<mast_proto::ReparentChatReply, mast_proto::ReparentRefusal>| assert_eq!(r.unwrap_err(), mast_proto::ReparentRefusal::NotInScope);
    // Refused: a chat outside the project, a parent outside it, an ordinary chat as the caller,
    // detaching, and the Manager moving itself.
    denied(ask(Actor::Chat(&manager), &outside, Some(&manager), "m1"));
    denied(ask(Actor::Chat(&manager), &inside_a, Some(&outside), "m2"));
    denied(ask(Actor::Chat(&inside_a), &inside_b, Some(&inside_a), "m3"));
    denied(ask(Actor::Chat(&manager), &inside_a, None, "m4"));
    denied(ask(Actor::Chat(&manager), &manager, Some(&inside_a), "m5"));
    // Allowed: under itself, and under another chat of the project.
    assert!(!ask(Actor::Chat(&manager), &inside_a, Some(&manager), "m6").unwrap().replayed);
    assert!(!ask(Actor::Chat(&manager), &inside_b, Some(&inside_a), "m7").unwrap().replayed);
    assert_eq!(rig.core.workspace.chat(&inside_b).unwrap().unwrap().parent_chat_id.as_deref(), Some(inside_a.as_str()));
    // A cycle is still refused for a Manager.
    assert!(ask(Actor::Chat(&manager), &inside_a, Some(&inside_b), "m8").is_err());
    // A Lead moves only under a Manager (or the Manager moving it), never under a worker,
    // whoever asks.
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({ "op": "createWorkItem", "spaceId": SPACE, "title": "Lead item", "parentWorkItemId": rig.item, "operationId": "rp-lead-item" })).await.unwrap();
    let lead_item = derive_id("rp-lead-item", roles::ITEM);
    let lead = launch(&rig, &params(&rig, "rp-lead", "Lead")).await.unwrap().chat_id;
    rig.core.workspace.adopt_standing_role(mast_proto::StandingRoleKind::Lead, &lead_item, &lead, &[]).unwrap();
    let under_worker = |r: Result<mast_proto::ReparentChatReply, mast_proto::ReparentRefusal>| assert_eq!(r.unwrap_err(), mast_proto::ReparentRefusal::RoleNeedsManagerParent);
    under_worker(ask(Actor::Chat(&manager), &lead, Some(&inside_a), "m9"));
    under_worker(ask(Actor::User, &lead, Some(&inside_a), "m10"));
    assert_eq!(rig.core.workspace.chat(&lead).unwrap().unwrap().parent_chat_id, None);
    assert!(!ask(Actor::Chat(&manager), &lead, Some(&manager), "m11").unwrap().replayed);
    assert!(!ask(Actor::User, &lead, None, "m12").unwrap().replayed);
    assert!(!ask(Actor::User, &lead, Some(&manager), "m13").unwrap().replayed);
    rig.core.shutdown().await;
}

/// A Manager that holds two instruction-only notes when its context fills, and
/// the successor the automatic hand-off creates.
async fn manager_handoff_with_held_rows(rig: &Rig) -> (String, String) {
    mark_project(rig).await;
    let source = launch(rig, &manager_params(rig, "held-manager", "Initial project priority")).await.unwrap().chat_id;
    wait_for(|| manager_chat(rig).as_deref() == Some(source.as_str()), "Manager role").await;
    settle(rig, &source).await;
    rig.mock.hold_matching(Some("Recent decision context"));
    rig.client.call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, json!({ "chatId": source, "prompt": { "text": "Recent decision context" }, "operationId": "held-turn" })).await.unwrap();
    // The harness has the turn's prompt: a chat shows a turn in flight before
    // it takes the message off its queue, and held notes queued in that gap
    // are delivered with the work instead of staying held.
    wait_for_prompt(rig, "Recent decision context", "threshold turn start").await;
    for (id, text) in [("held-1", "held one"), ("held-2", "held two")] {
        rig.core.doc_host.hold_message(&source, id, text, "peer-chat").await.unwrap();
    }
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    rig.mock.hold_matching(None);
    rig.mock.release();
    wait_for(|| manager_chat(rig).is_some_and(|chat| chat != source), "automatic successor").await;
    (source.clone(), manager_chat(rig).unwrap())
}

fn held_queue_ids(rig: &Rig, chat: &str) -> Vec<String> {
    rig.core.doc_host.open(chat).unwrap().doc().read_queue().unwrap().into_iter().map(|row| row.id).collect()
}

/// H11
#[tokio::test(flavor = "multi_thread")]
async fn a_successor_takes_each_held_row_exactly_once() {
    let rig = rig().await;
    let (source, successor) = manager_handoff_with_held_rows(&rig).await;
    // The forward saves the successor's copy before it removes the source's rows.
    wait_for(|| held_queue_ids(&rig,&successor) == ["held-1", "held-2"] && held_queue_ids(&rig,&source).is_empty(),
        "the held rows to move to the successor").await;
    let rows = rig.core.doc_host.open(&successor).unwrap().doc().read_queue().unwrap();
    assert!(rows.iter().all(|row| matches!(row.delivery_gate, Some(mast_doc::QueueDeliveryGate::HeldUntilWork { .. }))));
    assert_eq!(rows.iter().map(|row| row.text.as_str()).collect::<Vec<_>>(), ["held one", "held two"], "not wrapped in any answer-now text");
    assert!(held_queue_ids(&rig,&source).is_empty());
    // Another sweep of the predecessor adds nothing.
    let handle = rig.core.doc_host.open(&source).unwrap();
    rig.core.doc_host.drain_queue(&handle).await;
    rig.core.doc_host.drain_queue(&handle).await;
    assert_eq!(held_queue_ids(&rig,&successor), ["held-1", "held-2"]);
    assert!(held_queue_ids(&rig,&source).is_empty());
    rig.core.shutdown().await;
}

/// H11
#[tokio::test(flavor = "multi_thread")]
async fn a_forwarded_held_row_does_not_wake_the_successor() {
    let rig = rig().await;
    let (source, successor) = manager_handoff_with_held_rows(&rig).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while held_queue_ids(&rig,&successor) != ["held-1", "held-2"] {
        assert!(tokio::time::Instant::now() < deadline, "the held rows at the successor: successor queue {:?}, source queue {:?}, successor entries {:?}, source entries {:?}",
            held_queue_ids(&rig, &successor), held_queue_ids(&rig, &source),
            rig.core.doc_host.open(&successor).unwrap().doc().read_entries().unwrap().iter().map(|entry| entry.id.clone()).collect::<Vec<_>>(),
            rig.core.doc_host.open(&source).unwrap().doc().read_entries().unwrap().iter().map(|entry| entry.id.clone()).collect::<Vec<_>>());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while rig.core.sessions.turn_in_flight(&successor) {
        assert!(tokio::time::Instant::now() < deadline, "successor did not settle");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!rig.mock.turns().iter().any(|turn| turn.prompt.contains("held one") || turn.prompt.contains("held two")));
    assert_eq!(held_queue_ids(&rig,&successor), ["held-1", "held-2"]);
    rig.core.shutdown().await;
}

/// Held rows reach a successor that had a command pending when the
/// predecessor's queue was forwarded. `kick`: the successor's command drain
/// wakes the predecessor (the backoff is off). Otherwise the kick is lost and
/// the capped backoff alone moves the rows.
async fn held_rows_follow_a_pending_successor(kick: bool) {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let rig = rig().await;
    let (source, successor) = handed_off_manager(&rig, if kick { "kicked" } else { "lost-kick" }).await;
    let (holding, waited) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicBool::new(false)));
    let (hold, wait, target) = (holding.clone(), waited.clone(), successor.clone());
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, chat| match event {
        // The successor's next command stays pending until the test lets it run.
        "hold_command_drain" => chat == target && hold.load(SeqCst),
        "queue_forward_waits" => { wait.store(true, SeqCst); false }
        "drop_forward_kick" => !kick,
        "no_forward_backoff" => kick,
        _ => false,
    })));
    queue_run(&rig, &successor, "pending successor command", &rig.repo.to_string_lossy());
    // Left on the predecessor (`hold_message` would route them to the successor).
    let source_handle = rig.core.doc_host.open(&source).unwrap();
    for (id, text) in [("held-1", "held one"), ("held-2", "held two")] {
        source_handle.doc().push_queued(&mast_doc::QueuedMessage {
            delivery_gate: Some(mast_doc::QueueDeliveryGate::HeldUntilWork { since_ms: 1 }),
            source_chat_id: Some("peer-chat".into()),
            hold_for_turn_end: false,
            ..left_behind(id, text)
        }).unwrap();
    }
    rig.core.doc_host.drain_queue(&source_handle).await;
    wait_for(|| waited.load(SeqCst), "the forward to wait for the successor's command").await;
    assert!(held_queue_ids(&rig, &successor).is_empty(), "nothing moves while its command is pending: {:?}",
        rig.core.doc_host.open(&successor).unwrap().doc().read_commands().unwrap().iter()
            .map(|command| (command.id.clone(), command.status, command.resolution.clone())).collect::<Vec<_>>());
    holding.store(false, SeqCst);
    rig.core.doc_host.drain_commands(&rig.core.doc_host.open(&successor).unwrap()).await;
    wait_for(|| held_queue_ids(&rig, &successor) == ["held-1", "held-2"] && held_queue_ids(&rig, &source).is_empty(),
        "the held rows to move to the successor").await;
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_successors_first_command_kicks_the_held_rows_forward() {
    held_rows_follow_a_pending_successor(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_kick_still_moves_the_held_rows_on_the_capped_backoff() {
    held_rows_follow_a_pending_successor(false).await;
}

// ---------------------------------------------------------------------------
// Hand-off termination: after takeover only the successor can act
// (docs/internal/handoff/handoff-termination-expected-outcomes.md)
// ---------------------------------------------------------------------------

async fn call_tool(rig: &Rig, token: &str, name: &str, arguments: Value) -> Result<Value, String> {
    rig.client
        .call(
            mast_proto::agent_tools::TOOL_CALL_METHOD,
            json!({ "token": token, "tool": name, "arguments": arguments }),
        )
        .await
        .map_err(|e| e.to_string())
}

/// A chat with no role, past its first turn and in the middle of a second one
/// the mock holds until the chat is interrupted.
async fn chat_mid_turn(rig: &Rig, name: &str) -> String {
    let chat = launch(rig, &params(rig, name, "Start")).await.unwrap().chat_id;
    settle(rig, &chat).await;
    let busy = format!("{name}-busy");
    rig.mock.hold_matching(Some(&busy));
    continue_chat(rig, &chat, &busy, &busy).await.unwrap();
    // The harness has the prompt too: a stop that beats it on a loaded host
    // would end a turn the mock never saw.
    wait_for(|| rig.core.sessions.turn_in_flight(&chat) && mock_turns_with(&rig.mock, &busy) == 1, "the turn to start").await;
    chat
}

/// The chat hands itself off with the tool and returns the successor.
async fn hand_off_by_tool(rig: &Rig, token: &str, summary: &str, key: &str) -> String {
    let reply = call_tool(rig, token, "hand_off_orchestrator", json!({ "summary": summary, "idempotencyKey": key }))
        .await
        .unwrap();
    reply["chatId"].as_str().unwrap().to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn explicit_hand_off_ends_the_predecessors_running_turn() {
    let rig = rig().await;
    let source = chat_mid_turn(&rig, "ends").await;
    let lease = rig.core.sessions.agent_tokens().mint(&source, "ends-key", SPACE, &rig.core.device_id);
    let successor = hand_off_by_tool(&rig, lease.token(), "Continue ends", "ends-key").await;
    wait_for(|| !rig.core.sessions.turn_in_flight(&source), "the predecessor's turn to end").await;
    assert!(rig.core.workspace.chat(&source).unwrap().unwrap().archived);
    assert_eq!(rig.core.workspace.superseded_by(&source).as_deref(), Some(successor.as_str()));
    assert!(rig.core.sessions.interrupted_runs().iter().all(|run| run.chat_id != source), "nothing left to resume it");
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Continue ends")), "the successor's first turn").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!rig.core.sessions.turn_in_flight(&source), "nothing revived the predecessor");
    assert_eq!(mock_turns_with(&rig.mock, "ends-busy"), 1);
    rig.mock.release();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_admitted_before_the_commit_finishes_and_one_after_is_refused() {
    let rig = rig().await;
    let source = chat_mid_turn(&rig, "admit").await;
    let lease = rig.core.sessions.agent_tokens().mint(&source, "admit-key", SPACE, &rig.core.device_id);
    call_tool(&rig, lease.token(), "work_outline_read_current", json!({})).await.unwrap();
    let successor = hand_off_by_tool(&rig, lease.token(), "Continue admit", "admit-key").await;
    wait_for(|| !rig.core.sessions.turn_in_flight(&source), "the predecessor's turn to end").await;
    for (tool, arguments) in [
        ("work_outline_read_current", json!({})),
        ("work_outline_create_child", json!({ "title": "Late child item", "idempotencyKey": "late-child" })),
        ("send_message", json!({ "chat": successor, "text": "Late word", "mode": "queue" })),
    ] {
        let refused = call_tool(&rig, lease.token(), tool, arguments).await.unwrap_err();
        assert!(refused.contains("handed off"), "{tool}: {refused}");
    }
    // A child a call admitted before the commit made under the predecessor is
    // moved to the successor when the hand-off's termination runs again.
    rig.client.call(methods::MUTATE, json!({ "op": "createChat", "chatId": "late-child-chat", "spaceId": SPACE,
        "deviceId": rig.core.device_id, "parentChatId": source })).await.unwrap();
    hand_off_by_tool(&rig, lease.token(), "Continue admit", "admit-key").await;
    wait_for(
        || rig.core.workspace.chat("late-child-chat").unwrap().unwrap().parent_chat_id.as_deref() == Some(successor.as_str()),
        "the late child under the successor",
    ).await;
    rig.mock.release();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn queued_and_late_messages_for_a_superseded_chat_go_to_the_successor() {
    let rig = rig().await;
    let source = launch(&rig, &params(&rig, "queued", "Start")).await.unwrap().chat_id;
    settle(&rig, &source).await;
    let lease = rig.core.sessions.agent_tokens().mint(&source, "queued-key", SPACE, &rig.core.device_id);
    let successor = hand_off_by_tool(&rig, lease.token(), "Continue queued", "queued-key").await;
    // A row another device wrote while offline merges in after the hand-off.
    rig.core.doc_host.open(&source).unwrap().doc()
        .push_queued(&left_behind("late-row", "Late synced question")).unwrap();
    wait_for(|| entries_with(&rig.core, &successor, "late-row") == 1, "the late row at the successor").await;
    assert_eq!(entries_with(&rig.core, &source, "late-row"), 0);
    assert!(queue_ids(&rig.core, &source).is_empty());
    // A send addressed to the predecessor is delivered to the successor and
    // neither un-archives nor runs the predecessor.
    rig.client.call(methods::QUEUE_MESSAGE, json!({
        "chatId": source, "messageId": "send-after", "text": "Sent after the hand-off",
        "attachments": [], "holdForTurnEnd": true,
    })).await.unwrap();
    wait_for(|| entries_with(&rig.core, &successor, "send-after") == 1, "the send at the successor").await;
    assert_eq!(entries_with(&rig.core, &source, "send-after"), 0);
    assert!(rig.core.workspace.chat(&source).unwrap().unwrap().archived);
    assert!(!rig.core.sessions.turn_in_flight(&source));
    assert_eq!(mock_turns_with(&rig.mock, "Late synced question"), 1);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn replaying_a_hand_off_returns_the_same_successor_and_still_ends_the_predecessor() {
    let rig = rig().await;
    let source = chat_mid_turn(&rig, "replay").await;
    let lease = rig.core.sessions.agent_tokens().mint(&source, "replay-key", SPACE, &rig.core.device_id);
    let successor = hand_off_by_tool(&rig, lease.token(), "Continue replay", "replay-key").await;
    wait_for(|| !rig.core.sessions.turn_in_flight(&source), "the predecessor's turn to end").await;
    let chats = rig.core.workspace.read_chats().unwrap().len();
    let again = hand_off_by_tool(&rig, lease.token(), "Continue replay", "replay-key").await;
    assert_eq!(again, successor);
    assert_eq!(rig.core.workspace.read_chats().unwrap().len(), chats, "no second successor");
    // The successor's first turn may start late under load: wait for it, then
    // give a second one time to show up.
    wait_for(|| mock_turns_with(&rig.mock, "Continue replay") >= 1, "the successor's first turn").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(mock_turns_with(&rig.mock, "Continue replay"), 1, "no second first turn");
    assert!(!rig.core.sessions.turn_in_flight(&source));
    // A different operation from a superseded chat is refused.
    let refused = call_tool(&rig, lease.token(), "hand_off_orchestrator",
        json!({ "summary": "Another", "idempotencyKey": "other-key" })).await.unwrap_err();
    assert!(refused.contains("handed off"), "{refused}");
    rig.mock.release();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_around_the_commit_point_never_resumes_the_predecessor() {
    let rig = rig().await;
    let handed = chat_mid_turn(&rig, "restart-a").await;
    // Never handed off: a restart leaves it unmarked and able to run.
    let kept = chat_mid_turn(&rig, "restart-b").await;
    let lease = rig.core.sessions.agent_tokens().mint(&handed, "restart-key", SPACE, &rig.core.device_id);
    hand_off_by_tool(&rig, lease.token(), "Continue restart", "restart-key").await;
    wait_for(|| !rig.core.sessions.turn_in_flight(&handed), "the predecessor's turn to end").await;
    drop(lease);
    let Rig { _tmp, core, mock, client, root, .. } = rig;
    drop(client);
    core.shutdown().await;
    drop(core);
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(mock.clone()));
    let restarted = EngineCore::assemble(&root.join("data"), Arc::new(registry), HarnessId::Mock, None).unwrap();
    // The startup sweep runs after a couple of seconds.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(restarted.workspace.superseded_by(&handed).is_some());
    assert!(!restarted.sessions.turn_in_flight(&handed), "the predecessor was not resumed");
    assert_eq!(mock_turns_with(&mock, "restart-a-busy"), 1);
    assert!(restarted.workspace.superseded_by(&kept).is_none());
    assert!(!restarted.workspace.chat(&kept).unwrap().unwrap().archived);
    mock.release();
    restarted.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_successor_keeps_the_predecessor_terminated_and_its_queue_intact() {
    let rig = rig().await;
    let source = launch(&rig, &params(&rig, "stale", "Start")).await.unwrap().chat_id;
    settle(&rig, &source).await;
    let lease = rig.core.sessions.agent_tokens().mint(&source, "stale-key", SPACE, &rig.core.device_id);
    let successor = hand_off_by_tool(&rig, lease.token(), "Continue stale", "stale-key").await;
    rig.client.call(methods::MUTATE, json!({ "op": "deleteChat", "chatId": successor })).await.unwrap();
    let refused = call_tool(&rig, lease.token(), "work_outline_read_current", json!({})).await.unwrap_err();
    assert!(refused.contains("unavailable"), "{refused}");
    rig.core.doc_host.open(&source).unwrap().doc()
        .push_queued(&left_behind("stale-row", "Stale question")).unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(queue_ids(&rig.core, &source), vec!["stale-row".to_string()], "kept, visible and queued");
    assert_eq!(entries_with(&rig.core, &source, "stale-row"), 0);
    assert_eq!(mock_turns_with(&rig.mock, "Stale question"), 0);
    assert!(rig.core.workspace.superseded_by(&source).is_some());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_user_stop_racing_the_hand_off_leaves_one_terminal_turn_and_a_committed_hand_off() {
    let rig = rig().await;
    let source = chat_mid_turn(&rig, "race").await;
    let lease = rig.core.sessions.agent_tokens().mint(&source, "race-key", SPACE, &rig.core.device_id);
    let (handed, stopped) = tokio::join!(
        call_tool(&rig, lease.token(), "hand_off_orchestrator",
            json!({ "summary": "Continue race", "idempotencyKey": "race-key" })),
        rig.core.sessions.interrupt(&source),
    );
    let successor = handed.unwrap()["chatId"].as_str().unwrap().to_owned();
    stopped.unwrap();
    wait_for(|| !rig.core.sessions.turn_in_flight(&source), "the turn to end").await;
    assert_eq!(rig.core.workspace.superseded_by(&source).as_deref(), Some(successor.as_str()));
    // The queue is not left paused with a row stuck on the predecessor.
    rig.core.doc_host.open(&source).unwrap().doc()
        .push_queued(&left_behind("race-row", "Race question")).unwrap();
    wait_for(|| entries_with(&rig.core, &successor, "race-row") == 1, "the row at the successor").await;
    assert!(!rig.core.sessions.turn_in_flight(&source));
    assert_eq!(mock_turns_with(&rig.mock, "race-busy"), 1, "the stop did not resume it");
    rig.mock.release();
    rig.core.shutdown().await;
    // Exactly one terminal `Done { interrupted }` for the stopped turn, however the two stops raced.
    let journal = mast_engine::RunJournal::open(rig.root.join("data/orgs/dev-org/dev-user/journals")).unwrap();
    let interrupted = journal.replay(&source, 0).unwrap().into_iter()
        .filter(|(_, event)| matches!(event, mast_proto::AgentEvent::Done { status: mast_proto::DoneStatus::Interrupted, .. }))
        .count();
    assert_eq!(interrupted, 1, "one terminal Done for the stopped turn");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hand_off_that_archives_nothing_never_refuses_or_blocks_its_source() {
    let rig = rig().await;
    let source = chat_mid_turn(&rig, "declined").await;
    let lease = rig.core.sessions.agent_tokens().mint(&source, "declined-key", SPACE, &rig.core.device_id);
    rig.client.call(methods::HAND_OFF_ORCHESTRATOR, json!({
        "chatId": source, "summary": "Continue declined", "archive": false, "operationId": "declined-handoff",
    })).await.unwrap();
    wait_for(|| !rig.core.sessions.turn_in_flight(&source), "the turn to end once").await;
    assert!(rig.core.workspace.superseded_by(&source).is_none());
    assert!(!rig.core.workspace.chat(&source).unwrap().unwrap().archived);
    call_tool(&rig, lease.token(), "work_outline_read_current", json!({})).await.unwrap();
    continue_chat(&rig, &source, "declined-again", "declined-again").await.unwrap();
    wait_for(|| mock_turns_with(&rig.mock, "declined-again") == 1, "a new run on the kept chat").await;
    rig.mock.release();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_role_holder_handed_off_without_archiving_is_still_superseded() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = chat_mid_turn(&rig, "role-declined").await;
    rig.core.workspace
        .adopt_standing_role(mast_proto::StandingRoleKind::Manager, &rig.item, &source, &[])
        .unwrap();
    let lease = rig.core.sessions.agent_tokens().mint(&source, "role-declined-key", SPACE, &rig.core.device_id);
    rig.client.call(methods::HAND_OFF_ORCHESTRATOR, json!({
        "chatId": source, "summary": "Continue role-declined", "archive": false, "operationId": "role-declined-handoff",
    })).await.unwrap();
    wait_for(|| !rig.core.sessions.turn_in_flight(&source), "the turn to end once").await;
    let successor = rig.core.workspace
        .standing_role_chat(mast_proto::StandingRoleKind::Manager, &rig.item)
        .unwrap();
    assert_ne!(successor, source);
    assert_eq!(rig.core.workspace.superseded_by(&source).as_deref(), Some(successor.as_str()));
    assert!(!rig.core.workspace.chat(&source).unwrap().unwrap().archived, "declined archive still holds");
    let refused = call_tool(&rig, lease.token(), "work_outline_read_current", json!({})).await.unwrap_err();
    assert!(refused.contains("handed off"), "{refused}");
    rig.mock.release();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn after_takeover_only_the_successor_can_act() {
    let rig = rig().await;
    let source = chat_mid_turn(&rig, "e2e").await;
    let lease = rig.core.sessions.agent_tokens().mint(&source, "e2e-key", SPACE, &rig.core.device_id);
    let successor = hand_off_by_tool(&rig, lease.token(), "Continue e2e", "e2e-key").await;
    wait_for(|| !rig.core.sessions.turn_in_flight(&source), "the predecessor's turn to end").await;
    let successor_lease = rig.core.sessions.agent_tokens().mint(&successor, "e2e-successor", SPACE, &rig.core.device_id);
    for (tool, arguments) in [
        ("work_outline_read_current", json!({})),
        ("work_outline_create_child", json!({ "title": "Predecessor child", "idempotencyKey": "pred-child" })),
        ("artifact_publish", json!({ "title": "Predecessor note", "content": "late", "note": "late", "idempotencyKey": "pred-note" })),
        ("send_message", json!({ "chat": successor, "text": "From the predecessor", "mode": "queue" })),
    ] {
        let refused = call_tool(&rig, lease.token(), tool, arguments).await.unwrap_err();
        assert!(refused.contains("handed off"), "{tool}: {refused}");
    }
    call_tool(&rig, successor_lease.token(), "work_outline_read_current", json!({})).await.unwrap();
    call_tool(&rig, successor_lease.token(), "work_outline_create_child",
        json!({ "title": "Successor child", "idempotencyKey": "succ-child" })).await.unwrap();
    let outline = call_tool(&rig, successor_lease.token(), "work_outline_read_subtree", json!({})).await.unwrap().to_string();
    assert!(outline.contains("Successor child"), "{outline}");
    assert!(!outline.contains("Predecessor child"), "{outline}");
    assert_eq!(mock_turns_with(&rig.mock, "From the predecessor"), 0);
    // A message sent to the predecessor lands on the successor, and nothing runs on the predecessor.
    rig.client.call(methods::QUEUE_MESSAGE, json!({
        "chatId": source, "messageId": "e2e-late", "text": "Late user message",
        "attachments": [], "holdForTurnEnd": true,
    })).await.unwrap();
    wait_for(|| entries_with(&rig.core, &successor, "e2e-late") == 1, "the message at the successor").await;
    assert_eq!(entries_with(&rig.core, &source, "e2e-late"), 0);
    assert!(!rig.core.sessions.turn_in_flight(&source));
    rig.mock.release();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn after_takeover_only_the_successor_can_act_for_a_delegated_hand_off() {
    let rig = rig().await;
    let (coordinator, worker) = coordinator_with_worker(&rig, "deleg").await;
    rig.mock.hold_matching(Some("deleg-busy"));
    continue_chat(&rig, &worker, "deleg-busy-worker", "deleg-busy-worker").await.unwrap();
    continue_chat(&rig, &coordinator, "deleg-busy-coordinator", "deleg-busy-coordinator").await.unwrap();
    wait_for_prompt(&rig, "deleg-busy-worker", "the worker turn to start").await;
    wait_for_prompt(&rig, "deleg-busy-coordinator", "the coordinator turn to start").await;
    let worker_lease = rig.core.sessions.agent_tokens().mint(&worker, "deleg-worker", SPACE, &rig.core.device_id);
    let lease = rig.core.sessions.agent_tokens().mint(&coordinator, "deleg-key", SPACE, &rig.core.device_id);
    let reply = call_tool(&rig, lease.token(), "hand_off_orchestrator", json!({
        "summary": "Continue deleg", "idempotencyKey": "deleg-key", "sourceChat": worker,
    })).await.unwrap();
    let successor = reply["chatId"].as_str().unwrap().to_owned();
    wait_for(|| !rig.core.sessions.turn_in_flight(&worker), "the stalled worker's turn to end").await;
    assert_eq!(rig.core.workspace.superseded_by(&worker).as_deref(), Some(successor.as_str()));
    // Only the source stops: the coordinator that asked keeps its turn and its tools.
    assert!(rig.core.sessions.turn_in_flight(&coordinator));
    assert!(rig.core.workspace.superseded_by(&coordinator).is_none());
    call_tool(&rig, lease.token(), "work_outline_read_current", json!({})).await.unwrap();
    let refused = call_tool(&rig, worker_lease.token(), "work_outline_read_current", json!({})).await.unwrap_err();
    assert!(refused.contains("handed off"), "{refused}");
    rig.mock.release();
    rig.core.shutdown().await;
}

/// Make the interrupt that ends `source` after its hand-off not take effect. The
/// returned counter is how many times the shutdown has been attempted; `stall`
/// keeps it failing, and `release_after` lets attempts after that many succeed.
/// Retries pause 20 ms instead of seconds.
fn stall_the_interrupt(
    rig: &Rig,
    source: &str,
    release_after: Option<usize>,
) -> (Arc<std::sync::atomic::AtomicBool>, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    let stall = Arc::new(AtomicBool::new(true));
    let attempts = Arc::new(AtomicUsize::new(0));
    let (hook_stall, hook_attempts, ended) = (stall.clone(), attempts.clone(), source.to_owned());
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, chat| {
        if chat != ended {
            return false;
        }
        match event {
            "handoff_interrupt_stall" => {
                let attempt = hook_attempts.fetch_add(1, SeqCst) + 1;
                hook_stall.load(SeqCst) && release_after.is_none_or(|released| attempt <= released)
            }
            "handoff_short_bound" => true,
            _ => false,
        }
    })));
    (stall, attempts)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_predecessors_turn_has_ended_before_the_successors_first_turn_starts() {
    use std::sync::atomic::Ordering::SeqCst;
    let rig = rig().await;
    let source = chat_mid_turn(&rig, "gate").await;
    let (stall, attempts) = stall_the_interrupt(&rig, &source, None);
    let lease = rig.core.sessions.agent_tokens().mint(&source, "gate-key", SPACE, &rig.core.device_id);
    let successor = hand_off_by_tool(&rig, lease.token(), "Continue gate", "gate-key").await;
    wait_for(|| attempts.load(SeqCst) > 0, "the hand-off to reach the interrupt of the predecessor").await;
    // Committed, but the predecessor still runs and the successor has not started: its
    // first turn is queued and waits, whatever else happens.
    assert_eq!(rig.core.workspace.superseded_by(&source).as_deref(), Some(successor.as_str()));
    assert_eq!(rig.core.workspace.hand_off_awaiting_stop(&successor).as_deref(), Some(source.as_str()));
    assert!(rig.core.sessions.turn_in_flight(&source));
    let waiting = commands(&rig, &successor);
    assert!(waiting.iter().any(|c| c.status == SessionCommandStatus::Pending), "{waiting:?}");
    assert_eq!(mock_turns_with(&rig.mock, "Continue gate"), 0);
    // A message queued for the successor meanwhile cannot start a turn ahead of its first one.
    rig.client.call(methods::QUEUE_MESSAGE, json!({
        "chatId": successor, "messageId": "held-row", "text": "Row for the held successor",
        "attachments": [], "holdForTurnEnd": false,
    })).await.unwrap();
    assert_eq!(mock_turns_with(&rig.mock, "Row for the held successor"), 0);
    assert_eq!(entries_with(&rig.core, &successor, "held-row"), 0);
    // The interrupt goes through: the predecessor ends, and only then does the successor run.
    stall.store(false, SeqCst);
    wait_for(|| mock_turns_with(&rig.mock, "Continue gate") == 1, "the successor's first turn").await;
    assert!(!rig.core.sessions.turn_in_flight(&source), "the predecessor ended before the successor started");
    assert!(rig.core.workspace.hand_off_awaiting_stop(&successor).is_none(), "the stop is recorded");
    wait_for(|| entries_with(&rig.core, &successor, "held-row") == 1, "the held row after the first turn").await;
    assert_eq!(mock_turns_with(&rig.mock, "gate-busy"), 1);
    rig.mock.release();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hand_off_whose_predecessor_cannot_be_stopped_keeps_the_successor_held_past_any_timeout() {
    use std::sync::atomic::Ordering::SeqCst;
    let rig = rig().await;
    let source = chat_mid_turn(&rig, "inflight").await;
    // An effect already in flight that the shutdown cannot stop: every attempt fails.
    let (stall, attempts) = stall_the_interrupt(&rig, &source, None);
    let lease = rig.core.sessions.agent_tokens().mint(&source, "inflight-key", SPACE, &rig.core.device_id);
    let successor = hand_off_by_tool(&rig, lease.token(), "Continue inflight", "inflight-key").await;
    // Several attempts pass (the old design released the successor after one bound).
    wait_for(|| attempts.load(SeqCst) >= 5, "the shutdown to be attempted again and again").await;
    assert!(rig.core.sessions.turn_in_flight(&source), "the predecessor is still running");
    assert_eq!(mock_turns_with(&rig.mock, "Continue inflight"), 0, "the successor is still held");
    assert_eq!(rig.core.workspace.hand_off_awaiting_stop(&successor).as_deref(), Some(source.as_str()));
    // Refusing new calls is separate from stopping the one in flight.
    let refused = call_tool(&rig, lease.token(), "work_outline_read_current", json!({})).await.unwrap_err();
    assert!(refused.contains("handed off"), "{refused}");
    // The effect stops (or is fenced): only then does the successor start.
    stall.store(false, SeqCst);
    wait_for(|| mock_turns_with(&rig.mock, "Continue inflight") == 1, "the successor to start once the predecessor stopped").await;
    assert!(!rig.core.sessions.turn_in_flight(&source));
    rig.mock.release();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_shutdown_of_the_predecessor_is_retried_until_it_takes_effect() {
    use std::sync::atomic::Ordering::SeqCst;
    let rig = rig().await;
    let source = chat_mid_turn(&rig, "retry").await;
    // The first three attempts do nothing; the fourth goes through.
    let (_stall, attempts) = stall_the_interrupt(&rig, &source, Some(3));
    let lease = rig.core.sessions.agent_tokens().mint(&source, "retry-key", SPACE, &rig.core.device_id);
    hand_off_by_tool(&rig, lease.token(), "Continue retry", "retry-key").await;
    wait_for(|| mock_turns_with(&rig.mock, "Continue retry") == 1, "the successor after the retries").await;
    assert!(attempts.load(SeqCst) >= 4, "attempts: {}", attempts.load(SeqCst));
    assert!(!rig.core.sessions.turn_in_flight(&source));
    assert_eq!(mock_turns_with(&rig.mock, "retry-busy"), 1);
    rig.mock.release();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_during_the_hold_re_checks_the_predecessor_and_starts_the_successor_once() {
    use std::sync::atomic::Ordering::SeqCst;
    let rig = rig().await;
    let source = chat_mid_turn(&rig, "gaterestart").await;
    let (_stall, attempts) = stall_the_interrupt(&rig, &source, None);
    let lease = rig.core.sessions.agent_tokens().mint(&source, "gaterestart-key", SPACE, &rig.core.device_id);
    let successor = hand_off_by_tool(&rig, lease.token(), "Continue gaterestart", "gaterestart-key").await;
    wait_for(|| attempts.load(SeqCst) > 0, "the hand-off to reach the interrupt of the predecessor").await;
    assert_eq!(mock_turns_with(&rig.mock, "Continue gaterestart"), 0, "the successor is waiting");
    drop(lease);
    let Rig { _tmp, core, mock, client, root, .. } = rig;
    drop(client);
    core.shutdown().await;
    drop(core);
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(mock.clone()));
    let restarted = EngineCore::assemble(&root.join("data"), Arc::new(registry), HarnessId::Mock, None).unwrap();
    // The hold is in the registry, so it is still there after the restart; the engine confirms
    // the predecessor stopped (nothing runs it any more), records that, and only then dispatches.
    wait_for(|| mock_turns_with(&mock, "Continue gaterestart") == 1, "the successor's first turn after the restart").await;
    assert!(restarted.workspace.hand_off_awaiting_stop(&successor).is_none());
    // A round of the startup sweep finishes: by then nothing was resumed or dispatched twice.
    let rounds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = rounds.clone();
    restarted.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, _| {
        if event == "handoff_sweep_round" {
            counted.fetch_add(1, SeqCst);
        }
        false
    })));
    wait_for(|| rounds.load(SeqCst) >= 1, "a round of the startup sweep to finish").await;
    assert_eq!(mock_turns_with(&mock, "Continue gaterestart"), 1, "dispatched exactly once");
    assert_eq!(restarted.workspace.superseded_by(&source).as_deref(), Some(successor.as_str()));
    assert!(!restarted.sessions.turn_in_flight(&source), "the predecessor stayed ended");
    assert_eq!(mock_turns_with(&mock, "gaterestart-busy"), 1);
    mock.release();
    restarted.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_successor_failure_before_takeover_leaves_the_original_usable() {
    let rig = rig().await;
    let source = chat_mid_turn(&rig, "early").await;
    let lease = rig.core.sessions.agent_tokens().mint(&source, "early-key", SPACE, &rig.core.device_id);
    // A second service whose launch fails right before the successor's first turn is queued.
    let service = rig.core.rpc_service();
    service.inject_launch_fault(Some(LaunchStep::RegistryPersisted));
    let failing = mast_rpc::memory_client(service);
    let failed = failing
        .call(
            mast_proto::agent_tools::TOOL_CALL_METHOD,
            json!({ "token": lease.token(), "tool": "hand_off_orchestrator",
                    "arguments": { "summary": "Continue early", "idempotencyKey": "early-key" } }),
        )
        .await;
    assert!(failed.is_err());
    // Nothing is marked or ended: the original keeps its turn and its tools.
    assert!(rig.core.workspace.superseded_by(&source).is_none());
    assert!(!rig.core.workspace.chat(&source).unwrap().unwrap().archived);
    assert!(rig.core.sessions.turn_in_flight(&source), "its turn was not ended");
    call_tool(&rig, lease.token(), "work_outline_read_current", json!({})).await.unwrap();
    assert_eq!(mock_turns_with(&rig.mock, "Continue early"), 0, "no successor turn ran");
    rig.mock.release();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_successor_first_turn_failure_after_takeover_stays_on_the_successor_and_the_predecessor_stays_ended() {
    let rig = rig().await;
    let source = chat_mid_turn(&rig, "late").await;
    let lease = rig.core.sessions.agent_tokens().mint(&source, "late-key", SPACE, &rig.core.device_id);
    let args = json!({ "summary": "Continue late [fail-before-start]", "idempotencyKey": "late-key" });
    let reply = call_tool(&rig, lease.token(), "hand_off_orchestrator", args.clone()).await.unwrap();
    let successor = reply["chatId"].as_str().unwrap().to_owned();
    wait_for(|| mock_runs_with(&rig.mock, "Continue late") >= 1, "the successor's first turn to be attempted").await;
    wait_for(|| !rig.core.sessions.turn_in_flight(&source), "the predecessor's turn to end").await;
    let chats = rig.core.workspace.read_chats().unwrap().len();
    // Asking again goes to the same successor; the predecessor is neither revived nor handed off again.
    let again = call_tool(&rig, lease.token(), "hand_off_orchestrator", args).await.unwrap();
    assert_eq!(again["chatId"], successor.as_str());
    assert_eq!(rig.core.workspace.read_chats().unwrap().len(), chats, "no second successor");
    assert!(!rig.core.sessions.turn_in_flight(&source));
    assert_eq!(rig.core.workspace.superseded_by(&source).as_deref(), Some(successor.as_str()));
    assert_eq!(mock_turns_with(&rig.mock, "late-busy"), 1, "nothing ran on the predecessor again");
    let refused = call_tool(&rig, lease.token(), "work_outline_read_current", json!({})).await.unwrap_err();
    assert!(refused.contains("handed off"), "{refused}");
    rig.mock.release();
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// A predecessor that is a real child process which ignores INT and TERM
// ---------------------------------------------------------------------------

/// Run the named test of this file again in a child process whose profile (HOME, the Claude
/// and Codex homes, the data dir) is a throwaway, so no real account or Keychain is touched.
/// `true` means the child ran it and the caller is done.
fn run_isolated(test: &str, flag: &str) -> bool {
    if std::env::var_os(flag).is_some() {
        return false;
    }
    let profile = tempfile::Builder::new().prefix("mast-handoff-").tempdir().unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("work_outline_launch::{test}")])
        .env(flag, "1")
        .env("HOME", profile.path())
        .env("MAST_DATA_DIR", profile.path().join("data"))
        .env("CLAUDE_CONFIG_DIR", profile.path().join("claude"))
        .env("CODEX_HOME", profile.path().join("codex"))
        .env("TMPDIR", std::env::temp_dir())
        .env("MAST_NO_LOGIN_SHELL", "1")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&output.stdout).contains("test result: ok. 1 passed;"),
        "child did not run exactly one test: {}", String::from_utf8_lossy(&output.stdout));
    assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    true
}

/// A rig whose Claude harness runs `fake-claude-stubborn.sh`, with the given escalation graces
/// (protocol interrupt, then SIGTERM to the group, then SIGKILL to the group).
async fn stubborn_rig(interrupt_grace: Duration, kill_grace: Duration) -> (Rig, tempfile::TempDir) {
    let account = tempfile::tempdir().unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../harness/tests/fixtures/fake-claude-stubborn.sh");
    let claude = mast_harness::ClaudeHarness::new()
        .with_executable(fixture)
        .with_account_home(account.path().join("claude"))
        .with_graces(interrupt_grace, kill_grace);
    (rig_with_extra(InstructionMockHarness::default(), true, Some(Arc::new(claude))).await, account)
}

fn log_len(log: &Path) -> u64 {
    std::fs::metadata(log).map(|meta| meta.len()).unwrap_or(0)
}

/// The pid of the stubborn fixture, which leads its own process group.
fn stubborn_pgid(log: &Path) -> i32 {
    std::fs::read_to_string(format!("{}.pid", log.display())).unwrap().trim().parse::<i32>().unwrap()
}

/// Processes of group `pgid` that still exist and are not zombies. A zombie has exited and only
/// waits to be reaped, so it cannot write; anything else listed is running.
fn live_group_members(pgid: i32) -> Vec<String> {
    let listing = Command::new("ps").args(["-A", "-o", "pid=,pgid=,stat="]).output().unwrap();
    String::from_utf8_lossy(&listing.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let (pid, group, stat) = (fields.next()?, fields.next()?, fields.next()?);
            (group.parse::<i32>().ok()? == pgid && !stat.starts_with('Z')).then(|| format!("{pid} ({stat})"))
        })
        .collect()
}

/// The world at the moment the first command of any chat other than `source` began to execute
/// (the successor's first turn starts right after it).
struct FirstAction {
    live_members: Vec<String>,
    log_len: u64,
}

fn watch_first_action(rig: &Rig, source: &str, log: &Path) -> Arc<std::sync::Mutex<Option<FirstAction>>> {
    let seen = Arc::new(std::sync::Mutex::new(None));
    let (record, ended, log) = (seen.clone(), source.to_owned(), log.to_path_buf());
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, chat| {
        if event == "command_execute" && chat != ended {
            let mut slot = record.lock().unwrap();
            if slot.is_none() {
                *slot = Some(FirstAction { live_members: live_group_members(stubborn_pgid(&log)), log_len: log_len(&log) });
            }
        }
        false
    })));
    seen
}

/// The stubborn predecessor: a Claude chat whose process is writing to `log`.
async fn stubborn_predecessor(rig: &Rig, log: &Path) -> String {
    let mut request = params(rig, "stubborn", &format!("scenario:stubborn file={}", log.display()));
    request.config.as_mut().unwrap().harness = HarnessId::ClaudeCode;
    let source = launch(rig, &request).await.unwrap().chat_id;
    wait_for(|| log_len(log) > 0, "the stubborn process to start writing").await;
    assert!(rig.core.sessions.turn_in_flight(&source));
    source
}

#[tokio::test(flavor = "multi_thread")]
async fn a_process_that_ignores_the_interrupt_is_killed_with_its_group_before_the_successor_starts() {
    if run_isolated("a_process_that_ignores_the_interrupt_is_killed_with_its_group_before_the_successor_starts", "MAST_TEST_HANDOFF_STUBBORN_ESCALATION") {
        return;
    }
    // The escalation is the harness's own: protocol interrupt, SIGTERM to the group, SIGKILL to the group.
    let (rig, _account) = stubborn_rig(Duration::from_millis(200), Duration::from_millis(300)).await;
    let log = rig.root.join("stubborn.log");
    let source = stubborn_predecessor(&rig, &log).await;
    let pgid = stubborn_pgid(&log);
    assert!(!live_group_members(pgid).is_empty(), "the writer is running before the hand-off");
    let first_action = watch_first_action(&rig, &source, &log);
    let lease = rig.core.sessions.agent_tokens().mint(&source, "stubborn-key", SPACE, &rig.core.device_id);
    let reply = call_tool(&rig, lease.token(), "hand_off_orchestrator",
        json!({ "summary": "Continue stubborn", "idempotencyKey": "stubborn-key", "harness": "mock" })).await.unwrap();
    let successor = reply["chatId"].as_str().unwrap().to_owned();
    wait_for(|| mock_turns_with(&rig.mock, "Continue stubborn") == 1, "the successor to start once the process group was killed").await;
    assert!(!rig.core.sessions.turn_in_flight(&source));
    assert!(rig.core.workspace.hand_off_awaiting_stop(&successor).is_none());
    // The successor's first action came after the writer was gone: at that moment no process of
    // its group was running (a zombie only waits to be reaped), and the file stopped growing there.
    let action = first_action.lock().unwrap().take().expect("the successor's first command was observed");
    assert!(action.live_members.is_empty(), "the writer's group was still running when the successor acted: {:?}", action.live_members);
    assert!(live_group_members(pgid).is_empty(), "the group is gone: {:?}", live_group_members(pgid));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(log_len(&log), action.log_len, "the file kept growing after the successor acted");
    assert_eq!(mock_turns_with(&rig.mock, "Continue stubborn"), 1);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_live_process_that_ignores_the_interrupt_keeps_the_successor_held_until_it_is_fenced() {
    if run_isolated("a_live_process_that_ignores_the_interrupt_keeps_the_successor_held_until_it_is_fenced", "MAST_TEST_HANDOFF_STUBBORN_HOLD") {
        return;
    }
    // Long graces: the harness's own escalation does not fire during the test, so the process
    // lives until the test fences its group itself.
    let (rig, _account) = stubborn_rig(Duration::from_secs(60), Duration::from_secs(60)).await;
    let log = rig.root.join("stubborn.log");
    let source = stubborn_predecessor(&rig, &log).await;
    let pgid = stubborn_pgid(&log);
    let first_action = watch_first_action(&rig, &source, &log);
    let lease = rig.core.sessions.agent_tokens().mint(&source, "stubborn-key", SPACE, &rig.core.device_id);
    let reply = call_tool(&rig, lease.token(), "hand_off_orchestrator",
        json!({ "summary": "Continue stubborn", "idempotencyKey": "stubborn-key", "harness": "mock" })).await.unwrap();
    let successor = reply["chatId"].as_str().unwrap().to_owned();
    wait_for(|| rig.core.workspace.superseded_by(&source).is_some(), "the hand-off to commit").await;
    // Committed, and the process is still writing: the successor is held, the predecessor refused.
    let committed_at = log_len(&log);
    wait_for(|| log_len(&log) > committed_at + 12, "the process to keep writing after the commit").await;
    // Held for longer than any timeout an earlier design had (8 s): at every look the writer is
    // running and still writing, no command of the successor has executed, and the predecessor is refused.
    let committed = std::time::Instant::now();
    let mut last_len = log_len(&log);
    while committed.elapsed() < Duration::from_secs(9) {
        assert!(rig.core.sessions.turn_in_flight(&source));
        assert!(!live_group_members(pgid).is_empty(), "the writer is still running");
        assert!(first_action.lock().unwrap().is_none(), "no command of the successor has executed");
        assert_eq!(mock_turns_with(&rig.mock, "Continue stubborn"), 0, "the successor is held while the process lives");
        assert_eq!(rig.core.workspace.hand_off_awaiting_stop(&successor).as_deref(), Some(source.as_str()));
        tokio::time::sleep(Duration::from_millis(500)).await;
        let len = log_len(&log);
        assert!(len > last_len, "the writer stopped writing before it was fenced");
        last_len = len;
    }
    let refused = call_tool(&rig, lease.token(), "work_outline_read_current", json!({})).await.unwrap_err();
    assert!(refused.contains("handed off"), "{refused}");
    // Fence it: SIGKILL to the group the fixture leads. Sending the signal proves nothing by
    // itself; what is checked below is that the group is gone and the file stopped growing.
    let killed = Command::new("kill").args(["-KILL", "--", &format!("-{pgid}")]).status().unwrap();
    assert!(killed.success());
    wait_for(|| mock_turns_with(&rig.mock, "Continue stubborn") == 1, "the successor to start once the group was fenced").await;
    assert!(!rig.core.sessions.turn_in_flight(&source));
    let action = first_action.lock().unwrap().take().expect("the successor's first command was observed");
    assert!(action.live_members.is_empty(), "the writer's group was still running when the successor acted: {:?}", action.live_members);
    assert!(live_group_members(pgid).is_empty(), "the group is gone: {:?}", live_group_members(pgid));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(log_len(&log), action.log_len, "the file kept growing after the successor acted");
    assert_eq!(mock_turns_with(&rig.mock, "Continue stubborn"), 1, "exactly once");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_predecessors_host_may_confirm_the_stop_so_another_device_never_releases_the_successor() {
    use std::sync::atomic::Ordering::SeqCst;
    let rig = rig().await;
    let source = chat_mid_turn(&rig, "elsewhere").await;
    // The shutdown is stalled (so the stop cannot be recorded before the host moves); the
    // hook also reports when the confirmation leaves because this device does not host the chat.
    let stall = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let left = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (hook_stall, hook_attempts, hook_left, ended) = (stall.clone(), attempts.clone(), left.clone(), source.clone());
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, chat| {
        if chat != ended {
            return false;
        }
        match event {
            "handoff_interrupt_stall" => {
                hook_attempts.fetch_add(1, SeqCst);
                hook_stall.load(SeqCst)
            }
            "handoff_short_bound" => true,
            "handoff_not_host" => {
                hook_left.store(true, SeqCst);
                false
            }
            _ => false,
        }
    })));
    let lease = rig.core.sessions.agent_tokens().mint(&source, "elsewhere-key", SPACE, &rig.core.device_id);
    let successor = hand_off_by_tool(&rig, lease.token(), "Continue elsewhere", "elsewhere-key").await;
    wait_for(|| attempts.load(SeqCst) > 0, "the hand-off to reach the interrupt of the predecessor").await;
    // The chat's host is another device now (a sync, a host move): this device must not confirm.
    rig.client.call(methods::MUTATE, json!({ "op": "setChatHost", "chatId": source, "deviceId": "dev-elsewhere" })).await.unwrap();
    stall.store(false, SeqCst);
    // The confirmation notices it no longer hosts the chat and leaves without recording a stop.
    wait_for(|| left.load(SeqCst), "the confirmation to leave because this device is not the host").await;
    assert!(rig.core.sessions.turn_in_flight(&source), "this device did not end a chat it does not host");
    assert_eq!(mock_turns_with(&rig.mock, "Continue elsewhere"), 0, "the successor stays held");
    assert_eq!(rig.core.workspace.hand_off_awaiting_stop(&successor).as_deref(), Some(source.as_str()), "no stop was recorded");
    rig.mock.release();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mast_write_admitted_before_the_commit_is_settled_before_the_stop_is_recorded_and_the_successor_starts() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let rig = rig().await;
    let source = chat_mid_turn(&rig, "writer").await;
    let lease = rig.core.sessions.agent_tokens().mint(&source, "writer-key", SPACE, &rig.core.device_id);
    let hold = Arc::new(AtomicBool::new(true));
    let entered = Arc::new(AtomicBool::new(false));
    let first = Arc::new(AtomicBool::new(true));
    let sampled = Arc::new(std::sync::Mutex::new(None::<usize>));
    let tokens = rig.core.sessions.agent_tokens();
    let (held, seen_entered, is_first, sample, counted, ended) =
        (hold.clone(), entered.clone(), first.clone(), sampled.clone(), tokens.clone(), source.clone());
    tokens.manager_status().set_test_hook(Some(Arc::new(move |event, chat| {
        match event {
            // The first call of the predecessor is held after it was admitted.
            "agent_call_admitted" if chat == ended && is_first.swap(false, SeqCst) => {
                seen_entered.store(true, SeqCst);
                while held.load(SeqCst) {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            // How many of the predecessor's calls still ran when the successor's first command executed.
            "command_execute" if chat != ended => {
                sample.lock().unwrap().get_or_insert(counted.calls_in_flight(&ended));
            }
            _ => {}
        }
        false
    })));
    let held_write = call_tool(&rig, lease.token(), "work_outline_create_child",
        json!({ "title": "Held write", "idempotencyKey": "held-write" }));
    let orchestrate = async {
        wait_for(|| entered.load(SeqCst), "the write to be admitted").await;
        let successor = hand_off_by_tool(&rig, lease.token(), "Continue writer", "writer-key").await;
        wait_for(|| !rig.core.sessions.turn_in_flight(&source), "the predecessor's turn to end").await;
        // The run is over but the admitted write has not finished: the stop is not recorded and
        // the successor is held.
        assert_eq!(rig.core.sessions.agent_tokens().calls_in_flight(&source), 1);
        assert_eq!(rig.core.workspace.hand_off_awaiting_stop(&successor).as_deref(), Some(source.as_str()));
        assert_eq!(mock_turns_with(&rig.mock, "Continue writer"), 0);
        hold.store(false, SeqCst);
        wait_for(|| mock_turns_with(&rig.mock, "Continue writer") == 1, "the successor once the write settled").await;
        successor
    };
    let (write, _successor) = tokio::join!(held_write, orchestrate);
    // The write either landed or was refused by its own checks; it had ended before the successor acted.
    let _ = write;
    assert_eq!(*sampled.lock().unwrap(), Some(0), "an admitted call was still running when the successor acted");
    rig.mock.release();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_launch_admitted_before_the_commit_holds_the_stop_and_the_successor_until_it_settles() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let rig = rig().await;
    let source = chat_mid_turn(&rig, "launcher").await;
    let lease = rig.core.sessions.agent_tokens().mint(&source, "launcher-key", SPACE, &rig.core.device_id);
    let hold = Arc::new(AtomicBool::new(true));
    let entered = Arc::new(AtomicBool::new(false));
    let held_launch = Arc::new(std::sync::Mutex::new(None::<String>));
    let successor_slot = Arc::new(std::sync::Mutex::new(None::<String>));
    let sampled = Arc::new(std::sync::Mutex::new(None::<usize>));
    let tokens = rig.core.sessions.agent_tokens();
    let (held, seen_entered, first_launch, successor_of, sample, counted, ended) = (
        hold.clone(), entered.clone(), held_launch.clone(), successor_slot.clone(), sampled.clone(), tokens.clone(), source.clone());
    tokens.manager_status().set_test_hook(Some(Arc::new(move |event, key| match event {
        // The first launch (the child's) is held after its call was prepared and before it runs.
        "launch_hold" => {
            let mut slot = first_launch.lock().unwrap();
            match slot.as_deref() {
                None => {
                    *slot = Some(key.to_owned());
                    seen_entered.store(true, SeqCst);
                    held.load(SeqCst)
                }
                Some(first) if first == key => held.load(SeqCst),
                Some(_) => false,
            }
        }
        // How many of the predecessor's calls still counted when the successor's first command executed.
        "command_execute" if successor_of.lock().unwrap().as_deref() == Some(key) => {
            sample.lock().unwrap().get_or_insert(counted.calls_in_flight(&ended));
            false
        }
        _ => false,
    })));
    let child_launch = call_tool(&rig, lease.token(), "chat_launch_child_for_item", json!({
        "idempotencyKey": "child-key", "workItemId": rig.item, "prompt": "child go",
        "config": { "harness": "mock", "model": null, "reasoning": null,
                    "modelOptions": {}, "sandbox": "workspace-write", "autoApprove": false },
    }));
    let orchestrate = async {
        wait_for(|| entered.load(SeqCst), "the child launch to be prepared and held").await;
        // The call has returned from preparing, yet it still counts: its launch has not run.
        assert_eq!(rig.core.sessions.agent_tokens().calls_in_flight(&source), 1);
        let successor = hand_off_by_tool(&rig, lease.token(), "Continue launcher", "launcher-key").await;
        *successor_slot.lock().unwrap() = Some(successor.clone());
        wait_for(|| !rig.core.sessions.turn_in_flight(&source), "the predecessor's turn to end").await;
        // The run is over but a launch it admitted has not run: no stop is recorded, the successor waits.
        assert_eq!(rig.core.workspace.hand_off_awaiting_stop(&successor).as_deref(), Some(source.as_str()));
        assert_eq!(mock_turns_with(&rig.mock, "Continue launcher"), 0);
        hold.store(false, SeqCst);
        wait_for(|| mock_turns_with(&rig.mock, "Continue launcher") == 1, "the successor once the launch settled").await;
        successor
    };
    let (child, _successor) = tokio::join!(child_launch, orchestrate);
    // The launch ran (or failed) before the successor acted.
    let _ = child;
    assert_eq!(*sampled.lock().unwrap(), Some(0), "an admitted launch was still pending when the successor acted");
    rig.mock.release();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rejected_first_turn_is_issued_again_on_the_successor_and_runs_once() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let rig = rig().await;
    let source = launch(&rig, &params(&rig, "reject", "Start")).await.unwrap().chat_id;
    settle(&rig, &source).await;
    // The first command of any chat but the predecessor is rejected, once.
    let reject_once = Arc::new(AtomicBool::new(true));
    let ended = source.clone();
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, chat| {
        event == "reject_command" && chat != ended && reject_once.swap(false, SeqCst)
    })));
    let lease = rig.core.sessions.agent_tokens().mint(&source, "reject-key", SPACE, &rig.core.device_id);
    let successor = hand_off_by_tool(&rig, lease.token(), "Continue reject", "reject-key").await;
    wait_for(|| mock_turns_with(&rig.mock, "Continue reject") == 1, "the successor's turn after the retry").await;
    let attempts = commands(&rig, &successor);
    assert!(attempts.iter().any(|c| c.status == SessionCommandStatus::Rejected), "the first attempt was rejected: {attempts:?}");
    assert!(attempts.iter().any(|c| c.status == SessionCommandStatus::Applied), "a fresh attempt ran: {attempts:?}");
    assert_eq!(mock_turns_with(&rig.mock, "Continue reject"), 1, "it ran once");
    assert!(!rig.core.sessions.turn_in_flight(&source));
    assert_eq!(mock_turns_with(&rig.mock, "reject-busy"), 0);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_during_the_retry_of_a_rejected_first_turn_still_runs_it_once() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let rig = rig().await;
    let source = launch(&rig, &params(&rig, "redrive", "Start")).await.unwrap().chat_id;
    settle(&rig, &source).await;
    // The first command of any chat but the predecessor is rejected, and the launch task's
    // retry never goes through (as if the engine stopped right after the rejection).
    let reject_once = Arc::new(AtomicBool::new(true));
    let ended = source.clone();
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, chat| match event {
        "reject_command" => chat != ended && reject_once.swap(false, SeqCst),
        "retry_first_turn_stall" => chat != ended,
        _ => false,
    })));
    let lease = rig.core.sessions.agent_tokens().mint(&source, "redrive-key", SPACE, &rig.core.device_id);
    let successor = hand_off_by_tool(&rig, lease.token(), "Continue redrive", "redrive-key").await;
    wait_for(|| commands(&rig, &successor).iter().any(|c| c.status == SessionCommandStatus::Rejected), "the first attempt to be rejected").await;
    assert_eq!(mock_turns_with(&rig.mock, "Continue redrive"), 0, "nothing ran before the restart");
    drop(lease);
    let Rig { _tmp, core, mock, client, root, .. } = rig;
    drop(client);
    core.shutdown().await;
    drop(core);
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(mock.clone()));
    let restarted = EngineCore::assemble(&root.join("data"), Arc::new(registry), HarnessId::Mock, None).unwrap();
    let rounds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = rounds.clone();
    restarted.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, _| {
        if event == "handoff_sweep_round" {
            counted.fetch_add(1, SeqCst);
        }
        false
    })));
    // The startup sweep issues the rejected first turn again, from the session doc.
    wait_for(|| mock_turns_with(&mock, "Continue redrive") == 1, "the successor's first turn after the restart").await;
    wait_for(|| rounds.load(SeqCst) >= 1, "a round of the startup sweep to finish").await;
    assert_eq!(mock_turns_with(&mock, "Continue redrive"), 1, "it ran exactly once");
    let attempts = restarted.doc_host.open(&successor).unwrap().doc().read_commands().unwrap();
    assert!(attempts.iter().any(|c| c.status == SessionCommandStatus::Applied), "{attempts:?}");
    assert!(!restarted.sessions.turn_in_flight(&source));
    restarted.shutdown().await;
}

// ---------------------------------------------------------------------------
// MCP-native mutations: refused for a handed-off chat, counted until they end
// ---------------------------------------------------------------------------

/// What the MCP server sends for a send_message: the engine call, wrapped for `agent_rpc`.
fn agent_send(target: &str, message: &str, text: &str) -> Value {
    json!({ "method": methods::QUEUE_MESSAGE, "params": {
        "chatId": target, "messageId": message, "text": text, "attachments": [], "holdForTurnEnd": false } })
}

/// An idle chat the predecessor's mutations are aimed at.
async fn send_target(rig: &Rig, name: &str) -> String {
    let target = launch(rig, &params(rig, name, "Start")).await.unwrap().chat_id;
    settle(rig, &target).await;
    target
}

/// Samples, at the successor's first command, how many of `source`'s calls still counted.
fn sample_calls_at_first_command(
    rig: &Rig,
    source: &str,
    successor: &Arc<std::sync::Mutex<Option<String>>>,
    hold_event: &'static str,
    hold: &Arc<std::sync::atomic::AtomicBool>,
    entered: &Arc<std::sync::atomic::AtomicBool>,
) -> Arc<std::sync::Mutex<Option<usize>>> {
    use std::sync::atomic::Ordering::SeqCst;
    let sampled = Arc::new(std::sync::Mutex::new(None::<usize>));
    let tokens = rig.core.sessions.agent_tokens();
    let (record, counted, ended, successor_of, held, seen) =
        (sampled.clone(), tokens.clone(), source.to_owned(), successor.clone(), hold.clone(), entered.clone());
    tokens.manager_status().set_test_hook(Some(Arc::new(move |event, chat| {
        if event == hold_event && chat == ended {
            // A request held after it was admitted, for as long as the test says.
            seen.store(true, SeqCst);
            return held.load(SeqCst);
        }
        if event == "command_execute" && successor_of.lock().unwrap().as_deref() == Some(chat) {
            record.lock().unwrap().get_or_insert(counted.calls_in_flight(&ended));
        }
        false
    })));
    sampled
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mutation_sent_after_the_commit_is_refused_for_the_predecessor_and_works_for_the_successor_and_users() {
    let rig = rig().await;
    let source = chat_mid_turn(&rig, "stale").await;
    let target = send_target(&rig, "stale-target").await;
    let lease = rig.core.sessions.agent_tokens().mint(&source, "stale-key", SPACE, &rig.core.device_id);
    let successor = hand_off_by_tool(&rig, lease.token(), "Continue stale", "stale-key").await;
    wait_for(|| !rig.core.sessions.turn_in_flight(&source), "the predecessor's turn to end").await;
    // Sent before the commit, arriving after it: refused, and nothing was delivered.
    let refused = call_tool(&rig, lease.token(), "agent_rpc", agent_send(&target, "late-1", "late word")).await.unwrap_err();
    assert!(refused.contains("handed off"), "{refused}");
    // The paired-device path asks to be admitted first: refused the same way.
    let refused = call_tool(&rig, lease.token(), "call_admit", json!({ "tool": "send_message" })).await.unwrap_err();
    assert!(refused.contains("handed off"), "{refused}");
    assert_eq!(mock_turns_with(&rig.mock, "late word"), 0);
    // The successor's own calls work, and so does a user's plain call.
    let successor_lease = rig.core.sessions.agent_tokens().mint(&successor, "stale-successor", SPACE, &rig.core.device_id);
    call_tool(&rig, successor_lease.token(), "agent_rpc", agent_send(&target, "succ-1", "from the successor")).await.unwrap();
    wait_for(|| mock_turns_with(&rig.mock, "from the successor") == 1, "the successor's send to land").await;
    // Not "from the user": every hand-off prompt says "not from the user", and
    // on a loaded host the successor's hand-off turn can start before this check.
    rig.client.call(methods::QUEUE_MESSAGE, json!({ "chatId": target, "messageId": "user-1", "text": "plain user call",
        "attachments": [], "holdForTurnEnd": false })).await.unwrap();
    wait_for(|| mock_turns_with(&rig.mock, "plain user call") == 1, "the user's send to land").await;
    rig.mock.release();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mutation_paused_after_admission_holds_the_successor_until_it_completes() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let rig = rig().await;
    let source = chat_mid_turn(&rig, "paused").await;
    let target = send_target(&rig, "paused-target").await;
    let lease = rig.core.sessions.agent_tokens().mint(&source, "paused-key", SPACE, &rig.core.device_id);
    let hold = Arc::new(AtomicBool::new(true));
    let entered = Arc::new(AtomicBool::new(false));
    let successor_slot = Arc::new(std::sync::Mutex::new(None::<String>));
    let sampled = sample_calls_at_first_command(&rig, &source, &successor_slot, "agent_rpc_admitted", &hold, &entered);
    let held_send = call_tool(&rig, lease.token(), "agent_rpc", agent_send(&target, "held-1", "held word"));
    let orchestrate = async {
        wait_for(|| entered.load(SeqCst), "the request to be admitted and held").await;
        let successor = hand_off_by_tool(&rig, lease.token(), "Continue paused", "paused-key").await;
        *successor_slot.lock().unwrap() = Some(successor.clone());
        wait_for(|| !rig.core.sessions.turn_in_flight(&source), "the predecessor's turn to end").await;
        // The run is over but an admitted request has not finished: no stop is recorded, the successor waits.
        assert_eq!(rig.core.sessions.agent_tokens().calls_in_flight(&source), 1);
        assert_eq!(rig.core.workspace.hand_off_awaiting_stop(&successor).as_deref(), Some(source.as_str()));
        assert_eq!(mock_turns_with(&rig.mock, "Continue paused"), 0);
        assert_eq!(mock_turns_with(&rig.mock, "held word"), 0);
        hold.store(false, SeqCst);
        wait_for(|| mock_turns_with(&rig.mock, "Continue paused") == 1, "the successor once the request completed").await;
    };
    let (sent, ()) = tokio::join!(held_send, orchestrate);
    sent.unwrap();
    assert_eq!(*sampled.lock().unwrap(), Some(0), "the admitted request was still running when the successor acted");
    wait_for(|| mock_turns_with(&rig.mock, "held word") == 1, "the held request's effect").await;
    rig.mock.release();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lease_admitted_before_the_commit_holds_the_successor_until_it_is_released() {
    use std::sync::atomic::AtomicBool;
    let rig = rig().await;
    let source = chat_mid_turn(&rig, "lease").await;
    let lease = rig.core.sessions.agent_tokens().mint(&source, "lease-key", SPACE, &rig.core.device_id);
    let admitted = call_tool(&rig, lease.token(), "call_admit", json!({ "tool": "peer_push_branch" })).await.unwrap();
    let id = admitted["lease"].as_str().unwrap().to_owned();
    assert_eq!(rig.core.sessions.agent_tokens().calls_in_flight(&source), 1);
    let successor_slot = Arc::new(std::sync::Mutex::new(None::<String>));
    let sampled = sample_calls_at_first_command(&rig, &source, &successor_slot, "no_such_hold", &Arc::new(AtomicBool::new(false)), &Arc::new(AtomicBool::new(false)));
    let successor = hand_off_by_tool(&rig, lease.token(), "Continue lease", "lease-key").await;
    *successor_slot.lock().unwrap() = Some(successor.clone());
    wait_for(|| !rig.core.sessions.turn_in_flight(&source), "the predecessor's turn to end").await;
    // The run is gone but the admitted mutation has not been released: the successor waits.
    assert_eq!(rig.core.workspace.hand_off_awaiting_stop(&successor).as_deref(), Some(source.as_str()));
    assert_eq!(mock_turns_with(&rig.mock, "Continue lease"), 0);
    // A new admission is refused, but the admitted call may finish and release.
    let refused = call_tool(&rig, lease.token(), "call_admit", json!({ "tool": "send_message" })).await.unwrap_err();
    assert!(refused.contains("handed off"), "{refused}");
    call_tool(&rig, lease.token(), "call_release", json!({ "lease": id })).await.unwrap();
    wait_for(|| mock_turns_with(&rig.mock, "Continue lease") == 1, "the successor once the lease was released").await;
    assert_eq!(*sampled.lock().unwrap(), Some(0), "the lease still counted when the successor acted");
    rig.mock.release();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replay_and_a_restart_with_an_admitted_mutation_pending_start_the_successor_once() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let rig = rig().await;
    let source = chat_mid_turn(&rig, "pending").await;
    let target = send_target(&rig, "pending-target").await;
    let lease = rig.core.sessions.agent_tokens().mint(&source, "pending-key", SPACE, &rig.core.device_id);
    let hold = Arc::new(AtomicBool::new(true));
    let entered = Arc::new(AtomicBool::new(false));
    let successor_slot = Arc::new(std::sync::Mutex::new(None::<String>));
    let _sampled = sample_calls_at_first_command(&rig, &source, &successor_slot, "agent_rpc_admitted", &hold, &entered);
    // One admitted request (held), and one lease for a paired-device mutation, both pending.
    let service = rig.core.rpc_service();
    let held_client = mast_rpc::memory_client(service);
    let token = lease.token().to_owned();
    let request = json!({ "token": token, "tool": "agent_rpc", "arguments": agent_send(&target, "pending-1", "restart word") });
    let held = tokio::spawn(async move { held_client.call(mast_proto::agent_tools::TOOL_CALL_METHOD, request).await });
    wait_for(|| entered.load(SeqCst), "the request to be admitted and held").await;
    call_tool(&rig, lease.token(), "call_admit", json!({ "tool": "peer_push_branch" })).await.unwrap();
    let successor = hand_off_by_tool(&rig, lease.token(), "Continue pending", "pending-key").await;
    *successor_slot.lock().unwrap() = Some(successor.clone());
    // A replay of the hand-off changes nothing: the same successor, still held, no second turn.
    let chats = rig.core.workspace.read_chats().unwrap().len();
    assert_eq!(hand_off_by_tool(&rig, lease.token(), "Continue pending", "pending-key").await, successor);
    assert_eq!(rig.core.workspace.read_chats().unwrap().len(), chats);
    wait_for(|| !rig.core.sessions.turn_in_flight(&source), "the predecessor's turn to end").await;
    assert_eq!(rig.core.workspace.hand_off_awaiting_stop(&successor).as_deref(), Some(source.as_str()));
    assert_eq!(mock_turns_with(&rig.mock, "Continue pending"), 0);
    // The engine restarts with both pending: they died with it, the registry still holds the successor.
    drop(lease);
    let Rig { _tmp, core, mock, client, root, .. } = rig;
    drop(client);
    core.shutdown().await;
    drop(core);
    held.abort();
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(mock.clone()));
    let restarted = EngineCore::assemble(&root.join("data"), Arc::new(registry), HarnessId::Mock, None).unwrap();
    let rounds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = rounds.clone();
    restarted.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, _| {
        if event == "handoff_sweep_round" {
            counted.fetch_add(1, SeqCst);
        }
        false
    })));
    wait_for(|| mock_turns_with(&mock, "Continue pending") == 1, "the successor's first turn after the restart").await;
    wait_for(|| rounds.load(SeqCst) >= 1, "a round of the startup sweep to finish").await;
    assert_eq!(mock_turns_with(&mock, "Continue pending"), 1, "dispatched exactly once");
    assert_eq!(mock_turns_with(&mock, "restart word"), 0, "the request that died with the engine was not run");
    assert!(restarted.workspace.hand_off_awaiting_stop(&successor).is_none());
    assert!(!restarted.sessions.turn_in_flight(&source), "the predecessor stayed ended");
    mock.release();
    restarted.shutdown().await;
}

// ---- directive hand-off enforcement (IS-T2, case C2/C8) --------------------------

const PM_007_RULE: &str = "One job per slot a/b/c, cap 3 total.";
const SLOT_RULE: &str = "Desktop slots a\u{2013}f; heavy cap 2 in a\u{2013}d, 1 in e/f.";

/// PM-007's wording is a rule David approved; the Space root slot rule then
/// replaces it. Returns the views of the two directives read back from the
/// ledger, `(old, new)`, so a test asserts the labels the ledger allocated.
async fn seed_slot_supersession(
    rig: &Rig,
) -> (mast_proto::directives::DirectiveView, mast_proto::directives::DirectiveView) {
    async fn propose(rig: &Rig, text: &str, supersedes: Value, op: &str) -> String {
        let reply = rig
            .client
            .call(
                methods::PROPOSE_DIRECTIVE,
                json!({ "spaceId": SPACE, "scope": { "scope": "spaceRoot" }, "kind": "rule",
                        "topic": "cargo.slots", "text": text, "supersedes": supersedes, "operationId": op }),
            )
            .await
            .unwrap();
        reply["directiveId"].as_str().unwrap().to_owned()
    }
    let old = propose(rig, PM_007_RULE, json!([]), "pm-007").await;
    let new = propose(rig, SLOT_RULE, json!([old.clone()]), "slot-rule").await;
    let views = rig.core.workspace.directive_views(SPACE, chrono::Utc::now().timestamp_millis());
    let find = |id: &str| views.iter().find(|view| view.id == id).cloned().expect("the directive");
    let (old, new) = (find(&old), find(&new));
    assert!(matches!(old.status, mast_proto::directives::DirectiveStatus::Superseded { .. }), "{:?}", old.status);
    assert!(new.in_force());
    (old, new)
}

/// Every claim the successor of a hand-off must meet after the supersession.
fn assert_successor_sees_the_supersession(
    prompt: &str,
    old: &mast_proto::directives::DirectiveView,
    new: &mast_proto::directives::DirectiveView,
) {
    let in_force = prompt.find("In force:").expect("an In force section");
    let retired = prompt.find("Retired \u{2014} ignore this wording").expect("a Retired section");
    assert!(in_force < retired, "{prompt}");
    assert!(
        prompt[in_force..retired].contains(&format!("{} [rule \u{b7} cargo.slots] {SLOT_RULE}", new.label)),
        "{} is not under In force:\n{prompt}",
        new.label
    );
    assert!(
        prompt[retired..].contains(&format!("{} \"{PM_007_RULE}\" \u{2192} {}.", old.label, new.label)),
        "{} is not under Retired:\n{prompt}",
        old.label
    );
    assert_eq!(prompt.matches("cap 3").count(), 1, "\"cap 3\" appears only on the Retired line:\n{prompt}");
}

/// Runs a Manager's automatic hand-off after the slot supersession, with a
/// status that still quotes the retired rule. Returns the source chat, the
/// successor, and the retired and replacing directives read from the ledger.
async fn manager_hand_off_after_supersession(
    rig: &Rig,
    op: &str,
) -> (String, String, mast_proto::directives::DirectiveView, mast_proto::directives::DirectiveView, String) {
    mark_project(rig).await;
    let source = launch(rig, &manager_params(rig, op, "Start managing")).await.unwrap().chat_id;
    wait_for(|| manager_chat(rig).as_deref() == Some(source.as_str()), "Manager role").await;
    settle(rig, &source).await;
    let (old, new) = seed_slot_supersession(rig).await;
    let proposal = propose_as_agent(rig, &source, &format!("{op}-proposal")).await;
    // The status still quotes the retired rule under Decisions and Standing preferences.
    let lease = rig.core.sessions.agent_tokens().mint(&source, &format!("{op}-status"), SPACE, &rig.core.device_id);
    let sections = mast_proto::MANAGER_STATUS_SECTIONS
        .iter()
        .map(|section| {
            let body = if ["Decisions", "Standing preferences"].contains(section) {
                "- One job per slot a/b/c, cap 3 total (user, 11-20)"
            } else {
                "project continuity evidence"
            };
            format!("## {section}\n{body}\n\n")
        })
        .collect::<String>();
    rig.client.call(mast_proto::agent_tools::TOOL_CALL_METHOD, json!({ "token": lease.token(), "tool": "artifact_publish", "arguments": {
        "title": "Manager status", "role": "manager-status", "content": format!("Updated: 2026-01-01 12:00\n\n{sections}"),
        "note": "checkpoint", "idempotencyKey": format!("{op}-status")
    }})).await.unwrap();
    rig.client.call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, json!({ "chatId": source, "prompt": { "text": "Trigger the handoff [hold]" }, "operationId": format!("{op}-threshold-turn") })).await.unwrap();
    wait_for(|| rig.core.sessions.turn_in_flight(&source), "threshold turn start").await;
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    rig.mock.release();
    wait_for(|| manager_chat(rig).is_some_and(|chat| chat != source), "automatic successor").await;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("project continuity evidence")), "successor first turn").await;
    let successor = manager_chat(rig).unwrap();
    (source, successor, old, new, proposal)
}

const PROPOSAL_TEXT: &str = "Release notes are drafted on Fridays.";

/// An agent's own proposal: recorded, and not in force until David approves it.
async fn propose_as_agent(rig: &Rig, chat: &str, key: &str) -> String {
    let lease = rig.core.sessions.agent_tokens().mint(chat, key, SPACE, &rig.core.device_id);
    let reply = rig.client.call(mast_proto::agent_tools::TOOL_CALL_METHOD, json!({
        "token": lease.token(), "tool": "directive_propose",
        "arguments": { "text": PROPOSAL_TEXT, "topic": "release.notes", "idempotencyKey": key }
    })).await.unwrap();
    let id = reply["directiveId"].as_str().expect("a directive id").to_owned();
    let views = rig.core.workspace.directive_views(SPACE, chrono::Utc::now().timestamp_millis());
    assert!(!views.iter().find(|view| view.id == id).unwrap().in_force(), "an agent proposal is not in force");
    id
}

#[tokio::test(flavor = "multi_thread")]
async fn a_manager_successor_gets_the_directive_list_and_a_substituted_status() {
    let rig = rig().await;
    let (_source, successor, old, new, proposal) = manager_hand_off_after_supersession(&rig, "directive-manager").await;
    let prompt = rig.mock.turns().iter().find(|turn| turn.prompt.contains("project continuity evidence")).unwrap().prompt.clone();

    assert_successor_sees_the_supersession(&prompt, &old, &new);
    // The pending agent proposal is shown, and marked as not in force.
    let proposed = prompt.find("Proposed, NOT in force").expect("a Proposed section");
    let retired = prompt.find("Retired \u{2014} ignore this wording").unwrap();
    assert!(proposed < retired && prompt[proposed..retired].contains(PROPOSAL_TEXT), "{prompt}");
    let in_force = prompt.find("In force:").unwrap();
    assert!(!prompt[in_force..proposed].contains(PROPOSAL_TEXT), "the proposal is not under In force:\n{prompt}");
    let _ = proposal;
    assert!(prompt.contains(&format!("Replaced by Mast with the current directive set ({}; see <mast_directives>).", new.label)), "{prompt}");
    assert!(!prompt.contains("(user, 11-20)"), "the stale bullet is not in the seed:\n{prompt}");
    for heading in mast_proto::MANAGER_STATUS_SECTIONS {
        assert!(prompt.contains(&format!("## {heading}")), "the heading {heading} stays");
    }
    // One generation was recorded for the hand-off, with no holder chat.
    let revisions = rig.core.workspace.directive_set_revisions(SPACE);
    assert_eq!(revisions.len(), 1, "{revisions:?}");
    assert_eq!(revisions[0].holder_chat_id, None);
    // The successor's row names the revision its hand-off was given.
    assert_eq!(rig.core.workspace.hand_off_directive_revision(&successor).as_deref(), Some(revisions[0].id.as_str()));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_later_approval_reaches_the_live_successor_as_a_new_revision_without_a_restart() {
    let rig = rig().await;
    let (_source, successor, _old, new, proposal) = manager_hand_off_after_supersession(&rig, "directive-live").await;
    let workspace = &rig.core.workspace;
    let before = workspace.selected_instruction_revision(&successor).expect("the successor's revision");
    let before_body = workspace.instruction_revision(&before.revision_id).unwrap().body;
    assert_eq!(before_body.envelope_version, 2, "the launch revision carries the directive block");
    let section = before_body.directives.as_ref().expect("a directive section");
    let before_key = section.delivery_key.clone();
    assert!(section.block.contains(&new.label));
    assert!(section.block.contains("Proposed, NOT in force") && section.block.contains(PROPOSAL_TEXT));

    // David approves the pending proposal; nothing about the successor is restarted.
    rig.client.call(
        methods::REVIEW_DIRECTIVES,
        json!({ "spaceId": SPACE, "decisions": [{ "directiveId": proposal, "action": "approve" }], "operationId": "approve-proposal" }),
    ).await.unwrap();
    continue_chat(&rig, &successor, "live-next-turn", "Next step").await.unwrap();
    wait_for(|| workspace.selected_instruction_revision(&successor).is_some_and(|pin| pin.revision_id != before.revision_id), "the refreshed revision").await;

    let after = workspace.selected_instruction_revision(&successor).unwrap();
    let after_body = workspace.instruction_revision(&after.revision_id).unwrap().body;
    assert_eq!(after_body.envelope_version, 2);
    let section = after_body.directives.as_ref().unwrap();
    assert_ne!(section.delivery_key, before_key);
    let in_force = section.block.find("In force:").unwrap();
    let proposed = section.block.find("Proposed, NOT in force");
    assert!(section.block[in_force..proposed.unwrap_or(section.block.len())].contains(PROPOSAL_TEXT), "approved, so under In force:\n{}", section.block);
    assert!(proposed.is_none(), "nothing is pending now:\n{}", section.block);
    // Same chat, same role holder, no second successor.
    assert_eq!(manager_chat(&rig).as_deref(), Some(successor.as_str()));
    // A further message with nothing new changes nothing, and a replay of the
    // same refresh (the same operation ids) is not an error.
    continue_chat(&rig, &successor, "live-next-turn-2", "And another").await.unwrap();
    settle(&rig, &successor).await;
    assert_eq!(workspace.selected_instruction_revision(&successor).unwrap().revision_id, after.revision_id);
    rig.core.shutdown().await;
}

async fn wait_for_first_role_turn(rig: &Rig, chat: &str) {
    wait_for(
        || {
            rig.core.sessions.session_status(chat).is_some_and(|session| {
                session.status == mast_proto::SessionStatus::Idle
                    && session.last_completed_turn.is_some()
            })
        },
        "the first role turn to complete",
    )
    .await;
}

async fn continue_role_at_context(rig: &Rig, chat: &str, op: &str, prompt: &str, tokens: u64) {
    let (_, mut events) = rig.core.sessions.subscribe(chat, 0).unwrap();
    let acknowledgement = format!("ack {op}");
    continue_chat(rig, chat, op, &format!("{prompt} [ack:{op}] [hold]")).await.unwrap();
    // A working status can precede the harness starting and clearing context.
    // Only this held prompt's acknowledgement proves it reached the harness.
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let event = events.recv().await.expect("the role's event stream");
            if matches!(event.event, mast_proto::AgentEvent::TextDelta { text } if text == acknowledgement) {
                break;
            }
        }
    })
    .await
    .expect("the held threshold turn to reply");
    rig.core.doc_host.open(chat).unwrap().doc()
        .update_context_usage(Some(tokens), Some(100)).unwrap();
    rig.mock.release();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_assistant_successor_with_no_status_gets_the_directive_list_once() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &assistant_params(&rig, "directive-assistant", "Start assisting")).await.unwrap().chat_id;
    wait_for(|| assistant_chat(&rig).as_deref() == Some(source.as_str()), "Assistant role").await;
    wait_for_first_role_turn(&rig, &source).await;
    let (old, new) = seed_slot_supersession(&rig).await;
    let source_chat = rig.core.workspace.chat(&source).unwrap().unwrap();
    rig.core.sessions.agent_tokens().personal_assistant().set(&source_chat).unwrap();
    continue_role_at_context(&rig, &source, "directive-assistant-at", "At threshold", 80).await;
    wait_for(|| assistant_chat(&rig).is_some_and(|chat| chat != source), "assistant successor").await;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("personal assistant role") && turn.prompt.contains(&source)), "successor first turn").await;
    let prompt = rig.mock.turns().iter().find(|turn| turn.prompt.contains("personal assistant role")).unwrap().prompt.clone();
    assert_successor_sees_the_supersession(&prompt, &old, &new);
    assert_eq!(prompt.matches("<mast_directives").count(), 1, "the block is added once:\n{prompt}");
    // One generation was recorded for the hand-off.
    assert_eq!(rig.core.workspace.directive_set_revisions(SPACE).len(), 1);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_ledger_adds_nothing_to_a_hand_off() {
    let rig = rig().await;
    mark_project(&rig).await;
    let now = chrono::Utc::now().timestamp_millis();
    assert!(mast_engine::directives::render::handoff_directives(&rig.core.workspace, SPACE, &rig.item, None, now).is_none());
    assert!(rig.core.workspace.directive_set_revisions(SPACE).is_empty(), "no ledger, no generation");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_generation_is_recorded_once_per_change_and_reused_otherwise() {
    use mast_engine::directives::render::{handoff_directives, record_generation};
    let rig = rig().await;
    mark_project(&rig).await;
    let (_old, _new) = seed_slot_supersession(&rig).await;
    let workspace = &rig.core.workspace;
    let now = || chrono::Utc::now().timestamp_millis();
    let views = workspace.directive_views(SPACE, now());

    let first = record_generation(workspace, SPACE, Some(rig.item.as_str()), &views).unwrap().expect("a revision");
    // The same set again, and a hand-off over it, reuse the revision.
    assert_eq!(record_generation(workspace, SPACE, Some(rig.item.as_str()), &views).unwrap().as_deref(), Some(first.as_str()));
    let handed = handoff_directives(workspace, SPACE, &rig.item, None, now()).expect("a block");
    assert_eq!(handed.revision_id.as_deref(), Some(first.as_str()));
    assert!(handed.text.contains(&format!("set revision {first}")), "{}", handed.text);
    let revisions = workspace.directive_set_revisions(SPACE);
    assert_eq!(revisions.len(), 1, "{revisions:?}");
    assert_eq!((revisions[0].generation, revisions[0].holder_chat_id.clone()), (1, None));

    // A new directive is the next generation, once.
    rig.client.call(
        methods::PROPOSE_DIRECTIVE,
        json!({ "spaceId": SPACE, "scope": { "scope": "spaceRoot" }, "kind": "decision",
                "topic": "item-page.layout", "text": "Item page uses option A.", "operationId": "gen-two" }),
    ).await.unwrap();
    let views = workspace.directive_views(SPACE, now());
    let second = record_generation(workspace, SPACE, Some(rig.item.as_str()), &views).unwrap().expect("a revision");
    assert_ne!(second, first);
    assert_eq!(record_generation(workspace, SPACE, Some(rig.item.as_str()), &views).unwrap().as_deref(), Some(second.as_str()));
    let generations: Vec<u32> = workspace.directive_set_revisions(SPACE).iter().map(|revision| revision.generation).collect();
    assert_eq!(generations, [1, 2]);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_manager_successor_with_no_status_still_gets_the_directive_list() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "directive-nostatus", "Start managing")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(source.as_str()), "Manager role").await;
    wait_for_first_role_turn(&rig, &source).await;
    let (old, new) = seed_slot_supersession(&rig).await;
    continue_role_at_context(&rig, &source, "directive-nostatus-turn", "Trigger the handoff", 92).await;
    wait_for(|| manager_chat(&rig).is_some_and(|chat| chat != source), "automatic successor").await;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("No readable Manager status is available")), "successor first turn").await;
    let prompt = rig.mock.turns().iter().find(|turn| turn.prompt.contains("No readable Manager status is available")).unwrap().prompt.clone();
    assert_successor_sees_the_supersession(&prompt, &old, &new);
    assert_eq!(prompt.matches("<mast_directives").count(), 1, "added once:\n{prompt}");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_coordinator_successor_gets_the_directive_list_and_a_substituted_status() {
    let rig = rig().await;
    let (source, worker) = coordinator_with_worker(&rig, "dir-coord").await;
    // The Retired list is what changed since the predecessor started.
    let (old, new) = seed_slot_supersession(&rig).await;
    rig.mock.hold_matching(Some("for the Coordinator status"));
    continue_chat(&rig, &source, "dir-coord-turn", "dir-coord-turn [hold]").await.unwrap();
    wait_for_prompt(&rig, "dir-coord-turn [hold]", "the limit turn to start").await;
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(250_000), Some(1_000_000)).unwrap();
    rig.mock.release();
    wait_for(|| coordinator_nudges(&rig.mock) == 1, "the status request").await;
    publish_coordinator_status(
        &rig, &source, "dir-coord-status",
        "Updated: now\n\n## Goal\ncoordinator-status-evidence\n\n## Decisions\n- One job per slot a/b/c, cap 3 total (user, 11-20)\n",
    ).await;
    rig.mock.hold_matching(None);
    rig.mock.release();
    wait_for(|| rig.core.workspace.chat(&source).unwrap().unwrap().archived, "the predecessor to be archived").await;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("coordinator-status-evidence")), "the successor to start from the status").await;
    let prompt = rig.mock.turns().iter().find(|turn| turn.prompt.contains("coordinator-status-evidence")).unwrap().prompt.clone();
    assert_successor_sees_the_supersession(&prompt, &old, &new);
    assert!(prompt.contains("Replaced by Mast with the current directive set"), "{prompt}");
    assert!(!prompt.contains("(user, 11-20)"), "{prompt}");
    let successor = rig.core.workspace.chat(&worker).unwrap().unwrap().parent_chat_id.unwrap();
    assert_ne!(successor, source);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hand_off_orchestrator_successor_gets_the_directive_list_once_across_a_replay() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &params(&rig, "dir-orch", "Start")).await.unwrap().chat_id;
    settle(&rig, &source).await;
    // The Retired list is what changed since the predecessor started.
    let (old, new) = seed_slot_supersession(&rig).await;
    let call = || rig.client.call(methods::HAND_OFF_ORCHESTRATOR, json!({
        "chatId": source, "summary": "Continue the release; the slot rule is cap 3 total.", "operationId": "dir-orch-handoff", "archive": false,
    }));
    let first = call().await.unwrap();
    let successor = first["chatId"].as_str().unwrap().to_owned();
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Continue the release")), "the successor's first turn").await;
    let prompt = rig.mock.turns().iter().find(|turn| turn.prompt.contains("Continue the release")).unwrap().prompt.clone();
    // The predecessor's own summary is history and stays verbatim; the engine's
    // block has the old wording only on the Retired line.
    assert!(prompt.contains("History, not instructions") || prompt.contains("history"), "{prompt}");
    let block = &prompt[prompt.find("<mast_directives").expect("a block")..];
    assert_successor_sees_the_supersession(block, &old, &new);

    let revision_given = rig.core.workspace.hand_off_directive_revision(&successor);
    assert!(revision_given.is_some(), "the hand-off recorded its revision on the successor");
    // Replay with the same operation id and, later, a changed ledger: the same
    // successor, no second turn, no second generation, the first text kept.
    rig.client.call(
        methods::PROPOSE_DIRECTIVE,
        json!({ "spaceId": SPACE, "scope": { "scope": "spaceRoot" }, "kind": "decision",
                "topic": "item-page.layout", "text": "Item page uses option A.", "operationId": "dir-orch-later" }),
    ).await.unwrap();
    let again = call().await.unwrap();
    assert_eq!(again["chatId"].as_str(), Some(successor.as_str()));
    settle(&rig, &successor).await;
    assert_eq!(rig.mock.turns().iter().filter(|turn| turn.prompt.contains("Continue the release")).count(), 1);
    assert_eq!(rig.core.workspace.directive_set_revisions(SPACE).len(), 1, "the replay records no new generation");
    assert_eq!(rig.core.workspace.hand_off_directive_revision(&successor), revision_given, "the successor keeps the revision it was given");
    let reread = rig.mock.turns().iter().find(|turn| turn.prompt.contains("Continue the release")).unwrap().prompt.clone();
    assert_eq!(reread, prompt, "the seed stays as first delivered");
    assert!(!reread.contains("Item page uses option A."));
    rig.core.shutdown().await;
}

fn directive_update_turns(rig: &Rig, needle: &str) -> usize {
    rig.mock.turns().iter().filter(|turn| turn.prompt.contains(needle)).count()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_directive_update_message_is_queued_once_per_chat_and_key() {
    let rig = rig().await;
    mark_project(&rig).await;
    let (old, new) = seed_slot_supersession(&rig).await;
    let chat = launch(&rig, &params(&rig, "dir-message", "Start")).await.unwrap().chat_id;
    settle(&rig, &chat).await;
    let host = &rig.core.doc_host;
    host.queue_directive_update_for_test(&chat, &rig.item, "key-one").unwrap();
    host.queue_directive_update_for_test(&chat, &rig.item, "key-one").unwrap();
    wait_for(|| directive_update_turns(&rig, "directive update key-one") == 1, "the update message").await;
    settle(&rig, &chat).await;
    assert_eq!(directive_update_turns(&rig, "directive update key-one"), 1, "a repeat is a no-op");
    let text = rig.mock.turns().iter().find(|turn| turn.prompt.contains("directive update key-one")).unwrap().prompt.clone();
    assert!(text.contains(&new.label) && text.contains("replaces every earlier list"), "{text}");
    // IS-T4: the same single message names the retirement.
    assert_eq!(text.matches("Retirements in this list:").count(), 1, "{text}");
    assert!(text.contains(&format!("{} is replaced by {}.", old.label, new.label)), "{text}");
    // A different key is a new update.
    host.queue_directive_update_for_test(&chat, &rig.item, "key-two").unwrap();
    wait_for(|| directive_update_turns(&rig, "directive update key-two") == 1, "the second update").await;
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_set_that_became_empty_sends_a_message_saying_so() {
    let rig = rig().await;
    mark_project(&rig).await;
    let chat = launch(&rig, &params(&rig, "dir-empty", "Start")).await.unwrap().chat_id;
    settle(&rig, &chat).await;
    // An empty key stands for "no directives now".
    rig.core.doc_host.queue_directive_update_for_test(&chat, &rig.item, "").unwrap();
    wait_for(|| directive_update_turns(&rig, "The directive list is now empty") == 1, "the empty-set message").await;
    rig.core.doc_host.queue_directive_update_for_test(&chat, &rig.item, "").unwrap();
    settle(&rig, &chat).await;
    assert_eq!(directive_update_turns(&rig, "The directive list is now empty"), 1);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_set_over_the_revision_limit_records_nothing_and_keeps_the_hand_off_going() {
    let rig = rig().await;
    mark_project(&rig).await;
    for n in 0..61 {
        rig.client.call(
            methods::PROPOSE_DIRECTIVE,
            json!({ "spaceId": SPACE, "scope": { "scope": "spaceRoot" }, "kind": "rule",
                    "topic": format!("topic.{n}"), "text": format!("Rule number {n} stands."), "operationId": format!("bulk-{n}") }),
        ).await.unwrap();
    }
    let now = chrono::Utc::now().timestamp_millis();
    let handed = mast_engine::directives::render::handoff_directives(&rig.core.workspace, SPACE, &rig.item, None, now).expect("a block");
    assert_eq!(handed.revision_id, None, "over 60 entries nothing is recorded");
    assert!(rig.core.workspace.directive_set_revisions(SPACE).is_empty());
    assert!(handed.overflow.rules_over_budget);
    assert!(handed.text.contains("directive_list"), "{}", handed.text);
    for n in 0..61 {
        assert!(handed.text.contains(&format!("Rule number {n} stands.")), "rule {n} is never dropped");
    }
    // David is told: one fyi notice on the project, with the real numbers.
    let inputs = rig.core.workspace.work_outline_inputs(SPACE);
    let requests = mast_doc::materialize_work_outline(SPACE, &inputs).user_action_requests;
    let key = format!("directives-overflow:{}", rig.item);
    let notice = requests.iter().find(|request| request.dedupe_key.as_deref() == Some(key.as_str())).expect("the overflow notice");
    assert_eq!(notice.work_item_id, rig.item);
    assert_eq!(notice.kind, Some(mast_proto::work_outline_user_actions::UserActionKind::Notice));
    assert_eq!(notice.priority, Some(mast_proto::work_outline_user_actions::UserActionPriority::Fyi));
    let detail = notice.info.clone().unwrap_or_default();
    assert!(detail.contains("61 entries") && detail.contains("rules and decisions alone"), "{detail}");
    assert!(!detail.contains("0 preferences") && !detail.contains("0 proposals"), "{detail}");
    // A second hand-off raises no second request.
    mast_engine::directives::render::handoff_directives(&rig.core.workspace, SPACE, &rig.item, None, now).unwrap();
    let again = mast_doc::materialize_work_outline(SPACE, &rig.core.workspace.work_outline_inputs(SPACE)).user_action_requests;
    assert_eq!(again.iter().filter(|request| request.dedupe_key.as_deref() == Some(key.as_str())).count(), 1);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_marker_word_in_the_last_user_message_nudges_a_manager_once() {
    let rig = rig().await;
    mark_project(&rig).await;
    let source = launch(&rig, &manager_params(&rig, "dir-marker", "Start managing")).await.unwrap().chat_id;
    wait_for(|| manager_chat(&rig).as_deref() == Some(source.as_str()), "Manager role").await;
    settle(&rig, &source).await;
    continue_chat(&rig, &source, "marker-1", "From now on, run the targeted tests first").await.unwrap();
    wait_for(|| directive_update_turns(&rig, "directive check]") == 1, "the nudge").await;
    settle(&rig, &source).await;
    assert_eq!(directive_update_turns(&rig, "directive check]"), 1, "once per user message");
    // A message without a marker word is not nudged.
    continue_chat(&rig, &source, "marker-2", "Thanks, looks good").await.unwrap();
    settle(&rig, &source).await;
    assert_eq!(directive_update_turns(&rig, "directive check]"), 1);
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// Roles A2: Coordinator, nested item roles, the completion rule.
// ---------------------------------------------------------------------------

use mast_proto::StandingRoleKind::Coordinator;

async fn start_role(
    rig: &Rig,
    kind: mast_proto::StandingRoleKind,
    item: &str,
    op: &str,
    parent: Option<&str>,
) -> Result<String, WorkOutlineError> {
    let mut p = params(rig, op, "Run this slice");
    p.work_item_id = item.into();
    p.parent_chat_id = parent.map(str::to_owned);
    p.standing_role = Some(kind);
    let chat = launch(rig, &p).await?.chat_id;
    wait_for(|| rig.core.workspace.standing_role_chat(kind, item).as_deref() == Some(chat.as_str()), "role holder").await;
    Ok(chat)
}

async fn complete_item(rig: &Rig, item: &str, op: &str) {
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "updateWorkItem", "workItemId": item, "changes": { "status": "completed" }, "operationId": op }),
        )
        .await
        .unwrap();
}

/// What the wake router sees on a status change: the chat rows, then the outline.
async fn wake_pass(rig: &Rig) {
    rig.core.orchestrator_wakes.ingest_chats(&rig.core.workspace.read_chats().unwrap()).await;
    rig.core.orchestrator_wakes.ingest_snapshot(&outline(rig)).await;
}

fn parent_of(rig: &Rig, chat: &str) -> Option<String> {
    rig.core.workspace.chat(chat).unwrap().unwrap().parent_chat_id
}

fn final_status_wakes(core: &EngineCore, chat: &str) -> usize {
    let status = core.orchestrator_wakes.status(chat);
    // An event can be both held and in the recent log: count it once.
    status.held.iter().chain(&status.recent)
        .filter(|e| e.summary.contains("Your item is complete"))
        .map(|e| e.id.as_str())
        .collect::<std::collections::HashSet<_>>()
        .len()
}

fn held_report(core: &EngineCore, chat: &str, text: &str) -> bool {
    core.orchestrator_wakes.status(chat).held.iter().any(|e| e.report.as_deref() == Some(text))
}

async fn role_tool(rig: &Rig, chat: &str, key: &str, tool: &str, arguments: Value) -> Result<Value, String> {
    let lease = rig.core.sessions.agent_tokens().mint(chat, key, SPACE, &rig.core.device_id);
    rig.client
        .call(mast_proto::agent_tools::TOOL_CALL_METHOD, json!({ "token": lease.token(), "tool": tool, "arguments": arguments }))
        .await
        .map_err(|e| e.to_string())
}

#[tokio::test(flavor = "multi_thread")]
async fn completion_reparents_sub_roles_and_workers_moves_wakes_and_tells_the_holder_once() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    let nested = lead_item(&rig, "Nested", Some(&slice), json!({})).await;
    let sub = start_role(&rig, Lead, &nested, "sub", Some(&lead)).await.unwrap();
    let leaf = lead_item(&rig, "Leaf", Some(&slice), json!({})).await;
    let worker = start_worker(&rig, &leaf, "leaf", &lead).await.unwrap();
    rig.core.orchestrator_wakes.ingest_chats(&rig.core.workspace.read_chats().unwrap()).await;
    rig.core.orchestrator_wakes.report_to_parent(&worker, "LEAF-DONE-REPORT").await.unwrap();
    assert!(held_report(&rig.core, &lead, "LEAF-DONE-REPORT"));

    // Nothing moves while the item is open.
    wake_pass(&rig).await;
    assert_eq!(parent_of(&rig, &sub).as_deref(), Some(lead.as_str()));
    assert_eq!(final_status_wakes(&rig.core, &lead), 0);

    complete_item(&rig, &slice, "complete-slice").await;
    wake_pass(&rig).await;
    assert_eq!(parent_of(&rig, &sub).as_deref(), Some(manager.as_str()), "an open sub-role moves up");
    assert_eq!(parent_of(&rig, &worker).as_deref(), Some(manager.as_str()), "so does a worker");
    assert!(held_report(&rig.core, &manager, "LEAF-DONE-REPORT"), "the pending wake moved up");
    assert!(!held_report(&rig.core, &lead, "LEAF-DONE-REPORT"));
    assert_eq!(final_status_wakes(&rig.core, &lead), 1, "the holder is told to send its final status");
    assert_eq!(final_status_wakes(&rig.core, &manager), 0, "the final-status wake never moves up");
    assert!(rig.core.workspace.standing_role_completion_notified(Lead, &slice));

    // A repeat pass, and one after the wake dedupe window expired, change nothing.
    wake_pass(&rig).await;
    rig.core.orchestrator_wakes.test_advance_clock(86_400_000);
    wake_pass(&rig).await;
    wake_pass(&rig).await;
    assert_eq!(final_status_wakes(&rig.core, &lead), 1);
    // The moved report may since have been delivered; it is never doubled.
    let status = rig.core.orchestrator_wakes.status(&manager);
    let copies: std::collections::HashSet<_> = status.held.iter().chain(&status.recent)
        .filter(|e| e.report.as_deref() == Some("LEAF-DONE-REPORT")).map(|e| e.id.clone()).collect();
    assert!(copies.len() <= 1, "{status:?}");
    assert_eq!(parent_of(&rig, &sub).as_deref(), Some(manager.as_str()));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn completion_during_a_hand_off_moves_wakes_and_reparents() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    settle(&rig, &lead).await;
    let leaf = lead_item(&rig, "Leaf", Some(&slice), json!({})).await;
    let worker = start_worker(&rig, &leaf, "leaf", &lead).await.unwrap();
    rig.client
        .call(methods::HAND_OFF_ORCHESTRATOR, json!({ "chatId": lead, "summary": "Continue", "operationId": "lead-handoff" }))
        .await
        .unwrap();
    wait_for(|| rig.core.workspace.standing_role_chat(Lead, &slice).is_some_and(|chat| chat != lead), "Lead successor").await;
    let successor = rig.core.workspace.standing_role_chat(Lead, &slice).unwrap();
    rig.core.orchestrator_wakes.ingest_chats(&rig.core.workspace.read_chats().unwrap()).await;
    rig.core.orchestrator_wakes.report_to_parent(&worker, "REPORT-AFTER-HANDOFF").await.unwrap();
    assert!(held_report(&rig.core, &successor, "REPORT-AFTER-HANDOFF"));
    complete_item(&rig, &slice, "complete-slice").await;
    wake_pass(&rig).await;
    // The successor is the holder now: its work moves to the Manager and it is told once.
    assert_eq!(parent_of(&rig, &worker).as_deref(), Some(manager.as_str()));
    assert!(held_report(&rig.core, &manager, "REPORT-AFTER-HANDOFF"));
    assert_eq!(final_status_wakes(&rig.core, &successor), 1);
    assert_eq!(final_status_wakes(&rig.core, &lead), 0, "the predecessor is not told");
    rig.core.shutdown().await;
}

/// A worker under a handed-off Lead, with a report held for the successor
/// and a snapshot of the chats read before anything below moves it.
struct StaleRig {
    rig: Rig,
    manager: String,
    slice: String,
    worker: String,
    successor: String,
    before: Vec<mast_proto::Chat>,
}

async fn stale_rig(report: &str) -> StaleRig {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    settle(&rig, &lead).await;
    let leaf = lead_item(&rig, "Leaf", Some(&slice), json!({})).await;
    let worker = start_worker(&rig, &leaf, "leaf", &lead).await.unwrap();
    rig.client
        .call(methods::HAND_OFF_ORCHESTRATOR, json!({ "chatId": lead, "summary": "Continue", "operationId": "lead-handoff" }))
        .await
        .unwrap();
    wait_for(|| rig.core.workspace.standing_role_chat(Lead, &slice).is_some_and(|chat| chat != lead), "Lead successor").await;
    let successor = rig.core.workspace.standing_role_chat(Lead, &slice).unwrap();
    // The rows carry their launch roles, so recording one republishes the chats.
    rig.core.workspace.set_chat_launch_role_if_absent(&worker, mast_proto::LaunchRole::Worker).unwrap();
    rig.core.workspace.set_chat_launch_role_if_absent(&successor, mast_proto::LaunchRole::Lead).unwrap();
    let before = rig.core.workspace.read_chats().unwrap();
    let role_of = |id: &str| before.iter().find(|chat| chat.id == id).and_then(|chat| chat.launch_role);
    assert!(role_of(&worker).is_some() && role_of(&successor).is_some());
    rig.core.orchestrator_wakes.ingest_chats(&before).await;
    rig.core.orchestrator_wakes.report_to_parent(&worker, report).await.unwrap();
    assert!(held_report(&rig.core, &successor, report));
    StaleRig { rig, manager, slice, worker, successor, before }
}

/// MUI-v035: an ingest that read the stored rows before a completion's
/// re-parent, and applies them after it, would take the worker's old parent
/// for a move and send its held report back to the completed Lead. The
/// re-parent waits for the ingest under the chat ingest lock, so the report
/// stays with the Manager.
#[tokio::test(flavor = "multi_thread")]
async fn an_ingest_read_before_a_completion_reparent_never_moves_the_report_back() {
    let StaleRig { rig, manager, slice, worker, successor, .. } = stale_rig("REPORT-INTERLEAVED").await;
    let (read_tx, read_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    rig.core.orchestrator_wakes.test_pause_next_ingest(&worker, move || {
        let _ = read_tx.send(());
        let _ = go_rx.recv_timeout(std::time::Duration::from_secs(30));
    });
    // An ingest carrying the worker reads the rows (the worker still under
    // the successor) and stops before applying them. Completing the item
    // only after that read keeps any watcher's completion pass behind it.
    let wakes = rig.core.orchestrator_wakes.clone();
    let rows = rig.core.workspace.read_chats().unwrap();
    let ingest = tokio::spawn(async move { wakes.ingest_chats(&rows).await });
    tokio::task::spawn_blocking(move || read_rx.recv_timeout(std::time::Duration::from_secs(30)))
        .await
        .unwrap()
        .expect("the ingest read the rows");
    complete_item(&rig, &slice, "complete-slice").await;
    // The completion pass runs meanwhile. Without the lock it re-parents and
    // moves the report now; with it, the re-parent waits for the ingest.
    let wakes = rig.core.orchestrator_wakes.clone();
    let snapshot = outline(&rig);
    let completion = tokio::spawn(async move { wakes.ingest_snapshot(&snapshot).await });
    for _ in 0..50 {
        if completion.is_finished() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    // While the ingest is paused, the completion's re-parent waits on it.
    assert!(!completion.is_finished(), "the completion ran past the paused ingest");
    assert_eq!(parent_of(&rig, &worker).as_deref(), Some(successor.as_str()), "re-parented under a paused ingest");
    go_tx.send(()).unwrap();
    ingest.await.unwrap();
    completion.await.unwrap();
    assert_eq!(parent_of(&rig, &worker).as_deref(), Some(manager.as_str()));
    assert!(held_report(&rig.core, &manager, "REPORT-INTERLEAVED"), "the late ingest moved the report back");
    assert!(!held_report(&rig.core, &successor, "REPORT-INTERLEAVED"));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_chat_snapshot_never_moves_a_held_report_back_after_a_hand_off() {
    let StaleRig { rig, manager, slice, worker, successor, before } = stale_rig("REPORT-BEFORE-STALE").await;
    complete_item(&rig, &slice, "complete-slice").await;
    wake_pass(&rig).await;
    assert_eq!(parent_of(&rig, &worker).as_deref(), Some(manager.as_str()));
    assert!(held_report(&rig.core, &manager, "REPORT-BEFORE-STALE"));
    // A watcher's snapshot from before the re-parent arrives late.
    rig.core.orchestrator_wakes.ingest_chats(&before).await;
    assert!(held_report(&rig.core, &manager, "REPORT-BEFORE-STALE"), "a stale snapshot moved the report back");
    assert!(!held_report(&rig.core, &successor, "REPORT-BEFORE-STALE"));
    // The current rows still apply.
    rig.core.orchestrator_wakes.ingest_chats(&rig.core.workspace.read_chats().unwrap()).await;
    assert!(held_report(&rig.core, &manager, "REPORT-BEFORE-STALE"));
    rig.core.shutdown().await;
}

/// A parent written by another device (a synced row) or by a direct
/// re-parent applies even when the next ingest carries an older snapshot,
/// and moving A to B and back to A leaves the report with A.
#[tokio::test(flavor = "multi_thread")]
async fn a_synced_re_parent_applies_through_a_stale_snapshot_and_a_to_b_to_a_settles_on_a() {
    let StaleRig { rig, manager, worker, successor, before, .. } = stale_rig("REPORT-SYNCED").await;
    let at = || chrono::Utc::now().timestamp_millis();
    // The row changes under the engine as a merged write from a peer would.
    assert!(rig.core.workspace.set_chat_parent(&worker, Some(&manager), "peer-device", at()).unwrap());
    rig.core.orchestrator_wakes.ingest_chats(&before).await;
    assert!(held_report(&rig.core, &manager, "REPORT-SYNCED"), "the synced re-parent was skipped");
    assert!(!held_report(&rig.core, &successor, "REPORT-SYNCED"));
    // A to B and back to A, each followed by the same stale snapshot.
    assert!(rig.core.workspace.set_chat_parent(&worker, Some(&successor), "peer-device", at()).unwrap());
    rig.core.orchestrator_wakes.ingest_chats(&before).await;
    assert!(held_report(&rig.core, &successor, "REPORT-SYNCED"));
    assert!(rig.core.workspace.set_chat_parent(&worker, Some(&manager), "peer-device", at()).unwrap());
    rig.core.orchestrator_wakes.ingest_chats(&before).await;
    assert!(held_report(&rig.core, &manager, "REPORT-SYNCED"));
    assert!(!held_report(&rig.core, &successor, "REPORT-SYNCED"));
    // The engine's own watchers converge on the same answer.
    wake_pass(&rig).await;
    assert!(held_report(&rig.core, &manager, "REPORT-SYNCED"));
    rig.core.shutdown().await;
}

/// A stale snapshot cannot roll back a title or an archive: a late
/// snapshot that still shows the old title and a live chat changes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_chat_snapshot_never_rolls_back_a_title_or_an_archive() {
    let StaleRig { rig, worker, before, .. } = stale_rig("REPORT-ARCHIVE").await;
    let old = before.iter().find(|chat| chat.id == worker).unwrap();
    assert!(!old.archived);
    assert_ne!(old.title.as_deref(), Some("Renamed worker"));
    rig.core.workspace.rename_chat(&worker, "Renamed worker").unwrap();
    rig.core.workspace.set_chat_archived(&worker, true).unwrap();
    rig.core.orchestrator_wakes.ingest_chats(&rig.core.workspace.read_chats().unwrap()).await;
    rig.core.orchestrator_wakes.ingest_chats(&before).await;
    let (title, _, archived) = rig.core.orchestrator_wakes.ingested_chat(&worker).unwrap();
    assert!(archived, "a stale snapshot un-archived the chat");
    assert_eq!(title.as_deref(), Some("Renamed worker"), "a stale snapshot restored the old title");
    rig.core.shutdown().await;
}

/// Recording a launch role that is already recorded writes nothing, so it
/// does not wake the chat watchers again.
#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_launch_role_write_does_not_republish() {
    let StaleRig { rig, worker, .. } = stale_rig("REPORT-NO-OP").await;
    let changes = rig.core.workspace.watch_changes();
    // Background work can bump the counter at any moment; a no-op write
    // must leave it alone at least once in a few tries, a real write never.
    let quiet = (0..20).any(|_| {
        let before = *changes.borrow();
        let wrote = rig.core.workspace.set_chat_launch_role_if_absent(&worker, mast_proto::LaunchRole::Reviewer).unwrap();
        assert!(!wrote, "the first launch role wins");
        *changes.borrow() == before
    });
    assert!(quiet, "a no-op launch role write bumped the change counter");
    assert!(!rig.core.workspace.set_chat_launch_role_if_absent("no-such-chat", mast_proto::LaunchRole::Worker).unwrap());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_never_sends_a_second_final_status_wake() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    complete_item(&rig, &slice, "complete-slice").await;
    wake_pass(&rig).await;
    assert_eq!(final_status_wakes(&rig.core, &lead), 1);
    let Rig { _tmp, core, mock, client, root, .. } = rig;
    drop(client);
    core.shutdown().await;
    drop(core);
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(mock.clone()));
    let restarted = EngineCore::assemble(&root.join("data"), Arc::new(registry), HarnessId::Mock, None).unwrap();
    assert!(restarted.workspace.standing_role_completion_notified(Lead, &slice), "the marker is synced state");
    restarted.orchestrator_wakes.ingest_chats(&restarted.workspace.read_chats().unwrap()).await;
    let before = final_status_wakes(&restarted, &lead);
    let outline = mast_doc::materialize_work_outline(SPACE, &restarted.workspace.work_outline_inputs(SPACE));
    restarted.orchestrator_wakes.ingest_snapshot(&outline).await;
    restarted.orchestrator_wakes.test_advance_clock(86_400_000);
    restarted.orchestrator_wakes.ingest_snapshot(&outline).await;
    // A held wake may be delivered meanwhile; no new one is made.
    assert!(final_status_wakes(&restarted, &lead) <= before.min(1), "a restart sends no second wake");
    restarted.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reopened_item_tells_its_new_holder_again() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    settle(&rig, &lead).await;
    complete_item(&rig, &slice, "complete-slice").await;
    wake_pass(&rig).await;
    assert_eq!(final_status_wakes(&rig.core, &lead), 1);
    assert!(rig.core.workspace.standing_role_completion_notified(Lead, &slice));

    // The item reopens: the marker clears, so its next completion is told.
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "updateWorkItem", "workItemId": slice, "changes": { "status": "active" }, "operationId": "reopen-slice" }),
        )
        .await
        .unwrap();
    wake_pass(&rig).await;
    assert!(!rig.core.workspace.standing_role_completion_notified(Lead, &slice), "a reopened item clears the marker");

    // A new holder takes the role, and the item completes again.
    settle(&rig, &lead).await;
    rig.client
        .call(methods::HAND_OFF_ORCHESTRATOR, json!({ "chatId": lead, "summary": "Continue", "operationId": "reopen-handoff" }))
        .await
        .unwrap();
    wait_for(|| rig.core.workspace.standing_role_chat(Lead, &slice).is_some_and(|chat| chat != lead), "Lead successor").await;
    let successor = rig.core.workspace.standing_role_chat(Lead, &slice).unwrap();
    rig.core.orchestrator_wakes.ingest_chats(&rig.core.workspace.read_chats().unwrap()).await;
    let before = final_status_wakes(&rig.core, &successor);
    complete_item(&rig, &slice, "complete-slice-again").await;
    wake_pass(&rig).await;
    assert_eq!(final_status_wakes(&rig.core, &successor), before + 1, "the new holder is told to send its final status");
    assert!(rig.core.workspace.standing_role_completion_notified(Lead, &slice));
    wake_pass(&rig).await;
    assert_eq!(final_status_wakes(&rig.core, &successor), before + 1, "once");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn another_spaces_outline_leaves_the_completion_marker_alone() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    settle(&rig, &lead).await;
    complete_item(&rig, &slice, "complete-slice").await;
    wake_pass(&rig).await;
    assert!(rig.core.workspace.standing_role_completion_notified(Lead, &slice));

    // Each Space's outline is ingested on its own. One without the item must
    // not clear the marker (a cleared marker was set again by the item's own
    // Space: a registry write per pass); the own Space then has nothing to do.
    let other = mast_doc::materialize_work_outline("other-space", &rig.core.workspace.work_outline_inputs("other-space"));
    for _ in 0..3 {
        rig.core.orchestrator_wakes.ingest_snapshot(&other).await;
        assert!(rig.core.workspace.standing_role_completion_notified(Lead, &slice), "another Space's pass keeps the marker");
    }
    let own = mast_doc::materialize_work_outline(SPACE, &rig.core.workspace.work_outline_inputs(SPACE));
    rig.core.orchestrator_wakes.ingest_snapshot(&own).await;
    assert!(rig.core.workspace.standing_role_completion_notified(Lead, &slice));
    assert_eq!(final_status_wakes(&rig.core, &lead), 1, "told once");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_reparent_on_completion_moves_nothing_and_a_later_pass_converges() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    let nested = lead_item(&rig, "Nested", Some(&slice), json!({})).await;
    let sub = start_role(&rig, Lead, &nested, "sub", Some(&lead)).await.unwrap();
    let leaf = lead_item(&rig, "Leaf", Some(&slice), json!({})).await;
    let worker = start_worker(&rig, &leaf, "leaf", &lead).await.unwrap();
    rig.core.orchestrator_wakes.ingest_chats(&rig.core.workspace.read_chats().unwrap()).await;
    rig.core.orchestrator_wakes.report_to_parent(&worker, "RETRY-REPORT").await.unwrap();
    assert!(held_report(&rig.core, &lead, "RETRY-REPORT"));

    rig.core.workspace.set_fail_reparent_chat_children(true);
    complete_item(&rig, &slice, "complete-slice").await;
    wake_pass(&rig).await;
    // The failed pass moved nothing and recorded nothing.
    assert_eq!(parent_of(&rig, &sub).as_deref(), Some(lead.as_str()));
    assert_eq!(parent_of(&rig, &worker).as_deref(), Some(lead.as_str()));
    assert!(held_report(&rig.core, &lead, "RETRY-REPORT"), "the wakes stay with the holder");
    assert!(!held_report(&rig.core, &manager, "RETRY-REPORT"));
    assert_eq!(final_status_wakes(&rig.core, &lead), 0);
    assert!(!rig.core.workspace.standing_role_completion_notified(Lead, &slice));

    // Once the write works again, the next pass retries and converges, once.
    rig.core.workspace.set_fail_reparent_chat_children(false);
    wake_pass(&rig).await;
    assert_eq!(parent_of(&rig, &sub).as_deref(), Some(manager.as_str()));
    assert_eq!(parent_of(&rig, &worker).as_deref(), Some(manager.as_str()));
    assert!(held_report(&rig.core, &manager, "RETRY-REPORT"));
    assert!(!held_report(&rig.core, &lead, "RETRY-REPORT"));
    assert_eq!(final_status_wakes(&rig.core, &lead), 1);
    assert!(rig.core.workspace.standing_role_completion_notified(Lead, &slice));
    wake_pass(&rig).await;
    assert_eq!(final_status_wakes(&rig.core, &lead), 1, "a further pass changes nothing");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_archived_holder_is_not_told_but_its_work_still_moves_up() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    let nested = lead_item(&rig, "Nested", Some(&slice), json!({})).await;
    let sub = start_role(&rig, Lead, &nested, "sub", Some(&lead)).await.unwrap();
    let leaf = lead_item(&rig, "Leaf", Some(&slice), json!({})).await;
    let worker = start_worker(&rig, &leaf, "leaf", &lead).await.unwrap();
    rig.core.orchestrator_wakes.ingest_chats(&rig.core.workspace.read_chats().unwrap()).await;
    rig.core.orchestrator_wakes.report_to_parent(&worker, "ARCHIVED-HOLDER-REPORT").await.unwrap();
    assert!(held_report(&rig.core, &lead, "ARCHIVED-HOLDER-REPORT"));
    rig.core.workspace.set_chat_archived(&lead, true).unwrap();
    wake_pass(&rig).await;
    // Archiving discards the holder's held wakes, so none is left to move.
    assert!(!held_report(&rig.core, &lead, "ARCHIVED-HOLDER-REPORT"));
    complete_item(&rig, &slice, "complete-slice").await;
    wake_pass(&rig).await;
    assert_eq!(parent_of(&rig, &sub).as_deref(), Some(manager.as_str()), "the sub-role still moves up");
    assert_eq!(parent_of(&rig, &worker).as_deref(), Some(manager.as_str()), "so does the worker");
    assert!(!held_report(&rig.core, &manager, "ARCHIVED-HOLDER-REPORT"), "a discarded wake is not revived");
    assert_eq!(final_status_wakes(&rig.core, &lead), 0, "an archived holder is not told");
    assert_eq!(final_status_wakes(&rig.core, &manager), 0);
    assert!(rig.core.workspace.standing_role_completion_notified(Lead, &slice), "the pass is recorded");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_role_has_two_sub_roles_and_a_second_role_on_one_item_is_refused() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    let mut subs = Vec::new();
    for n in 0..2 {
        let item = lead_item(&rig, &format!("Sub {n}"), Some(&slice), json!({})).await;
        subs.push(start_role(&rig, Lead, &item, &format!("sub-{n}"), Some(&lead)).await.unwrap());
    }
    let third = lead_item(&rig, "Sub 2", Some(&slice), json!({})).await;
    let refused = start_role(&rig, Lead, &third, "sub-2", Some(&lead)).await.unwrap_err();
    assert!(refused.message.contains("already has 2 sub-roles"), "{}", refused.message);
    // The same item cannot take a Coordinator beside its Lead.
    let clash = start_role(&rig, Coordinator, &slice, "clash", Some(&manager)).await.unwrap_err();
    assert!(clash.message.contains("already has a Lead or Coordinator"), "{}", clash.message);
    // An archived sub-role frees its place.
    rig.core.workspace.set_chat_archived(&subs[0], true).unwrap();
    start_role(&rig, Lead, &third, "sub-2", Some(&lead)).await.unwrap();
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_coordinator_takes_no_sub_roles_and_its_hand_off_keeps_its_role() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Coordinated", None, json!({})).await;
    let coordinator = start_role(&rig, Coordinator, &slice, "coordinator", Some(&manager)).await.unwrap();
    settle(&rig, &coordinator).await;
    let nested = lead_item(&rig, "Nested", Some(&slice), json!({})).await;
    let refused = start_role(&rig, Lead, &nested, "under-coordinator", Some(&coordinator)).await.unwrap_err();
    assert!(refused.message.contains("A Coordinator cannot start sub-roles"), "{}", refused.message);
    // A Coordinator's own run writes; a Lead's does not.
    wait_for(|| rig.mock.turns().iter().any(|t| t.prompt.contains("Run this slice")), "the Coordinator's first turn").await;
    assert_eq!(follow_up_run(&rig, "Run this slice").sandbox, SandboxLevel::WorkspaceWrite);
    rig.client
        .call(methods::HAND_OFF_ORCHESTRATOR, json!({ "chatId": coordinator, "summary": "Keep coordinating", "operationId": "coord-handoff" }))
        .await
        .unwrap();
    wait_for(|| rig.core.workspace.standing_role_chat(Coordinator, &slice).is_some_and(|chat| chat != coordinator), "Coordinator successor").await;
    let successor = rig.core.workspace.standing_role_chat(Coordinator, &slice).unwrap();
    assert_eq!(parent_of(&rig, &successor).as_deref(), Some(manager.as_str()), "the parent is kept");
    assert_eq!(rig.core.workspace.chat(&successor).unwrap().unwrap().config.unwrap().sandbox, SandboxLevel::WorkspaceWrite);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sub_role_budget_is_carved_from_its_parent_role() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({ "itemBudget": { "maxTokens": 600 } })).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    let a = lead_item(&rig, "Sub A", Some(&slice), json!({ "itemBudget": { "maxTokens": 400 } })).await;
    start_role(&rig, Lead, &a, "sub-a", Some(&lead)).await.unwrap();
    let b = lead_item(&rig, "Sub B", Some(&slice), json!({ "itemBudget": { "maxTokens": 201 } })).await;
    let refused = start_role(&rig, Lead, &b, "sub-b", Some(&lead)).await.unwrap_err();
    assert!(refused.message.contains("exceeds the 200 left"), "{}", refused.message);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_cannot_archive_a_role_holder_before_its_item_completes() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    for (key, args) in [("plain", json!({ "chatId": lead })), ("forced", json!({ "chatId": lead, "force": true, "reason": "done" }))] {
        let refused = role_tool(&rig, &manager, key, mast_proto::agent_tools::tools::CHAT_ARCHIVE, args).await.unwrap_err();
        assert!(refused.contains("hand off instead"), "{refused}");
    }
    assert!(!rig.core.workspace.chat(&lead).unwrap().unwrap().archived);
    // The info path (and so the finished-worker sweep, which shares the rule) says the same.
    let info = role_tool(&rig, &manager, "info", mast_proto::agent_tools::tools::CHAT_ARCHIVE_INFO, json!({ "chatIds": [lead] })).await.unwrap();
    assert_eq!(info["chats"][&lead]["archivable"], false, "{info}");
    complete_item(&rig, &slice, "complete-slice").await;
    role_tool(&rig, &manager, "after", mast_proto::agent_tools::tools::CHAT_ARCHIVE, json!({ "chatId": lead })).await.unwrap();
    assert!(rig.core.workspace.chat(&lead).unwrap().unwrap().archived, "archivable once the item completes");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lead_never_archives_its_parent() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    let info = role_tool(&rig, &lead, "info", mast_proto::agent_tools::tools::CHAT_ARCHIVE_INFO, json!({})).await.unwrap();
    assert!(info["chats"].get(&manager).is_none(), "{info}");
    let refused = role_tool(&rig, &lead, "archive", mast_proto::agent_tools::tools::CHAT_ARCHIVE, json!({ "chatId": manager, "force": true, "reason": "r" }))
        .await
        .unwrap_err();
    assert!(refused.contains("can only archive"), "{refused}");
    assert!(!rig.core.workspace.chat(&manager).unwrap().unwrap().archived);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_role_reaches_its_own_subtree_and_a_sibling_subtree_is_refused() {
    let (rig, manager) = lead_rig().await;
    let a = lead_item(&rig, "Slice A", None, json!({})).await;
    let b = lead_item(&rig, "Slice B", None, json!({})).await;
    let lead_a = start_lead(&rig, &a, "lead-a", Some(&manager)).await.unwrap();
    let lead_b = start_lead(&rig, &b, "lead-b", Some(&manager)).await.unwrap();
    let leaf_a = lead_item(&rig, "Leaf A", Some(&a), json!({})).await;
    let leaf_b = lead_item(&rig, "Leaf B", Some(&b), json!({})).await;
    let worker_a = start_worker(&rig, &leaf_a, "leaf-a", &lead_a).await.unwrap();
    let worker_b = start_worker(&rig, &leaf_b, "leaf-b", &lead_b).await.unwrap();
    let info = role_tool(
        &rig,
        &lead_a,
        "reach",
        mast_proto::agent_tools::tools::CHAT_ARCHIVE_INFO,
        json!({ "chatIds": [worker_a, worker_b, lead_b] }),
    )
    .await
    .unwrap();
    assert!(info["chats"].get(&worker_a).is_some(), "{info}");
    assert!(info["chats"].get(&worker_b).is_none(), "a sibling's worker is out of reach: {info}");
    assert!(info["chats"].get(&lead_b).is_none(), "a sibling role is out of reach: {info}");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_coordinators_first_prompt_starts_with_its_instructions() {
    let (rig, manager) = lead_rig().await;
    let slice = lead_item(&rig, "Coordinated", None, json!({})).await;
    start_role(&rig, Coordinator, &slice, "coordinator", Some(&manager)).await.unwrap();
    wait_for(|| rig.mock.turns().iter().any(|t| t.prompt.contains("Run this slice")), "the Coordinator's first turn").await;
    let turn = rig.mock.turns().into_iter().find(|t| t.prompt.contains("Run this slice")).unwrap();
    let instructions = mast_proto::coordinator_role_instructions(&mast_proto::default_manager_worker_model());
    let first_line = instructions.lines().next().unwrap();
    let at = turn.prompt.find(first_line).unwrap_or_else(|| panic!("no Coordinator instructions: {}", turn.prompt));
    assert!(turn.prompt.contains("You cannot start sub-roles."), "{}", turn.prompt);
    assert!(at < turn.prompt.find("Run this slice").unwrap(), "the instructions come before the task: {}", turn.prompt);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_coordinators_preface_names_the_configured_worker_model() {
    let (rig, manager) = lead_rig().await;
    rig.client
        .call(methods::WORK_OUTLINE_MUTATE, json!({
            "op": "setRoleModelDefault", "spaceId": SPACE, "role": "worker",
            "model": { "value": { "harness": "mock", "model": "model-configured" } },
            "operationId": "coord-worker-model"
        }))
        .await
        .unwrap();
    let slice = lead_item(&rig, "Coordinated", None, json!({})).await;
    start_role(&rig, Coordinator, &slice, "coordinator", Some(&manager)).await.unwrap();
    wait_for(|| rig.mock.turns().iter().any(|t| t.prompt.contains("Run this slice")), "the Coordinator's first turn").await;
    let turn = rig.mock.turns().into_iter().find(|t| t.prompt.contains("Run this slice")).unwrap();
    assert!(turn.prompt.contains("Workers start on mock (model-configured)"), "{}", turn.prompt);
    let default = mast_proto::default_manager_worker_model();
    assert_ne!(default.model.as_deref(), Some("model-configured"));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ordinary_chat_launch_carries_no_role_text() {
    let (rig, _manager) = lead_rig().await;
    let item = lead_item(&rig, "Plain", None, json!({})).await;
    let mut p = params(&rig, "plain", "Just do the thing");
    p.work_item_id = item;
    launch(&rig, &p).await.unwrap();
    wait_for(|| rig.mock.turns().iter().any(|t| t.prompt.contains("Just do the thing")), "the first turn").await;
    let turn = rig.mock.turns().into_iter().find(|t| t.prompt.contains("Just do the thing")).unwrap();
    assert!(!turn.prompt.contains(mast_proto::ROLE_DELEGATION_PARAGRAPH), "an ordinary chat gets no role preface");
    assert!(!turn.prompt.contains("sub-roles"), "no role text in an ordinary prompt: {}", turn.prompt);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forwarded_coordinator_launch_needs_the_owners_coordinator_capability() {
    use mast_proto::capabilities as caps;
    let (rig, manager) = lead_rig().await;
    let cwd = rig.root.join("remote-work");
    std::fs::create_dir_all(&cwd).unwrap();
    rig.core.workspace.create_space("remote-space", "other-device", cwd.to_str().unwrap(), None, false).unwrap();
    rig.core.workspace.create_chat("remote-chat", Some("remote-space"), None, None, None).unwrap();
    let remote_item = rig.core.workspace.ensure_chat_work_item("remote-chat").unwrap();
    let mut device = rig.core.workspace.read_devices().unwrap().into_iter().find(|d| d.id == rig.core.device_id).unwrap();
    device.id = "other-device".into();
    device.capabilities = [caps::WORK_OUTLINE_LAUNCH_V1, caps::STANDING_ROLE_LAUNCH_V1, caps::LEAD_TIER_V1]
        .into_iter()
        .map(str::to_owned)
        .collect();
    rig.core.workspace.upsert_device_row(&device);
    let mut p = params(&rig, "fwd", "Coordinate");
    p.work_item_id = remote_item;
    p.parent_chat_id = Some(manager);
    p.standing_role = Some(Coordinator);
    let refused = launch(&rig, &p).await.unwrap_err();
    assert!(refused.message.contains(caps::COORDINATOR_ROLE_V1), "{}", refused.message);
    device.capabilities.push(caps::COORDINATOR_ROLE_V1.into());
    rig.core.workspace.upsert_device_row(&device);
    if let Err(error) = launch(&rig, &p).await {
        assert!(!error.message.contains(caps::COORDINATOR_ROLE_V1), "the capability gate is passed: {}", error.message);
    }
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// Space Manager: start, replay, read-only runs, workers and coordination
// ---------------------------------------------------------------------------

async fn space_manager_enabled(rig: &Rig, enabled: bool, op: &str) -> Value {
    rig.client
        .call(methods::SET_SPACE_MANAGER_ENABLED, json!({ "spaceId": SPACE, "enabled": enabled, "operationId": op }))
        .await
        .unwrap()
}

async fn start_space_manager(rig: &Rig, op: &str) -> Result<Value, mast_rpc::RpcError> {
    rig.client
        .call(methods::START_SPACE_MANAGER, json!({ "spaceId": SPACE, "prompt": "Survey the Space", "operationId": op }))
        .await
}

/// A launch from the Space Manager `chat` for `item`, read-only and on Ask
/// unless the caller changes it.
fn space_manager_worker(rig: &Rig, chat: &str, item: &str, op: &str) -> CreateChatForWorkItemParams {
    let mut p = params(rig, op, "Read the code");
    p.work_item_id = item.into();
    p.parent_chat_id = Some(chat.into());
    let config = p.config.as_mut().unwrap();
    config.sandbox = SandboxLevel::ReadOnly;
    config.auto_approve = false;
    p
}

#[tokio::test(flavor = "multi_thread")]
async fn space_manager_start_replays_once_and_runs_read_only() {
    // F15: a retry with the same operation finishes the same start once.
    let rig = rig().await;
    assert!(start_space_manager(&rig, "sm-off").await.is_err(), "the role must be on");
    let on = space_manager_enabled(&rig, true, "sm-on").await;
    assert_eq!(on["changed"], json!(true));
    assert_eq!(on["role"]["id"], json!(format!("spaceManager:{SPACE}")));
    let first = start_space_manager(&rig, "sm-start").await.unwrap();
    let chat = first["chatId"].as_str().unwrap().to_owned();
    assert_eq!(first["replayed"], json!(false));
    let again = start_space_manager(&rig, "sm-start").await.unwrap();
    assert_eq!(again["chatId"], json!(chat));
    assert_eq!(again["replayed"], json!(true));
    let second = start_space_manager(&rig, "sm-start-2").await.unwrap_err().to_string();
    assert!(second.contains("already runs"), "{second}");
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Survey the Space")), "the first turn").await;
    assert_eq!(
        rig.mock.turns().iter().filter(|turn| turn.prompt.contains("Survey the Space")).count(),
        1,
        "one first turn"
    );
    assert_eq!(follow_up_run(&rig, "Survey the Space").sandbox, SandboxLevel::ReadOnly);
    assert_eq!(row_field(&rig, "chats", &chat, "workItemId"), None, "a Space Manager has no work item");

    // Turning it off keeps the chain; turning it on again takes a new start.
    let off = space_manager_enabled(&rig, false, "sm-off-1").await;
    assert_eq!(off["role"]["currentChatId"], Value::Null);
    assert_eq!(off["role"]["chain"], json!([chat]));
    space_manager_enabled(&rig, true, "sm-on-2").await;
    let next = start_space_manager(&rig, "sm-start-3").await.unwrap();
    let next_chat = next["chatId"].as_str().unwrap().to_owned();
    let role = space_manager_enabled(&rig, true, "sm-on-3").await;
    assert_eq!(role["role"]["chain"], json!([chat, next_chat]));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn space_manager_cannot_start_worker_in_coordinated_project() {
    // REQ-45, F12, F13
    let rig = rig().await;
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "createWorkItem", "spaceId": SPACE, "parentWorkItemId": rig.item,
                    "title": "Nested task", "operationId": "op-nested" }),
        )
        .await
        .unwrap();
    let nested = derive_id("op-nested", roles::ITEM);
    mark_project(&rig).await;
    set_coordination(&rig, "sm-coordinated", json!({"kind": "manager", "delegate": true})).await.unwrap();
    space_manager_enabled(&rig, true, "sm-on").await;
    let sm = start_space_manager(&rig, "sm-start").await.unwrap()["chatId"].as_str().unwrap().to_owned();

    let refused = launch(&rig, &space_manager_worker(&rig, &sm, &nested, "sm-worker-1")).await.unwrap_err();
    assert!(refused.message.contains("is coordinated"), "{}", refused.message);
    assert!(refused.message.contains(&rig.item), "names the project: {}", refused.message);

    set_coordination(&rig, "sm-uncoordinated", json!({"kind": "off"})).await.unwrap();
    let mut writable = space_manager_worker(&rig, &sm, &nested, "sm-worker-2");
    writable.config.as_mut().unwrap().sandbox = SandboxLevel::WorkspaceWrite;
    let refused = launch(&rig, &writable).await.unwrap_err();
    assert!(refused.message.contains("read-only"), "{}", refused.message);
    let mut auto = space_manager_worker(&rig, &sm, &nested, "sm-worker-3");
    auto.config.as_mut().unwrap().auto_approve = true;
    assert!(launch(&rig, &auto).await.is_err(), "never Auto");

    let worker = launch(&rig, &space_manager_worker(&rig, &sm, &nested, "sm-worker-4")).await.unwrap();
    assert_eq!(
        row_field(&rig, "chats", &worker.chat_id, "parentChatId"),
        Some(json!(sm)),
        "the worker reports to the Space Manager"
    );
    rig.core.shutdown().await;
}

/// A started Space Manager past its first turn, with one read-only worker
/// whose report is held for it.
async fn space_manager_with_report(rig: &Rig, report: &str) -> (String, String) {
    space_manager_enabled(rig, true, "sm-on").await;
    let sm = start_space_manager(rig, "sm-start").await.unwrap()["chatId"].as_str().unwrap().to_owned();
    wait_for_first_role_turn(rig, &sm).await;
    let worker = launch(rig, &space_manager_worker(rig, &sm, &rig.item, "sm-worker")).await.unwrap().chat_id;
    rig.core.orchestrator_wakes.ingest_chats(&rig.core.workspace.read_chats().unwrap()).await;
    rig.core.orchestrator_wakes.report_to_parent(&worker, report).await.unwrap();
    (sm, worker)
}

fn space_manager_holder(rig: &Rig) -> Option<String> {
    rig.core.workspace.space_manager(SPACE).and_then(|role| role.current_chat_id)
}

fn turned_off_notices(rig: &Rig, chat: &str) -> usize {
    let status = rig.core.orchestrator_wakes.status(chat);
    status.held.iter().chain(&status.recent)
        .filter(|e| e.summary.contains("turned the Space Manager off"))
        .map(|e| e.id.as_str())
        .collect::<std::collections::HashSet<_>>()
        .len()
}

#[tokio::test(flavor = "multi_thread")]
async fn space_manager_hands_itself_off_with_the_agent_tool() {
    let rig = rig().await;
    let (sm, worker) = space_manager_with_report(&rig, "SM-WORKER-REPORT").await;
    assert!(held_report(&rig.core, &sm, "SM-WORKER-REPORT"));
    let refused = role_tool(&rig, &sm, "sm-handoff-source", "hand_off_orchestrator",
        json!({ "summary": "x", "sourceChat": worker, "idempotencyKey": "sm-handoff-source" })).await.unwrap_err();
    assert!(refused.contains("hands off only itself"), "{refused}");
    let refused = role_tool(&rig, &sm, "sm-handoff-auto", "hand_off_orchestrator",
        json!({ "summary": "x", "autoApprove": true, "idempotencyKey": "sm-handoff-auto" })).await.unwrap_err();
    assert!(refused.to_lowercase().contains("auto"), "{refused}");

    let reply = role_tool(&rig, &sm, "sm-handoff", "hand_off_orchestrator",
        json!({ "summary": "Continue the Space survey", "idempotencyKey": "sm-handoff" })).await.unwrap();
    let successor = reply["chatId"].as_str().unwrap().to_owned();
    assert_ne!(successor, sm);
    assert_eq!(space_manager_holder(&rig).as_deref(), Some(successor.as_str()), "the rights moved");
    assert!(rig.core.workspace.chat_is_space_manager(&successor));
    assert!(!rig.core.workspace.chat_is_space_manager(&sm), "the predecessor lost the rights");
    assert!(rig.core.workspace.chat(&sm).unwrap().unwrap().archived);
    assert_eq!(parent_of(&rig, &worker).as_deref(), Some(successor.as_str()), "the worker moved");
    assert!(held_report(&rig.core, &successor, "SM-WORKER-REPORT"), "the held report moved");
    assert!(!held_report(&rig.core, &sm, "SM-WORKER-REPORT"));
    assert_eq!(row_field(&rig, "chats", &successor, "workItemId"), None);
    wait_for(|| rig.mock.turns().iter().any(|t| t.prompt.contains("Continue the Space survey")), "the successor's first turn").await;
    assert_eq!(follow_up_run(&rig, "Continue the Space survey").sandbox, SandboxLevel::ReadOnly);
    let role = rig.core.workspace.space_manager(SPACE).unwrap();
    assert_eq!(role.chain, vec![sm.clone(), successor.clone()]);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn space_manager_hands_off_automatically_at_its_context_limit() {
    let rig = rig().await;
    let (sm, worker) = space_manager_with_report(&rig, "SM-AUTO-REPORT").await;
    // A Space Manager has no work item: the user's message is a plain queued
    // one. The mock holds the turn until the usage is set, as for other roles.
    let (_, mut events) = rig.core.sessions.subscribe(&sm, 0).unwrap();
    rig.client.call(methods::QUEUE_MESSAGE, json!({
        "chatId": sm, "messageId": "sm-at-limit", "text": "Keep surveying [ack:sm-at-limit] [hold]",
        "attachments": [], "holdForTurnEnd": true,
    })).await.unwrap();
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let event = events.recv().await.expect("the Space Manager's event stream");
            if matches!(event.event, mast_proto::AgentEvent::TextDelta { text } if text == "ack sm-at-limit") {
                break;
            }
        }
    })
    .await
    .expect("the held threshold turn to reply");
    rig.core.doc_host.open(&sm).unwrap().doc().update_context_usage(Some(80), Some(100)).unwrap();
    rig.mock.release();
    wait_for(|| space_manager_holder(&rig).is_some_and(|chat| chat != sm), "the automatic successor").await;
    let successor = space_manager_holder(&rig).unwrap();
    // The successor was reserved before it existed, so it ran read-only from
    // its first turn, and the worker and the held report moved with the role.
    assert!(rig.core.workspace.chat(&sm).unwrap().unwrap().archived);
    assert_eq!(parent_of(&rig, &worker).as_deref(), Some(successor.as_str()));
    assert!(!held_report(&rig.core, &sm, "SM-AUTO-REPORT"), "nothing stays on the predecessor");
    wait_for(|| rig.mock.turns().iter().any(|t| t.prompt.contains("Continue the Space Manager role") && t.prompt.contains(&sm)), "the successor's first turn").await;
    assert_eq!(follow_up_run(&rig, "Continue the Space Manager role").sandbox, SandboxLevel::ReadOnly);
    assert!(rig.core.workspace.pending_standing_hand_off(mast_proto::StandingRoleKind::SpaceManager, SPACE).is_none());
    assert_eq!(rig.core.workspace.space_manager(SPACE).unwrap().chain, vec![sm, successor]);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn space_manager_turn_off_drops_its_wakes_and_tells_it_once() {
    // F3
    let rig = rig().await;
    let (sm, worker) = space_manager_with_report(&rig, "SM-OFF-REPORT").await;
    assert!(held_report(&rig.core, &sm, "SM-OFF-REPORT"));
    space_manager_enabled(&rig, false, "sm-off").await;
    assert!(!held_report(&rig.core, &sm, "SM-OFF-REPORT"), "its pending wakes are dropped");
    assert_eq!(turned_off_notices(&rig, &sm), 1, "one notice");
    let role_id = format!("spaceManager:{SPACE}");
    assert!(row_field(&rig, "standingRoles", &role_id, "disableHandledAtMs").is_some_and(|v| v.is_number()));
    assert_eq!(parent_of(&rig, &worker).as_deref(), Some(sm.as_str()), "workers keep their parent");
    // A further pass (the wake router's, or a restart's) changes nothing.
    wake_pass(&rig).await;
    rig.core.orchestrator_wakes.test_advance_clock(86_400_000);
    wake_pass(&rig).await;
    assert_eq!(turned_off_notices(&rig, &sm), 1, "a re-run is a no-op");
    assert!(!rig.core.workspace.chat_is_space_manager(&sm), "the rights are gone");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn space_manager_start_is_not_forwarded_to_an_older_host() {
    // F7
    use mast_proto::capabilities as caps;
    let rig = rig().await;
    let cwd = rig.root.join("remote-sm");
    std::fs::create_dir_all(&cwd).unwrap();
    rig.core.workspace.create_space("remote-space", "other-device", cwd.to_str().unwrap(), None, false).unwrap();
    let mut device = rig.core.workspace.read_devices().unwrap().into_iter().find(|d| d.id == rig.core.device_id).unwrap();
    device.id = "other-device".into();
    device.capabilities = [caps::WORK_OUTLINE_LAUNCH_V1, caps::STANDING_ROLE_LAUNCH_V1].into_iter().map(str::to_owned).collect();
    rig.core.workspace.upsert_device_row(&device);
    rig.client
        .call(methods::SET_SPACE_MANAGER_ENABLED, json!({ "spaceId": "remote-space", "enabled": true, "operationId": "remote-on" }))
        .await
        .unwrap();
    let start = json!({ "spaceId": "remote-space", "operationId": "remote-start" });
    let refused = rig.client.call(methods::START_SPACE_MANAGER, start.clone()).await.unwrap_err().to_string();
    assert!(refused.contains("Update Mast on") && refused.contains("start a Space Manager"), "{refused}");
    device.capabilities.push(caps::SPACE_MANAGER_V1.into());
    rig.core.workspace.upsert_device_row(&device);
    if let Err(error) = rig.client.call(methods::START_SPACE_MANAGER, start).await {
        assert!(!error.to_string().contains("Update Mast on"), "the capability gate is passed: {error}");
    }
    assert_eq!(rig.core.workspace.space_manager("remote-space").and_then(|r| r.current_chat_id), None, "nothing started here");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn space_manager_holder_is_not_archived_while_the_role_is_on() {
    // F14
    let rig = rig().await;
    space_manager_enabled(&rig, true, "sm-on").await;
    let sm = start_space_manager(&rig, "sm-start").await.unwrap()["chatId"].as_str().unwrap().to_owned();
    let admin = launch(&rig, &params(&rig, "admin-chat", "Administer")).await.unwrap().chat_id;
    rig.core.sessions.agent_tokens().admin().grant(&admin, SPACE, None, false);
    for (key, args) in [("plain", json!({ "chatId": sm })), ("forced", json!({ "chatId": sm, "force": true, "reason": "done" }))] {
        let refused = role_tool(&rig, &admin, key, mast_proto::agent_tools::tools::CHAT_ARCHIVE, args).await.unwrap_err();
        assert!(refused.contains("hand off instead"), "{refused}");
    }
    assert!(!rig.core.workspace.chat(&sm).unwrap().unwrap().archived);
    space_manager_enabled(&rig, false, "sm-off").await;
    role_tool(&rig, &admin, "after-off", mast_proto::agent_tools::tools::CHAT_ARCHIVE, json!({ "chatId": sm })).await.unwrap();
    assert!(rig.core.workspace.chat(&sm).unwrap().unwrap().archived, "archivable once the role is off");
    rig.core.shutdown().await;
}

fn outline_title(rig: &Rig, item: &str) -> Option<String> {
    let inputs = rig.core.workspace.work_outline_inputs(SPACE);
    mast_doc::materialize_work_outline(SPACE, &inputs).item(item).map(|item| item.title.clone())
}

#[tokio::test(flavor = "multi_thread")]
async fn space_manager_admin_write_applies_in_its_space() {
    // F11 (engine half): a batch of at most 10 items applies without an
    // approval, and stops once the role is off.
    let rig = rig().await;
    space_manager_enabled(&rig, true, "sm-on").await;
    let sm = start_space_manager(&rig, "sm-start").await.unwrap()["chatId"].as_str().unwrap().to_owned();
    let done = role_tool(&rig, &sm, "sm-admin", "work_outline_admin", json!({ "idempotencyKey": "sm-admin-1", "steps": [
        { "op": "rename", "itemId": rig.item, "title": "Renamed by the Space Manager" },
        { "op": "create", "parentId": rig.item, "title": "Filed by the Space Manager" },
    ]})).await.unwrap();
    assert_eq!(done["applied"], 2, "{done}");
    assert_eq!(outline_title(&rig, &rig.item).as_deref(), Some("Renamed by the Space Manager"));
    space_manager_enabled(&rig, false, "sm-off").await;
    assert!(role_tool(&rig, &sm, "sm-admin-off", "work_outline_admin", json!({ "idempotencyKey": "sm-admin-2", "steps": [
        { "op": "rename", "itemId": rig.item, "title": "After the turn-off" },
    ]})).await.is_err(), "no rights once the role is off");
    assert_eq!(outline_title(&rig, &rig.item).as_deref(), Some("Renamed by the Space Manager"));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn admin_grant_outranks_space_manager() {
    // A chat with both an admin grant and the role acts as the admin: the
    // grant's bulk choice applies and it carries no Space Manager origin.
    let rig = rig().await;
    space_manager_enabled(&rig, true, "sm-on").await;
    let sm = start_space_manager(&rig, "sm-start").await.unwrap()["chatId"].as_str().unwrap().to_owned();
    rig.core.sessions.agent_tokens().admin().grant(&sm, SPACE, None, true);
    let lease = rig.core.sessions.agent_tokens().mint(&sm, "both", SPACE, &rig.core.device_id);
    let origin = rig.client.call(mast_proto::agent_tools::AUTHENTICATE_METHOD, json!({ "token": lease.token() })).await.unwrap();
    assert_eq!(origin["adminSpaceId"], SPACE, "{origin}");
    assert!(origin.get("spaceManagerSpaceId").is_none(), "{origin}");
    let steps: Vec<Value> = (0..11)
        .map(|i| json!({ "op": "create", "parentId": rig.item, "title": format!("Bulk {i}") }))
        .collect();
    let done = call_tool(&rig, lease.token(), "work_outline_admin", json!({ "idempotencyKey": "both-bulk", "steps": steps }))
        .await
        .unwrap();
    assert_eq!(done["applied"], 11, "the grant's skip applies, not the role's: {done}");
    rig.core.shutdown().await;
}

fn antigravity_config(rig: &Rig) -> mast_proto::ChatConfig {
    let mut config = params(rig, "agy", "x").config.unwrap();
    config.harness = HarnessId::Antigravity;
    config.sandbox = SandboxLevel::ReadOnly;
    config
}

#[tokio::test(flavor = "multi_thread")]
async fn space_manager_needs_a_harness_with_a_read_only_mode() {
    let rig = rig().await;
    space_manager_enabled(&rig, true, "sm-on").await;
    let refused = rig.client
        .call(methods::START_SPACE_MANAGER, json!({ "spaceId": SPACE, "operationId": "sm-agy", "config": antigravity_config(&rig) }))
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("no read-only mode"), "{refused}");
    assert_eq!(space_manager_holder(&rig), None, "nothing started");
    assert!(rig.core.workspace.chat(&derive_id("sm-agy", roles::CHAT)).unwrap().is_none());

    let sm = start_space_manager(&rig, "sm-start").await.unwrap()["chatId"].as_str().unwrap().to_owned();
    rig.core.workspace.set_chat_config(&sm, &antigravity_config(&rig)).unwrap();
    let by_rpc = rig.client
        .call(methods::HAND_OFF_ORCHESTRATOR, json!({ "chatId": sm, "summary": "Continue", "operationId": "sm-agy-rpc" }))
        .await
        .unwrap_err()
        .to_string();
    assert!(by_rpc.contains("no read-only mode"), "{by_rpc}");
    let by_tool = role_tool(&rig, &sm, "sm-agy-tool", "hand_off_orchestrator",
        json!({ "summary": "Continue", "idempotencyKey": "sm-agy-tool" })).await.unwrap_err();
    assert!(by_tool.contains("no read-only mode"), "{by_tool}");
    assert_eq!(space_manager_holder(&rig).as_deref(), Some(sm.as_str()), "the role stays");
    assert!(rig.core.workspace.pending_standing_hand_off(mast_proto::StandingRoleKind::SpaceManager, SPACE).is_none());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn space_manager_hand_off_forwards_its_queue_after_the_predecessor_stops() {
    // Both the agent tool and the RPC: a message queued behind the running
    // turn reaches the successor once, after its first turn, which starts
    // only once the predecessor's turn has ended.
    for via_tool in [true, false] {
        let rig = rig().await;
        space_manager_enabled(&rig, true, "sm-on").await;
        let sm = start_space_manager(&rig, "sm-start").await.unwrap()["chatId"].as_str().unwrap().to_owned();
        wait_for_first_role_turn(&rig, &sm).await;
        settle(&rig, &sm).await;
        rig.mock.hold_matching(Some("sm-busy"));
        rig.client.call(methods::QUEUE_MESSAGE, json!({
            "chatId": sm, "messageId": "sm-busy", "text": "sm-busy", "attachments": [], "holdForTurnEnd": true,
        })).await.unwrap();
        wait_for(|| rig.core.sessions.turn_in_flight(&sm), "the busy turn").await;
        rig.client.call(methods::QUEUE_MESSAGE, json!({
            "chatId": sm, "messageId": "sm-queued", "text": "SM-QUEUED-NOTE", "attachments": [], "holdForTurnEnd": true,
        })).await.unwrap();
        let successor = if via_tool {
            role_tool(&rig, &sm, "sm-handoff", "hand_off_orchestrator",
                json!({ "summary": "Continue the Space survey", "idempotencyKey": "sm-handoff" })).await.unwrap()
        } else {
            rig.client.call(methods::HAND_OFF_ORCHESTRATOR,
                json!({ "chatId": sm, "summary": "Continue the Space survey", "operationId": "sm-handoff" })).await.unwrap()
        }["chatId"].as_str().unwrap().to_owned();
        wait_for(|| mock_turns_with(&rig.mock, "Continue the Space survey") == 1, "the successor's first turn").await;
        assert!(!rig.core.sessions.turn_in_flight(&sm), "the predecessor stopped before the successor ran ({via_tool})");
        wait_for(|| mock_turns_with(&rig.mock, "SM-QUEUED-NOTE") == 1, "the queued message at the successor").await;
        let turns = rig.mock.turns();
        let first = turns.iter().position(|t| t.prompt.contains("Continue the Space survey")).unwrap();
        let note = turns.iter().position(|t| t.prompt.contains("SM-QUEUED-NOTE")).unwrap();
        assert!(first < note, "the first turn runs before the forwarded message ({via_tool})");
        assert_eq!(entries_with(&rig.core, &successor, "sm-queued"), 1);
        assert_eq!(entries_with(&rig.core, &sm, "sm-queued"), 0, "nothing ran on the predecessor");
        assert_eq!(space_manager_holder(&rig).as_deref(), Some(successor.as_str()));
        rig.mock.release();
        rig.core.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forwarded_space_manager_worker_needs_the_owners_space_manager_capability() {
    // F13 on an older owner.
    use mast_proto::capabilities as caps;
    let rig = rig().await;
    space_manager_enabled(&rig, true, "sm-on").await;
    let sm = start_space_manager(&rig, "sm-start").await.unwrap()["chatId"].as_str().unwrap().to_owned();
    let cwd = rig.root.join("remote-sm-work");
    std::fs::create_dir_all(&cwd).unwrap();
    rig.core.workspace.create_space("remote-space", "other-device", cwd.to_str().unwrap(), None, false).unwrap();
    rig.core.workspace.create_chat("remote-chat", Some("remote-space"), None, None, None).unwrap();
    let remote_item = rig.core.workspace.ensure_chat_work_item("remote-chat").unwrap();
    let mut device = rig.core.workspace.read_devices().unwrap().into_iter().find(|d| d.id == rig.core.device_id).unwrap();
    device.id = "other-device".into();
    device.capabilities = [caps::WORK_OUTLINE_LAUNCH_V1, caps::STANDING_ROLE_LAUNCH_V1].into_iter().map(str::to_owned).collect();
    rig.core.workspace.upsert_device_row(&device);
    let p = space_manager_worker(&rig, &sm, &remote_item, "sm-remote");
    let refused = launch(&rig, &p).await.unwrap_err();
    assert!(refused.message.contains(caps::SPACE_MANAGER_V1), "{}", refused.message);
    device.capabilities.push(caps::SPACE_MANAGER_V1.into());
    rig.core.workspace.upsert_device_row(&device);
    if let Err(error) = launch(&rig, &p).await {
        assert!(!error.message.contains(caps::SPACE_MANAGER_V1), "the capability gate is passed: {}", error.message);
    }
    rig.core.shutdown().await;
}

fn bulk_creates(parent: Option<&str>, prefix: &str) -> Vec<Value> {
    (0..11)
        .map(|i| match parent {
            Some(parent) => json!({ "op": "create", "parentId": parent, "title": format!("{prefix} {i}") }),
            None => json!({ "op": "create", "title": format!("{prefix} {i}") }),
        })
        .collect()
}

fn outline_titles_with(rig: &Rig, prefix: &str) -> usize {
    let inputs = rig.core.workspace.work_outline_inputs(SPACE);
    mast_doc::materialize_work_outline(SPACE, &inputs)
        .items
        .iter()
        .filter(|item| item.title.starts_with(prefix))
        .count()
}

#[tokio::test(flavor = "multi_thread")]
async fn space_manager_bulk_change_waits_for_approval_unless_the_user_skips_it() {
    // F11: over 10 items opens the dry run and an "Approve bulk change"
    // Required Action on the target's project; the user's skip lets it run.
    let rig = rig().await;
    space_manager_enabled(&rig, true, "sm-on").await;
    let sm = start_space_manager(&rig, "sm-start").await.unwrap()["chatId"].as_str().unwrap().to_owned();
    let preview = role_tool(&rig, &sm, "sm-bulk", "work_outline_admin",
        json!({ "idempotencyKey": "sm-bulk-1", "steps": bulk_creates(Some(&rig.item), "Held bulk") })).await.unwrap();
    assert_eq!(preview["needsApproval"], true, "{preview}");
    assert_eq!(preview["count"], 11);
    assert!(preview["preview"].as_array().is_some_and(|lines| !lines.is_empty()), "the dry run is shown");
    assert_eq!(outline_titles_with(&rig, "Held bulk"), 0, "nothing ran");
    let request_id = preview["requestId"].as_str().unwrap();
    let inputs = rig.core.workspace.work_outline_inputs(SPACE);
    let snapshot = mast_doc::materialize_work_outline(SPACE, &inputs);
    let request = snapshot.user_action_requests.iter().find(|r| r.id == request_id).unwrap();
    assert!(request.text.starts_with("Approve bulk change"), "{}", request.text);
    assert!(request.text.contains("Space Manager"), "{}", request.text);
    assert_eq!(request.work_item_id, rig.item, "filed on the target's item");

    // A bulk change naming no existing item has nowhere to file: a clear refusal.
    let refused = role_tool(&rig, &sm, "sm-bulk-root", "work_outline_admin",
        json!({ "idempotencyKey": "sm-bulk-root", "steps": bulk_creates(None, "Root bulk") })).await.unwrap_err();
    assert!(refused.contains("names no existing work item"), "{refused}");
    assert_eq!(outline_titles_with(&rig, "Root bulk"), 0);

    rig.client.call(methods::SET_SPACE_MANAGER_BULK_CONFIRMATION,
        json!({ "spaceId": SPACE, "skipBulkConfirmation": true, "operationId": "sm-skip" })).await.unwrap();
    let done = role_tool(&rig, &sm, "sm-bulk-skip", "work_outline_admin",
        json!({ "idempotencyKey": "sm-bulk-2", "steps": bulk_creates(Some(&rig.item), "Skipped bulk") })).await.unwrap();
    assert_eq!(done["applied"], 11, "{done}");
    assert_eq!(outline_titles_with(&rig, "Skipped bulk"), 11);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn space_manager_worker_is_refused_when_coordination_turns_on_mid_launch() {
    // F13: the second check, just before the first turn, sees a change made
    // after the first one passed.
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let rig = rig().await;
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({ "op": "createWorkItem", "spaceId": SPACE, "parentWorkItemId": rig.item,
                    "title": "Nested task", "operationId": "op-nested" }),
        )
        .await
        .unwrap();
    let nested = derive_id("op-nested", roles::ITEM);
    mark_project(&rig).await;
    set_coordination(&rig, "sm-off-first", json!({"kind": "off"})).await.unwrap();
    space_manager_enabled(&rig, true, "sm-on").await;
    let sm = start_space_manager(&rig, "sm-start").await.unwrap()["chatId"].as_str().unwrap().to_owned();
    let hold = Arc::new(AtomicBool::new(true));
    let entered = Arc::new(AtomicBool::new(false));
    let (held, seen) = (hold.clone(), entered.clone());
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, key| {
        if event == "space_manager_worker_hold" && key == "sm-flip" {
            seen.store(true, SeqCst);
            return held.load(SeqCst);
        }
        false
    })));
    let p = space_manager_worker(&rig, &sm, &nested, "sm-flip");
    let flip = async {
        wait_for(|| entered.load(SeqCst), "the worker launch past its first check").await;
        set_coordination(&rig, "sm-on-mid", json!({"kind": "manager", "delegate": true})).await.unwrap();
        hold.store(false, SeqCst);
    };
    let (result, ()) = tokio::join!(launch(&rig, &p), flip);
    let refused = result.unwrap_err();
    assert!(refused.message.contains("is coordinated"), "{}", refused.message);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(mock_turns_with(&rig.mock, "Read the code"), 0, "no first turn was queued");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn space_manager_cannot_reach_another_space_or_a_guessed_id() {
    // F10: the role's rights end at its own Space.
    let rig = rig().await;
    space_manager_enabled(&rig, true, "sm-on").await;
    let sm = start_space_manager(&rig, "sm-start").await.unwrap()["chatId"].as_str().unwrap().to_owned();
    let cwd = rig.root.join("other-sm-space");
    std::fs::create_dir_all(&cwd).unwrap();
    rig.core.workspace.create_space("other-space", &rig.core.device_id, cwd.to_str().unwrap(), None, false).unwrap();
    rig.core.workspace.create_chat("other-chat", Some("other-space"), None, None, None).unwrap();
    let other_item = rig.core.workspace.ensure_chat_work_item("other-chat").unwrap();
    let other_title = || {
        let inputs = rig.core.workspace.work_outline_inputs("other-space");
        mast_doc::materialize_work_outline("other-space", &inputs).item(&other_item).map(|item| item.title.clone())
    };
    let before = other_title();
    for (key, item) in [("sm-foreign-item", other_item.as_str()), ("sm-guessed-item", "0123456789abcdef0123456789abcdef")] {
        let refused = role_tool(&rig, &sm, key, "work_outline_admin", json!({ "idempotencyKey": key, "steps": [
            { "op": "rename", "itemId": item, "title": "Reached" },
        ]})).await;
        assert!(refused.is_err(), "{key}: {refused:?}");
    }
    assert_eq!(other_title(), before, "the other Space's item is untouched");
    for (key, chat) in [("sm-foreign-chat", "other-chat"), ("sm-guessed-chat", "guessed-chat-id")] {
        let refused = role_tool(&rig, &sm, key, mast_proto::agent_tools::tools::CHAT_ARCHIVE,
            json!({ "chatId": chat, "force": true, "reason": "reach" })).await;
        assert!(refused.is_err(), "{key}: {refused:?}");
    }
    assert!(!rig.core.workspace.chat("other-chat").unwrap().unwrap().archived);
    rig.core.shutdown().await;
}

// ---------------------------------------------------------------------------
// Space Manager B2: project digests
// ---------------------------------------------------------------------------

/// A started Space Manager past its first turn, known to the wake router.
async fn live_space_manager(rig: &Rig) -> String {
    space_manager_enabled(rig, true, "sm-on").await;
    let sm = start_space_manager(rig, "sm-start").await.unwrap()["chatId"].as_str().unwrap().to_owned();
    wait_for_first_role_turn(rig, &sm).await;
    rig.core.orchestrator_wakes.ingest_chats(&rig.core.workspace.read_chats().unwrap()).await;
    sm
}

/// A second top-level project with its own Manager.
async fn second_project_manager(rig: &Rig, op: &str) -> (String, String) {
    rig.client
        .call(methods::WORK_OUTLINE_MUTATE, json!({ "op": "createWorkItem", "spaceId": SPACE, "title": op, "operationId": op }))
        .await
        .unwrap();
    let item = derive_id(op, roles::ITEM);
    rig.client
        .call(methods::WORK_OUTLINE_MUTATE, json!({ "op": "updateWorkItem", "workItemId": item, "changes": { "isProject": true }, "operationId": format!("{op}-mark") }))
        .await
        .unwrap();
    let mut p = manager_params(rig, &format!("{op}-manager"), "Manage the other project");
    p.work_item_id = item.clone();
    let manager = launch(rig, &p).await.unwrap().chat_id;
    wait_for(|| rig.core.workspace.standing_role_chat(mast_proto::StandingRoleKind::Manager, &item).as_deref() == Some(manager.as_str()), "second Manager role").await;
    settle(rig, &manager).await;
    (item, manager)
}

fn held_reports(rig: &Rig, chat: &str) -> Vec<String> {
    rig.core.orchestrator_wakes.status(chat).held.iter().filter_map(|e| e.report.clone()).collect()
}

/// Reports `chat` holds or was already told, once each. A slow run can pass
/// the 120 s batch window, so a report may be delivered before it is checked.
fn reports_seen(rig: &Rig, chat: &str) -> Vec<String> {
    let status = rig.core.orchestrator_wakes.status(chat);
    let mut seen = std::collections::HashSet::new();
    status.held.iter().chain(&status.recent).filter(|e| seen.insert(e.id.clone())).filter_map(|e| e.report.clone()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn digest_routing_with_and_without_space_manager() {
    // REQ-49
    let (rig, manager) = lead_rig().await;
    rig.core.orchestrator_wakes.ingest_chats(&rig.core.workspace.read_chats().unwrap()).await;
    // No Space Manager: a top-level Manager has nobody to report to, as before.
    let refused = rig.core.orchestrator_wakes.report_to_parent(&manager, "PROJ-A before").await.unwrap_err();
    assert!(refused.contains("no parent chat"), "{refused}");

    let sm = live_space_manager(&rig).await;
    let sent = rig.core.orchestrator_wakes.report_to_parent(&manager, "PROJ-A release cut").await.unwrap();
    assert_eq!(sent.parent_chat_id, sm);
    assert_eq!(sent.delivery, "queuedForParent");
    let held = held_reports(&rig, &sm);
    assert_eq!(held.len(), 1, "{held:?}");
    let header = format!("[Project digest, manager, project {}, chat {manager}] status: InProgress", rig.item);
    assert!(held[0].starts_with(&header), "{}", held[0]);
    assert!(held[0].contains("PROJ-A release cut"));
    // A long report arrives bounded.
    let long = format!("PROJ-A long\n{}", "detail ".repeat(3_000));
    let sent = rig.core.orchestrator_wakes.report_to_parent(&manager, &long).await.unwrap();
    assert!(sent.truncated);
    let held = held_reports(&rig, &sm);
    assert_eq!(held.len(), 1, "the newer digest replaces the older: {held:?}");
    assert!(mast_proto::approx_tokens(&held[0]) <= mast_proto::MAX_LEAD_DIGEST_TOKENS);

    // A Lead still reports to its Manager, never to the Space Manager.
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    rig.core.orchestrator_wakes.ingest_chats(&rig.core.workspace.read_chats().unwrap()).await;
    let sent = rig.core.orchestrator_wakes.report_to_parent(&lead, "LEAD-NOTE slice green").await.unwrap();
    assert_eq!(sent.parent_chat_id, manager);
    assert!(reports_seen(&rig, &sm).iter().all(|r| !r.contains("LEAD-NOTE")));

    // The Space Manager's own direct child reports to it as any child does.
    let child = launch(&rig, &params(&rig, "sm-child", "Space Manager helper")).await.unwrap().chat_id;
    rig.core.workspace.set_chat_parent(&child, Some(&sm), "user", 1).unwrap();
    rig.core.orchestrator_wakes.ingest_chats(&rig.core.workspace.read_chats().unwrap()).await;
    let sent = rig.core.orchestrator_wakes.report_to_parent(&child, "SM-CHILD sweep done").await.unwrap();
    assert_eq!(sent.parent_chat_id, sm);
    assert_eq!(reports_seen(&rig, &sm).iter().filter(|r| r.contains("SM-CHILD")).count(), 1);

    // A live parent keeps the report; the Space Manager gets a digest copy.
    let (_, boss) = second_project_manager(&rig, "project-boss").await;
    rig.core.workspace.set_chat_parent(&manager, Some(&boss), "user", 2).unwrap();
    rig.core.orchestrator_wakes.ingest_chats(&rig.core.workspace.read_chats().unwrap()).await;
    let sent = rig.core.orchestrator_wakes.report_to_parent(&manager, "PROJ-A copied up").await.unwrap();
    assert_eq!(sent.parent_chat_id, boss);
    wait_for(
        || held_reports(&rig, &boss).iter().any(|r| r.contains("PROJ-A copied up")) || rig.mock.turns().iter().any(|t| t.prompt.contains("PROJ-A copied up")),
        "the parent's report",
    )
    .await;
    let copies: Vec<String> = reports_seen(&rig, &sm).into_iter().filter(|r| r.contains("PROJ-A copied up")).collect();
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert!(copies[0].starts_with(&header), "{}", copies[0]);
    // The copy does not depend on the parent's own report setting.
    let mut off = rig.core.orchestrator_wakes.status(&boss).settings;
    off.worker_reports = false;
    rig.core.orchestrator_wakes.set_settings(&boss, off).await;
    let sent = rig.core.orchestrator_wakes.report_to_parent(&manager, "PROJ-A quiet parent").await.unwrap();
    assert_eq!((sent.parent_chat_id.as_str(), sent.delivery.as_str()), (boss.as_str(), "parentReportsOff"));
    assert!(reports_seen(&rig, &sm).iter().any(|r| r.starts_with(&header) && r.contains("PROJ-A quiet parent")));
    // A parent that is the Space Manager itself gets the report once, not a copy too.
    rig.core.workspace.set_chat_parent(&manager, Some(&sm), "user", 3).unwrap();
    rig.core.orchestrator_wakes.ingest_chats(&rig.core.workspace.read_chats().unwrap()).await;
    let sent = rig.core.orchestrator_wakes.report_to_parent(&manager, "PROJ-A to its parent").await.unwrap();
    assert_eq!(sent.parent_chat_id, sm);
    let to_sm: Vec<String> = reports_seen(&rig, &sm).into_iter().filter(|r| r.contains("PROJ-A to its parent")).collect();
    assert_eq!(to_sm.len(), 1, "{to_sm:?}");
    assert!(!to_sm[0].starts_with("[Project digest"), "{}", to_sm[0]);
    rig.core.workspace.set_chat_parent(&manager, Some(&boss), "user", 4).unwrap();
    // The parent gone: the Space Manager gets the digest alone.
    rig.core.workspace.set_chat_archived(&boss, true).unwrap();
    rig.core.orchestrator_wakes.ingest_chats(&rig.core.workspace.read_chats().unwrap()).await;
    let sent = rig.core.orchestrator_wakes.report_to_parent(&manager, "PROJ-A orphaned").await.unwrap();
    assert_eq!(sent.parent_chat_id, sm);
    assert!(reports_seen(&rig, &sm).iter().any(|r| r.starts_with(&header) && r.contains("PROJ-A orphaned")));

    // Turned off: back to the behaviour without one.
    space_manager_enabled(&rig, false, "sm-off").await;
    let refused = rig.core.orchestrator_wakes.report_to_parent(&manager, "PROJ-A after").await.unwrap_err();
    assert!(refused.contains("archived"), "{refused}");
    assert!(reports_seen(&rig, &sm).iter().all(|r| !r.contains("PROJ-A after")));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn worker_event_never_reaches_space_manager() {
    // REQ-50
    let (rig, manager) = lead_rig().await;
    let sm = live_space_manager(&rig).await;
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    let leaf = lead_item(&rig, "Leaf", Some(&slice), json!({})).await;
    let leaf_worker = start_worker(&rig, &leaf, "leaf", &lead).await.unwrap();
    let plain = lead_item(&rig, "Plain", None, json!({})).await;
    let plain_worker = start_worker(&rig, &plain, "plain", &manager).await.unwrap();
    rig.core.orchestrator_wakes.ingest_chats(&rig.core.workspace.read_chats().unwrap()).await;
    let workers = [&leaf_worker, &plain_worker];
    for worker in workers {
        rig.core.orchestrator_wakes.report_to_parent(worker, "LEAF-NOISE tests green").await.unwrap();
        rig.core.orchestrator_wakes.ingest_sessions(&[leaf_session(worker, mast_proto::SessionStatus::Errored)]).await;
    }
    // Even with every role above them archived, nothing falls through.
    for chat in [&lead, &manager] {
        rig.core.workspace.set_chat_archived(chat, true).unwrap();
    }
    wake_pass(&rig).await;
    for worker in workers {
        let _ = rig.core.orchestrator_wakes.report_to_parent(worker, "LEAF-NOISE again").await;
        rig.core.orchestrator_wakes.ingest_sessions(&[leaf_session(worker, mast_proto::SessionStatus::Idle)]).await;
        rig.core.orchestrator_wakes.ingest_sessions(&[leaf_session(worker, mast_proto::SessionStatus::Errored)]).await;
    }
    for worker in workers {
        assert_manager_hears_nothing_of(&rig, &sm, worker);
    }
    // Its own child's turn ends and errors do not wake it either.
    let helper = launch(&rig, &params(&rig, "sm-helper", "Space Manager helper")).await.unwrap().chat_id;
    rig.core.workspace.set_chat_parent(&helper, Some(&sm), "user", 1).unwrap();
    rig.core.orchestrator_wakes.ingest_chats(&rig.core.workspace.read_chats().unwrap()).await;
    for status in [mast_proto::SessionStatus::Working, mast_proto::SessionStatus::Idle, mast_proto::SessionStatus::Errored] {
        rig.core.orchestrator_wakes.ingest_sessions(&[leaf_session(&helper, status)]).await;
    }
    assert_manager_hears_nothing_of(&rig, &sm, &helper);
    rig.core.shutdown().await;
}

/// A started Mast Manager on this device, known to the wake router.
async fn live_mast_manager(rig: &Rig) -> String {
    rig.client.call(methods::SET_MAST_MANAGER_ENABLED, json!({ "enabled": true })).await.unwrap();
    let started = rig.client.call(methods::START_MAST_MANAGER, json!({ "idempotencyKey": "mm-digests" })).await.unwrap();
    let mm = started["assistant"]["chatId"].as_str().unwrap().to_owned();
    rig.core.orchestrator_wakes.ingest_chats(&rig.core.workspace.read_chats().unwrap()).await;
    mm
}

#[tokio::test(flavor = "multi_thread")]
async fn mast_manager_digest_routing_with_and_without_space_managers() {
    // C2 (P2)
    let (rig, manager) = lead_rig().await;
    let wakes = &rig.core.orchestrator_wakes;
    wakes.ingest_chats(&rig.core.workspace.read_chats().unwrap()).await;
    // No Mast Manager, no Space Manager: nothing changes.
    let refused = wakes.report_to_parent(&manager, "PROJ-A before").await.unwrap_err();
    assert!(refused.contains("no parent chat"), "{refused}");

    // No Space Manager: the project Manager's digest goes to the Mast Manager.
    let mm = live_mast_manager(&rig).await;
    let sent = wakes.report_to_parent(&manager, "PROJ-A to the Mast Manager").await.unwrap();
    assert_eq!((sent.parent_chat_id.as_str(), sent.delivery.as_str()), (mm.as_str(), "queuedForParent"));
    let header = format!("[Project digest, manager, project {}, chat {manager}] status: InProgress", rig.item);
    let held = held_reports(&rig, &mm);
    assert_eq!(held.len(), 1, "{held:?}");
    assert!(held[0].starts_with(&header), "{}", held[0]);
    // Bounded, and the newer digest replaces the older.
    let long = format!("PROJ-A long\n{}", "detail ".repeat(3_000));
    assert!(wakes.report_to_parent(&manager, &long).await.unwrap().truncated);
    let held = held_reports(&rig, &mm);
    assert_eq!(held.len(), 1, "{held:?}");
    assert!(mast_proto::approx_tokens(&held[0]) <= mast_proto::MAX_LEAD_DIGEST_TOKENS);

    // Worker and Lead reports never reach it.
    let slice = lead_item(&rig, "Slice", None, json!({})).await;
    let lead = start_lead(&rig, &slice, "lead", Some(&manager)).await.unwrap();
    let plain = lead_item(&rig, "Plain", None, json!({})).await;
    let worker = start_worker(&rig, &plain, "plain", &manager).await.unwrap();
    wakes.ingest_chats(&rig.core.workspace.read_chats().unwrap()).await;
    assert_eq!(wakes.report_to_parent(&lead, "LEAD-NOTE slice green").await.unwrap().parent_chat_id, manager);
    assert_eq!(wakes.report_to_parent(&worker, "WORKER-NOTE tests green").await.unwrap().parent_chat_id, manager);
    assert!(reports_seen(&rig, &mm).iter().all(|r| !r.contains("LEAD-NOTE") && !r.contains("WORKER-NOTE")));

    // With a Space Manager: projects report to it, and it reports to the
    // Mast Manager as one bounded digest per Space.
    let sm = live_space_manager(&rig).await;
    let sent = wakes.report_to_parent(&manager, "PROJ-A to the Space Manager").await.unwrap();
    assert_eq!(sent.parent_chat_id, sm);
    assert!(reports_seen(&rig, &mm).iter().all(|r| !r.contains("PROJ-A to the Space Manager")));
    let turns_before = rig.mock.turns().len();
    let sent = wakes.report_to_parent(&sm, "SPACE-FIRST weekly").await.unwrap();
    assert_eq!((sent.parent_chat_id.as_str(), sent.delivery.as_str()), (mm.as_str(), "queuedForParent"));
    wakes.report_to_parent(&sm, &format!("SPACE-SECOND weekly\n{}", "detail ".repeat(3_000))).await.unwrap();
    let from_sm: Vec<String> = held_reports(&rig, &mm).into_iter().filter(|r| r.contains(&format!("chat {sm}]"))).collect();
    assert_eq!(from_sm.len(), 1, "the newer Space digest replaces the older: {from_sm:?}");
    assert!(from_sm[0].starts_with(&format!("[Project digest, spaceManager, project {SPACE}, chat {sm}]")), "{}", from_sm[0]);
    assert!(from_sm[0].contains("SPACE-SECOND") && !from_sm[0].contains("SPACE-FIRST"), "{}", from_sm[0]);
    assert!(mast_proto::approx_tokens(&from_sm[0]) <= mast_proto::MAX_LEAD_DIGEST_TOKENS);

    // One wake carries the batch, after the window.
    wakes.evaluate(&mm, false).await;
    assert!(rig.mock.turns()[turns_before..].iter().all(|t| !t.prompt.contains("SPACE-SECOND")));
    wakes.test_advance_clock(WAKE_WINDOW_MS + 1_000);
    wakes.evaluate(&mm, false).await;
    wait_for(|| rig.mock.turns().iter().any(|t| t.prompt.contains("SPACE-SECOND")), "the Mast Manager's wake").await;
    settle(&rig, &mm).await;
    wakes.evaluate(&mm, false).await;
    let woken = rig.mock.turns()[turns_before..].iter().filter(|t| t.prompt.contains("SPACE-")).count();
    assert_eq!(woken, 1, "one wake for the batch");
    assert!(held_reports(&rig, &mm).is_empty());

    // Turned off: back to the behaviour without one.
    rig.client.call(methods::SET_MAST_MANAGER_ENABLED, json!({ "enabled": false })).await.unwrap();
    assert!(wakes.report_to_parent(&sm, "SPACE-AFTER off").await.is_err());
    space_manager_enabled(&rig, false, "sm-off").await;
    assert!(wakes.report_to_parent(&manager, "PROJ-A after").await.is_err());
    assert!(reports_seen(&rig, &mm).iter().all(|r| !r.contains("SPACE-AFTER") && !r.contains("PROJ-A after")));
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn space_manager_wakes_once_per_digest_batch() {
    // REQ-51: two projects report within one window; one wake carries both.
    let (rig, manager_a) = lead_rig().await;
    let (_, manager_b) = second_project_manager(&rig, "project-b").await;
    let sm = live_space_manager(&rig).await;
    let turns_before = rig.mock.turns().len();
    let wakes = &rig.core.orchestrator_wakes;
    wakes.report_to_parent(&manager_a, "PROJ-A-FIRST draft").await.unwrap();
    wakes.report_to_parent(&manager_b, "PROJ-B-ONLY merged").await.unwrap();
    wakes.report_to_parent(&manager_a, "PROJ-A-SECOND release cut").await.unwrap();
    let held = held_reports(&rig, &sm);
    assert_eq!(held.len(), 2, "one digest per project: {held:?}");
    assert!(held.iter().any(|r| r.contains("PROJ-A-SECOND")) && held.iter().any(|r| r.contains("PROJ-B-ONLY")));
    assert!(held.iter().all(|r| !r.contains("PROJ-A-FIRST")), "replaced: {held:?}");
    // Nothing is said inside the window.
    wakes.evaluate(&sm, false).await;
    assert!(rig.mock.turns()[turns_before..].iter().all(|t| !t.prompt.contains("PROJ-")));

    wakes.test_advance_clock(WAKE_WINDOW_MS + 1_000);
    wakes.evaluate(&sm, false).await;
    wait_for(|| rig.mock.turns().iter().any(|t| t.prompt.contains("PROJ-A-SECOND")), "the Space Manager's wake").await;
    settle(&rig, &sm).await;
    wakes.evaluate(&sm, false).await;
    let turns = rig.mock.turns();
    let woken: Vec<_> = turns[turns_before..].iter().filter(|t| t.prompt.contains("PROJ-")).collect();
    assert_eq!(woken.len(), 1, "one wake for the batch");
    assert!(woken[0].prompt.contains("PROJ-B-ONLY"), "{}", woken[0].prompt);
    assert!(!woken[0].prompt.contains("PROJ-A-FIRST"), "{}", woken[0].prompt);
    assert!(held_reports(&rig, &sm).is_empty());

    // Coalescing: Done holds if either digest said it; the newest blockers win.
    let done = mast_proto::ReportCompletion { tested_sha: "abcdef1".into(), evidence: "tests green".into(), ..Default::default() };
    wakes.report_to_parent_with(&manager_b, "PROJ-B shipped\nBlocker: old CI red", Some(&done)).await.unwrap();
    wakes.report_to_parent(&manager_b, "PROJ-B follow-up\nBlocker: keys pending").await.unwrap();
    let held = held_reports(&rig, &sm);
    assert_eq!(held.len(), 1, "{held:?}");
    assert!(held[0].lines().next().unwrap().ends_with("status: Done"), "{}", held[0]);
    assert!(held[0].contains("\nBlocker: keys pending") && !held[0].contains("old CI red"), "{}", held[0]);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn space_manager_is_nudged_once_when_its_status_is_stale_and_the_space_moved() {
    use mast_engine::orchestrator_wakes::SPACE_STATUS_NUDGE_MS;
    let (rig, manager) = lead_rig().await;
    let sm = live_space_manager(&rig).await;
    let wakes = &rig.core.orchestrator_wakes;
    // Held or delivered, by id: a delivered nudge still counts.
    let held_nudges = || {
        let status = wakes.status(&sm);
        let ids: std::collections::HashSet<String> = status
            .held
            .iter()
            .chain(&status.recent)
            .filter(|e| e.summary.contains("Space status is more than 24 h old"))
            .map(|e| e.id.clone())
            .collect();
        ids.len()
    };
    // A fresh status: activity does not nudge.
    let status = json!({ "updatedAtMs": chrono::Utc::now().timestamp_millis(), "summary": "One project moving" }).to_string();
    role_tool(&rig, &sm, "sm-status", "artifact_publish",
        json!({ "title": "Space status", "role": "space-status", "content": status, "idempotencyKey": "space-status" })).await.unwrap();
    wakes.test_advance_clock(1_000);
    wakes.report_to_parent(&manager, "PROJ-A moved").await.unwrap();
    wakes.nudge_stale_space_statuses().await;
    assert_eq!(held_nudges(), 0, "the status is fresh");

    // Past 24 h with activity since the status: exactly one nudge.
    wakes.test_advance_clock(SPACE_STATUS_NUDGE_MS + 60_000);
    wakes.nudge_stale_space_statuses().await;
    wakes.nudge_stale_space_statuses().await;
    assert_eq!(held_nudges(), 1);
    // More activity, but within 24 h of the nudge: none.
    wakes.test_advance_clock(60_000);
    wakes.report_to_parent(&manager, "PROJ-A moved again").await.unwrap();
    wakes.nudge_stale_space_statuses().await;
    assert_eq!(held_nudges(), 1);
    // 24 h later, with that activity since the nudge: one more.
    wakes.test_advance_clock(SPACE_STATUS_NUDGE_MS);
    wakes.nudge_stale_space_statuses().await;
    assert_eq!(held_nudges(), 2);
    // Idle for another day: an idle Space is never nudged.
    wakes.test_advance_clock(SPACE_STATUS_NUDGE_MS + 60_000);
    wakes.nudge_stale_space_statuses().await;
    assert_eq!(held_nudges(), 2);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_space_manager_publishes_the_space_status() {
    let (rig, manager) = lead_rig().await;
    let sm = live_space_manager(&rig).await;
    let status = json!({
        "updatedAtMs": 1_700_000_000_000_i64, "summary": "Two projects moving",
        "asks": [{ "topic": "release", "title": "Approve the release", "dedupeKey": "release-1", "futureField": 1 }],
        "projects": [{ "itemId": rig.item, "name": "Project A", "coordination": "manager", "state": "active", "done": 1, "total": 3 }],
    })
    .to_string();
    let args = |content: &str| json!({ "title": "Space status", "role": "space-status", "content": content, "idempotencyKey": "space-status" });
    let published = role_tool(&rig, &sm, "sm-status", "artifact_publish", args(&status)).await.unwrap();
    assert!(published.to_string().contains("artifactId"), "{published}");
    let refused = role_tool(&rig, &manager, "mgr-status", "artifact_publish", args(&status)).await.unwrap_err();
    assert!(refused.contains("only this Space's Space Manager"), "{refused}");
    let bad = role_tool(&rig, &sm, "sm-bad", "artifact_publish", args("{\"updatedAtMs\":0}")).await.unwrap_err();
    assert!(bad.contains("updatedAtMs"), "{bad}");
    // A time more than 5 minutes ahead would hold off the stale-status nudge.
    let ahead = json!({ "updatedAtMs": chrono::Utc::now().timestamp_millis() + 10 * 60_000, "summary": "From the future" }).to_string();
    let bad = role_tool(&rig, &sm, "sm-ahead", "artifact_publish", args(&ahead)).await.unwrap_err();
    assert!(bad.contains("in the future"), "{bad}");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_project_reporting_every_90_s_still_wakes_the_space_manager_within_the_window() {
    let (rig, manager) = lead_rig().await;
    let sm = live_space_manager(&rig).await;
    let wakes = &rig.core.orchestrator_wakes;
    let before = rig.mock.turns().len();
    wakes.report_to_parent(&manager, "PROJ-TICK 0").await.unwrap();
    wakes.test_advance_clock(90_000);
    wakes.report_to_parent(&manager, "PROJ-TICK 1").await.unwrap();
    // The replacing digest keeps the window the first one opened.
    wakes.test_advance_clock(31_000);
    wakes.evaluate(&sm, false).await;
    wait_for(|| rig.mock.turns()[before..].iter().any(|t| t.prompt.contains("PROJ-TICK 1")), "a wake by 120 s").await;
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_duplicate_digest_leaves_the_held_one_in_place() {
    let (rig, manager) = lead_rig().await;
    let sm = live_space_manager(&rig).await;
    let wakes = &rig.core.orchestrator_wakes;
    // Start early in a 120 s dedupe bucket so the steps below share one.
    let into = chrono::Utc::now().timestamp_millis().rem_euclid(WAKE_WINDOW_MS);
    if into > WAKE_WINDOW_MS / 2 {
        wakes.test_advance_clock(WAKE_WINDOW_MS - into + 1_000);
    }
    wakes.report_to_parent(&manager, "PROJ-DUP same").await.unwrap();
    wakes.evaluate(&sm, true).await;
    wait_for(|| rig.mock.turns().iter().any(|t| t.prompt.contains("PROJ-DUP same")), "the first digest delivered").await;
    settle(&rig, &sm).await;
    wakes.report_to_parent(&manager, "PROJ-DUP other").await.unwrap();
    // Already delivered in this bucket: not held again, and the newer held digest stays.
    wakes.report_to_parent(&manager, "PROJ-DUP same").await.unwrap();
    let held = held_reports(&rig, &sm);
    assert!(held.iter().any(|r| r.contains("PROJ-DUP other")), "{held:?}");
    rig.core.shutdown().await;
}

/// A peer that holds the parent of `.0`.
struct RemoteParent(String);

impl mast_engine::peer_link::RemoteReportSink for RemoteParent {
    fn report(&self, chat_id: &str, _title: Option<&str>, _text: &str) -> Option<Result<mast_proto::ReportToParentResult, String>> {
        (chat_id == self.0).then(|| {
            Ok(mast_proto::ReportToParentResult {
                parent_chat_id: "peer:remote-boss".into(),
                delivery: "queuedForPeer".into(),
                held_reason: None,
                next_delivery_at_ms: None,
                truncated: false,
            })
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_project_role_with_a_parent_on_another_device_still_digests_to_the_space_manager() {
    let (rig, manager) = lead_rig().await;
    let sm = live_space_manager(&rig).await;
    let wakes = &rig.core.orchestrator_wakes;
    let header = format!("[Project digest, manager, project {}, chat {manager}]", rig.item);
    // A parent row on another device and no peer link: the digest alone.
    rig.core.workspace.create_chat_with_parent("remote-boss", Some(SPACE), None, None, None, None).unwrap();
    let local = rig.core.workspace.chat("remote-boss").unwrap().unwrap();
    rig.core.workspace.import_chat_row(&mast_proto::Chat { device_id: "other-device".into(), ..local }).unwrap();
    rig.core.workspace.set_chat_parent(&manager, Some("remote-boss"), "user", 1).unwrap();
    wakes.ingest_chats(&rig.core.workspace.read_chats().unwrap()).await;
    let sent = wakes.report_to_parent(&manager, "PROJ-R no link").await.unwrap();
    assert_eq!(sent.parent_chat_id, sm);
    assert!(reports_seen(&rig, &sm).iter().any(|r| r.starts_with(&header) && r.contains("PROJ-R no link")));
    // Through a peer link: the peer gets the report and the Space Manager a copy.
    wakes.set_remote_reports(Arc::new(RemoteParent(manager.clone())));
    let sent = wakes.report_to_parent(&manager, "PROJ-R via peer").await.unwrap();
    assert_eq!(sent.parent_chat_id, "peer:remote-boss");
    assert!(reports_seen(&rig, &sm).iter().any(|r| r.starts_with(&header) && r.contains("PROJ-R via peer")));
    let done = mast_proto::ReportCompletion { tested_sha: "abcdef1".into(), evidence: "green".into(), ..Default::default() };
    wakes.report_to_parent_with(&manager, "PROJ-R peer done", Some(&done)).await.unwrap();
    let held = reports_seen(&rig, &sm);
    assert!(held.iter().any(|r| r.contains("PROJ-R peer done") && r.lines().next().unwrap().ends_with("status: Done")), "{held:?}");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_space_manager_cannot_force_an_archive() {
    let rig = rig().await;
    mark_project(&rig).await;
    let sm = live_space_manager(&rig).await;
    let helper = launch(&rig, &params(&rig, "sm-force-helper", "Space Manager helper")).await.unwrap().chat_id;
    rig.core.workspace.set_chat_parent(&helper, Some(&sm), "user", 1).unwrap();
    let refused = role_tool(&rig, &sm, "sm-force", mast_proto::agent_tools::tools::CHAT_ARCHIVE,
        json!({ "chatId": helper, "force": true, "reason": "tidy" })).await.unwrap_err();
    assert!(refused.contains("cannot force an archive"), "{refused}");
    assert!(!rig.core.workspace.chat(&helper).unwrap().unwrap().archived);
    rig.core.shutdown().await;
}

// Reviewer and Verifier item roles (T5b).
#[path = "work_outline_launch/review_roles.rs"]
mod review_roles;
