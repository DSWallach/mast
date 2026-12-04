//! `ImportAgentsFiles` through the RPC: a second import while the first
//! run is live returns that run's chat and work item, launches no new chat
//! and does not fail; a launch that fails leaves no run behind, so the next
//! import launches afresh; a run whose chat ended with clauses left is
//! launched again rather than returned; the worker runs read-only, on a
//! harness that can (Claude Code, then Codex) when the default cannot, and
//! the import is refused up front when none here can.

use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use mast_engine::directives::import::agents_files::markdown_clauses;
use mast_engine::work_outline_launch::LaunchStep;
use mast_engine::{EngineCore, HarnessRegistry};
use mast_harness::{Harness, HarnessError, RunControls};
use mast_proto::agents_import::{AgentsFileKind, ImportAgentsFilesReply};
use mast_proto::{AgentEvent, DoneStatus, HarnessId, Model, ReasoningLevel, RunRequest, SandboxLevel, SteeringMode};
use mast_rpc::{RpcClient, methods};
use serde_json::{Value, json};

const SPACE: &str = "space-1";
const USER_CLAUDE: &str = "# Rules\n\n- Run every build on the desktop.\n\n- Never push to the fedora remote.\n\n- Commits carry no agent attribution.\n";

type Runs = Arc<Mutex<Vec<(HarnessId, SandboxLevel)>>>;

/// Stands in for a harness (`id`): completes every run at once, or (`hold`)
/// keeps it running until the test ends. Records each run's harness and
/// sandbox.
struct FakeHarness {
    id: HarnessId,
    hold: bool,
    runs: Runs,
}

#[async_trait]
impl Harness for FakeHarness {
    fn id(&self) -> HarnessId {
        self.id
    }
    fn display_name(&self) -> &str {
        "Fake harness"
    }
    fn supports_steering(&self) -> bool {
        false
    }
    fn steering_mode(&self) -> SteeringMode {
        SteeringMode::TurnBoundary
    }
    fn reasoning_levels(&self) -> &[ReasoningLevel] {
        &[ReasoningLevel::Medium]
    }
    async fn models(&self) -> Result<Vec<Model>, HarnessError> {
        Ok(vec![])
    }
    async fn run(
        &self,
        request: RunRequest,
        _controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        self.runs.lock().unwrap().push((self.id, request.sandbox));
        if self.hold {
            return Ok(futures::stream::pending().boxed());
        }
        Ok(futures::stream::iter(vec![Ok(AgentEvent::Done {
            status: DoneStatus::Completed,
            result: None,
            error: None,
            session_id: Some("sess-fake".into()),
        })])
        .boxed())
    }
}

async fn import(client: &RpcClient) -> ImportAgentsFilesReply {
    let reply = client
        .call(methods::IMPORT_AGENTS_FILES, json!({ "spaceId": SPACE }))
        .await
        .expect("ImportAgentsFiles succeeds");
    serde_json::from_value(reply).expect("reply decodes")
}

