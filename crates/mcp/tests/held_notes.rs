//! `send_message` with `holdUntilWork` against a real offline engine: the
//! validation an agent sees, the row the host keeps, and the sender it records.

use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use mast_engine::{EngineCore, HarnessRegistry};
use mast_harness::{Harness, HarnessError, RunControls};
use mast_mcp::{Mast, Tools};
use mast_proto::{AgentEvent, DoneStatus, HarnessId, Model, ReasoningLevel, RunRequest, SteeringMode};
use mast_rpc::methods;
use serde_json::{Value, json};

#[path = "../../../test_support/isolation.rs"]
mod test_isolation;

const SPACE: &str = "space-1";
const PARENT: &str = "chat-parent";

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
        request: RunRequest,
        _controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        Ok(futures::stream::iter(vec![
            Ok(AgentEvent::SessionStarted {
                harness: HarnessId::ClaudeCode,
                model: "fake".into(),
                tools: vec![],
                cwd: request.cwd,
                session_id: "sess-fake".into(),
                assistant_message_id: "a-1".into(),
                chat_id: None,
                space_id: None,
            }),
            Ok(AgentEvent::Done {
                status: DoneStatus::Completed,
                result: None,
                error: None,
                session_id: Some("sess-fake".into()),
            }),
        ])
        .boxed())
    }
}

/// An engine with a caller chat and an idle worker chat it created.
async fn rig() -> (EngineCore, Tools, String, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(FakeClaude));
    let core = EngineCore::assemble(&root.join("data"), Arc::new(registry), HarnessId::ClaudeCode, None)
        .expect("engine core assembles");
    let admin = mast_rpc::memory_client(core.rpc_service());
    admin
        .call(
            methods::MUTATE,
            json!({ "op": "createSpace", "spaceId": SPACE, "deviceId": core.device_id,
                    "path": project.to_string_lossy() }),
        )
        .await
        .unwrap();
    admin
        .call(
            methods::MUTATE,
            json!({ "op": "createChat", "chatId": PARENT, "spaceId": SPACE, "deviceId": core.device_id,
                    "config": { "harness": "claude-code", "model": null, "reasoning": null,
                                "sandbox": "workspace-write" } }),
        )
        .await
        .unwrap();
    let lease = core.sessions.agent_tokens().mint(PARENT, "run-1", SPACE, &core.device_id);
    let tools = Tools::new(Arc::new(Mast::with_client(
        mast_rpc::memory_client(core.rpc_service()),
        Some(lease.token().to_owned()),
    )));
    // The token is valid only while its lease lives; it must outlast the rig.
    std::mem::forget(lease);
    let created = tools
        .call(
            "create_chat",
            json!({ "project": SPACE, "harness": "claude-code", "title": "Worker", "idempotency_key": "make-worker" }),
        )
        .await
        .unwrap();
    let worker = created["chatId"].as_str().unwrap().to_owned();
    (core, tools, worker, tmp)
}

fn hold_args(chat: &str, key: Option<&str>) -> Value {
    let mut args = json!({ "chat": chat, "text": "keep tests small", "holdUntilWork": true });
    if let Some(key) = key {
        args["idempotencyKey"] = json!(key);
    }
    args
}

/// H1 and §4.3: the call returns `held`, the row waits in the recipient's queue gated,
/// it records the sending chat, and a retry with the same key holds one copy.
#[tokio::test(flavor = "multi_thread")]
async fn send_message_records_source_chat_on_queued_rows() {
    let (core, tools, worker, _tmp) = rig().await;
    let sent = tools.call("send_message", hold_args(&worker, Some("hold-1"))).await.unwrap();
    assert_eq!(sent["sent"]["delivery"], "held");
    let again = tools.call("send_message", hold_args(&worker, Some("hold-1"))).await.unwrap();
    assert_eq!(again["sent"]["delivery"], "held");
    let rows = core.doc_host.open(&worker).unwrap().doc().read_queue().unwrap();
    assert_eq!(rows.len(), 1, "a retry with the same key holds one row");
    assert_eq!(rows[0].source_chat_id.as_deref(), Some(PARENT));
    assert!(matches!(rows[0].delivery_gate, Some(mast_doc::QueueDeliveryGate::HeldUntilWork { .. })));
    assert!(rows[0].text.contains("keep tests small"));
    core.shutdown().await;
}

/// H16
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_with_wait_or_an_explicit_mode_is_rejected() {
    let (core, tools, worker, _tmp) = rig().await;
    let mut with_wait = hold_args(&worker, Some("hold-wait"));
    with_wait["wait"] = json!(true);
    assert!(tools.call("send_message", with_wait).await.is_err());
    for mode in ["run", "steer"] {
        let mut args = hold_args(&worker, Some(&format!("hold-{mode}")));
        args["mode"] = json!(mode);
        let err = tools.call("send_message", args).await.unwrap_err();
        assert!(err.contains("holdUntilWork"), "{err}");
    }
    assert!(core.doc_host.open(&worker).unwrap().doc().read_queue().unwrap().is_empty());
    core.shutdown().await;
}

/// H10, C04: a hold without a key gets one derived from the call, the chat
/// and the turn, so a same-turn retry still holds one copy.
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_without_a_key_derives_one_per_turn() {
    let (core, tools, worker, _tmp) = rig().await;
    let sent = tools.call("send_message", hold_args(&worker, None)).await.unwrap();
    assert_eq!(sent["sent"]["delivery"], "held");
    tools.call("send_message", hold_args(&worker, None)).await.unwrap();
    let rows = core.doc_host.open(&worker).unwrap().doc().read_queue().unwrap();
    assert_eq!(rows.len(), 1, "a same-turn retry holds one row");
    core.shutdown().await;
}
