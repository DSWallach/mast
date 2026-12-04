//! `ImportAgentsFiles` through the RPC: a second import while the first
//! run is live returns that run's chat and work item, launches no new chat
//! and does not fail.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use mast_engine::directives::import::agents_files::markdown_clauses;
use mast_engine::{EngineCore, HarnessRegistry};
use mast_harness::{Harness, HarnessError, RunControls};
use mast_proto::agents_import::{AgentsFileKind, ImportAgentsFilesReply};
use mast_proto::{AgentEvent, DoneStatus, HarnessId, Model, ReasoningLevel, RunRequest, SteeringMode};
use mast_rpc::{RpcClient, methods};
use serde_json::{Value, json};

const SPACE: &str = "space-1";
const USER_CLAUDE: &str = "# Rules\n\n- Run every build on the desktop.\n\n- Never push to the fedora remote.\n\n- Commits carry no agent attribution.\n";

/// Stands in for Claude Code and completes every run at once.
struct FakeClaude;

#[async_trait]
impl Harness for FakeClaude {
    fn id(&self) -> HarnessId {
        HarnessId::ClaudeCode
    }
    fn display_name(&self) -> &str {
        "Fake Claude"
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
        _request: RunRequest,
        _controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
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
        .filter(|i| i.title == "Import agents files")
        .count()
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_rpc_a_second_import_mid_run_returns_the_live_run() {
    crate::require_process_per_test("agents_file_import_rpc_a_second_import_mid_run_returns_the_live_run");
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
    // SAFETY: test-only, single test function in this binary; restored below.
    unsafe { std::env::set_var("HOME", &home) };

    let registry = HarnessRegistry::new();
    registry.register(Arc::new(FakeClaude));
    std::fs::create_dir_all(root.join("data")).unwrap();
    let core = EngineCore::assemble(&root.join("data"), Arc::new(registry), HarnessId::ClaudeCode, None)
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

    let first = import(&client).await;
    let chat_id = first.chat_id.clone().expect("the first import launches a worker");
    let work_item_id = first.work_item_id.clone().expect("the first import makes a work item");
    let chats_after_first = core.workspace.read_chats().unwrap().len();
    assert_eq!(import_items(&core), 1);

    // The worker proposes one clause.
    let clauses = markdown_clauses(&user_claude, USER_CLAUDE, AgentsFileKind::UserInstructions, None);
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
    let second = import(&client).await;
    assert_eq!(second.chat_id.as_deref(), Some(chat_id.as_str()));
    assert_eq!(second.work_item_id.as_deref(), Some(work_item_id.as_str()));
    assert_eq!(core.workspace.read_chats().unwrap().len(), chats_after_first, "no new chat");
    assert_eq!(import_items(&core), 1, "no new work item");

    // SAFETY: as above.
    match previous_home {
        Some(home) => unsafe { std::env::set_var("HOME", home) },
        None => unsafe { std::env::remove_var("HOME") },
    }
}