fn import_items(core: &EngineCore) -> usize {
    let inputs = core.workspace.work_outline_inputs(SPACE);
    mast_doc::materialize_work_outline(SPACE, &inputs)
        .items
        .iter()
        .filter(|i| i.title == "Import agents files" && i.archived_at.is_none())
        .count()
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// An engine whose HOME holds a user `CLAUDE.md`, with one Space.
struct Fixture {
    _tmp: tempfile::TempDir,
    user_claude: std::path::PathBuf,
    core: EngineCore,
    client: RpcClient,
    runs: Runs,
    previous_home: Option<std::ffi::OsString>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // SAFETY: test-only; each test runs in its own process (nextest).
        match self.previous_home.take() {
            Some(home) => unsafe { std::env::set_var("HOME", home) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }
}

async fn fixture(test: &str, hold: bool) -> Fixture {
    fixture_on(test, hold, HarnessId::ClaudeCode, &[HarnessId::ClaudeCode]).await
}

/// The fixture with `default` as the host's default harness and fakes
/// registered for `offered`.
async fn fixture_on(test: &str, hold: bool, default: HarnessId, offered: &[HarnessId]) -> Fixture {
    crate::require_process_per_test(test);
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let home = root.join("home");
    let user_claude = home.join(".claude").join("CLAUDE.md");
    write(&user_claude, USER_CLAUDE);
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    // The engine reads the agents files under HOME; this test's process is
    // its own (nextest), so pointing HOME at the fixture is contained.
    let previous_home = std::env::var_os("HOME");
    // SAFETY: test-only, one test per process; restored on drop.
    unsafe { std::env::set_var("HOME", &home) };

    let registry = HarnessRegistry::new();
    let runs: Runs = Arc::new(Mutex::new(Vec::new()));
    for id in offered {
        registry.register(Arc::new(FakeHarness { id: *id, hold, runs: runs.clone() }));
    }
    std::fs::create_dir_all(root.join("data")).unwrap();
    let core = EngineCore::assemble(&root.join("data"), Arc::new(registry), default, None)
        .expect("engine core assembles");
    let client = mast_rpc::memory_client(core.rpc_service());
    client
        .call(
            methods::MUTATE,
            json!({ "op": "createSpace", "spaceId": SPACE, "deviceId": core.device_id,
                    "path": project.to_string_lossy() }),
        )
        .await
        .unwrap();
    Fixture { _tmp: tmp, user_claude, core, client, runs, previous_home }
}

/// Its prompt quotes the user's agents files and it needs only
/// `import_propose`, so the worker never runs with shell or write tools:
/// every run is read-only, whatever the Space's default sandbox.
#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_rpc_the_worker_runs_read_only() {
    let fx = fixture("agents_file_import_rpc_the_worker_runs_read_only", true).await;
    let first = import(&fx.client).await;
    first.chat_id.expect("the import launches a worker");
    assert_eq!(first_run(&fx).await, [(HarnessId::ClaudeCode, SandboxLevel::ReadOnly)]);
}

/// The runs recorded once the worker's first run reaches a harness.
async fn first_run(fx: &Fixture) -> Vec<(HarnessId, SandboxLevel)> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while fx.runs.lock().unwrap().is_empty() {
        assert!(std::time::Instant::now() < deadline, "the worker's run reaches the harness");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    fx.runs.lock().unwrap().clone()
}

/// On a default harness with no read-only mode (Cursor), the worker runs on
/// one that has one, read-only, rather than on the default, where every run
/// would be refused.
#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_rpc_a_cursor_default_runs_the_worker_on_a_read_only_harness() {
    let fx = fixture_on(
        "agents_file_import_rpc_a_cursor_default_runs_the_worker_on_a_read_only_harness",
        true,
        HarnessId::Cursor,
        &[HarnessId::Cursor, HarnessId::ClaudeCode],
    )
    .await;
    let first = import(&fx.client).await;
    let chat_id = first.chat_id.expect("the import launches a worker");
    let config = fx.core.workspace.chat_config(&chat_id).expect("the worker chat has a config");
    assert_eq!(config.harness, HarnessId::ClaudeCode);
    assert_eq!(first_run(&fx).await, [(HarnessId::ClaudeCode, SandboxLevel::ReadOnly)]);
}

/// With no harness here that can run read-only, the import is refused up
/// front with a message saying what to set up: no work item, no chat, and a
/// second click is refused the same way rather than retried.
#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_rpc_no_read_only_harness_refuses_up_front() {
    let fx = fixture_on(
        "agents_file_import_rpc_no_read_only_harness_refuses_up_front",
        true,
        HarnessId::Cursor,
        &[HarnessId::Cursor],
    )
    .await;
    let chats_before = fx.core.workspace.read_chats().unwrap().len();
    for _ in 0..2 {
        let refused = fx.client.call(methods::IMPORT_AGENTS_FILES, json!({ "spaceId": SPACE })).await;
        let message = format!("{:?}", refused.expect_err("the import is refused"));
        assert!(message.contains("needs Claude Code or Codex"), "{message}");
        assert!(message.contains("Cursor"), "{message}");
        assert_eq!(import_items(&fx.core), 0, "no work item is made");
        assert_eq!(fx.core.workspace.read_chats().unwrap().len(), chats_before, "no chat is made");
    }
    assert!(fx.runs.lock().unwrap().is_empty(), "nothing runs");
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_rpc_a_second_import_mid_run_returns_the_live_run() {
    let fx = fixture("agents_file_import_rpc_a_second_import_mid_run_returns_the_live_run", true).await;
    let (core, client) = (&fx.core, &fx.client);

    let first = import(client).await;
    let chat_id = first.chat_id.clone().expect("the first import launches a worker");
    let work_item_id = first.work_item_id.clone().expect("the first import makes a work item");
    let chats_after_first = core.workspace.read_chats().unwrap().len();
    assert_eq!(import_items(core), 1);

    // The worker proposes one clause.
    let clauses = markdown_clauses(&fx.user_claude, USER_CLAUDE, AgentsFileKind::UserInstructions, None);
    assert!(clauses.len() >= 2, "{clauses:?}");
    let clause = &clauses[0];
    let lease = core.sessions.agent_tokens().mint(&chat_id, "run-1", SPACE, &core.device_id);
    let proposed: Value = client
        .call(
            mast_proto::agent_tools::TOOL_CALL_METHOD,
            json!({ "token": lease.token(),"tool": "import_propose", "arguments": {
                "idempotencyKey": "propose-1",
                "path": clause.path, "startLine": clause.start_line, "endLine": clause.end_line,
                "contentHash": clause.content_hash, "target": clause.target().as_str(),
                "text": "Run every build on the desktop.",
            } }),
        )
        .await
        .expect("import_propose succeeds");
    assert_eq!(proposed["remaining"], json!(clauses.len() as u32 - 1), "{proposed}");

    // Import again: fewer fresh clauses, so a different prompt, but the run is live.
    let second = import(client).await;
    assert_eq!(second.chat_id.as_deref(), Some(chat_id.as_str()));
    assert_eq!(second.work_item_id.as_deref(), Some(work_item_id.as_str()));
    assert_eq!(core.workspace.read_chats().unwrap().len(), chats_after_first, "no new chat");
    assert_eq!(import_items(core), 1, "no new work item");
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_rpc_a_failed_launch_leaves_no_run_and_the_next_import_launches() {
    let fx = fixture("agents_file_import_rpc_a_failed_launch_leaves_no_run_and_the_next_import_launches", true).await;
    let (core, client) = (&fx.core, &fx.client);

    core.test_inject_work_item_launch_fault(LaunchStep::Validated);
    let failed = client.call(methods::IMPORT_AGENTS_FILES, json!({ "spaceId": SPACE })).await;
    assert!(failed.is_err(), "the injected launch failure is reported: {failed:?}");
    assert_eq!(import_items(core), 0, "the failed run's item is archived");

    // The next click launches afresh: a chat that exists, not the failed run.
    let next = import(client).await;
    let chat_id = next.chat_id.clone().expect("a fresh worker is launched");
    let work_item_id = next.work_item_id.clone().expect("with a fresh work item");
    assert!(core.workspace.chat(&chat_id).unwrap().is_some(), "the returned chat exists");
    assert_eq!(import_items(core), 1);
    let item = core.workspace.work_item_space(&work_item_id);
    assert_eq!(item.as_deref(), Some(SPACE));

    // And it is the live run from now on.
    let again = import(client).await;
    assert_eq!(again.chat_id.as_deref(), Some(chat_id.as_str()));
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_rpc_a_run_whose_chat_finished_is_relaunched() {
    let fx = fixture("agents_file_import_rpc_a_run_whose_chat_finished_is_relaunched", false).await;
    let (core, client) = (&fx.core, &fx.client);

    let first = import(client).await;
    let chat_id = first.chat_id.clone().expect("the first import launches a worker");
    let work_item_id = first.work_item_id.clone().expect("the first import makes a work item");

    // The worker's turn ends without proposing anything: its clauses are left.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let session = core.sessions.session_status(&chat_id);
        let done = session.is_some_and(|s| {
            s.status == mast_proto::SessionStatus::Idle && s.last_completed_turn.is_some()
        }) || core.workspace.chat(&chat_id).unwrap().is_some_and(|c| c.harness_session_id.is_some());
        if done {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the fake run finishes");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // A new click launches afresh instead of returning the dead run.
    let next = import(client).await;
    let next_chat = next.chat_id.clone().expect("a fresh worker is launched");
    assert_ne!(next_chat, chat_id);
    assert_ne!(next.work_item_id.as_deref(), Some(work_item_id.as_str()));
    assert!(core.workspace.chat(&next_chat).unwrap().is_some(), "the returned chat exists");
    assert_eq!(import_items(core), 1, "the dead run's item is archived");
}
