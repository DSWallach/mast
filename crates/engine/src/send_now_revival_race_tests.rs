//! "Send now" against a revival that wins the dispatch lock.
//!
//! An Interrupt send decides whether a turn is in flight and then dispatches.
//! A crash revival dispatches through the same per-chat lock. If the decision
//! is made outside the lock, the revival can start its run between the two:
//! the send saw no turn, interrupted nothing, and its dispatch then finds the
//! revived run live and steers into it instead of replacing it.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use mast_harness::{Harness, HarnessError, RunControls};
use mast_proto::{AgentEvent, DoneStatus, HarnessId, Model, ReasoningLevel, RunRequest, SteeringMode};

use crate::{EngineCore, HarnessRegistry};

const CHAT: &str = "chat-send-now-race";

/// Every run publishes `SessionStarted` and then stays open until it is
/// interrupted. Prompts are recorded per run, so a prompt that was steered into
/// a live run never shows up here.
struct HeldHarness {
    prompts: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Harness for HeldHarness {
    fn id(&self) -> HarnessId {
        HarnessId::Mock
    }
    fn display_name(&self) -> &str {
        "Held"
    }
    fn supports_steering(&self) -> bool {
        true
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
        controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        self.prompts.lock().unwrap().push(request.prompt.clone());
        let mut steering = controls.steering;
        let started = futures::stream::iter(vec![Ok(AgentEvent::SessionStarted {
            harness: HarnessId::Mock,
            model: "mock-1".into(),
            tools: vec![],
            cwd: request.cwd.clone(),
            session_id: "sess-race".into(),
            assistant_message_id: format!("a-{}", request.prompt),
            chat_id: None,
            space_id: None,
        })]);
        // Steered text is swallowed: the run only ends when it is interrupted.
        let held = futures::stream::once(async move {
            while steering.recv().await.is_some() {}
            Ok(AgentEvent::Done {
                status: DoneStatus::Interrupted,
                result: None,
                error: None,
                session_id: Some("sess-race".into()),
            })
        });
        Ok(started.chain(held).boxed())
    }
}

async fn wait_for<F: FnMut() -> bool>(mut predicate: F, what: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !predicate() {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn send_now_is_not_steered_into_a_run_revived_between_its_check_and_dispatch() {
    let tmp = tempfile::tempdir().unwrap();
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(HeldHarness { prompts: prompts.clone() }));
    let core = EngineCore::assemble(&tmp.path().join("data"), Arc::new(registry), HarnessId::Mock, None)
        .expect("engine core assembles");
    let client = mast_rpc::memory_client(core.rpc_service());
    client
        .call(
            mast_rpc::methods::MUTATE,
            serde_json::json!({ "op": "createChat", "chatId": CHAT, "deviceId": core.device_id }),
        )
        .await
        .expect("createChat");
    // Pre-title so the auto-titler never dispatches a run of its own.
    core.workspace.rename_chat(CHAT, "Pre-titled").expect("rename chat");

    // A turn whose run the revival will repeat, and a held row behind it.
    core.doc_host.queue_message(CHAT, "opening", Vec::new()).expect("queue opening");
    wait_for(|| prompts.lock().unwrap().iter().any(|p| p == "opening"), "the opening turn").await;
    let urgent = core.doc_host.queue_message(CHAT, "urgent", Vec::new()).expect("queue urgent");
    // Cancel ends the run and freezes the queue: no turn is in flight, and the
    // row waits for an explicit send.
    core.doc_host
        .queue_command(CHAT, mast_doc::SessionCommandPayload::Interrupt {})
        .expect("queue interrupt");
    wait_for(|| !core.sessions.turn_in_flight(CHAT), "the opening turn to end").await;
    let opening_id = core
        .doc_host
        .open(CHAT)
        .unwrap()
        .doc()
        .read_entries()
        .unwrap()
        .into_iter()
        .find(|entry| entry.role == mast_doc::MessageRole::User)
        .expect("the opening message")
        .id;
    assert_eq!(prompts.lock().unwrap().as_slice(), ["opening"]);

    // Learn when each caller reaches the dispatch lock.
    let (arrived_tx, mut arrived_rx) = tokio::sync::mpsc::unbounded_channel();
    let arrivals = AtomicUsize::new(0);
    core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, chat| {
        if event == "dispatch_lock_wait" && chat == CHAT {
            let _ = arrived_tx.send(arrivals.fetch_add(1, Ordering::SeqCst) + 1);
        }
        false
    })));

    let held = core.sessions.lock_dispatch(CHAT).await;
    assert_eq!(arrived_rx.recv().await, Some(1), "taking the lock here announces itself first");
    // The revival queues on the lock first, so it wins the dispatch.
    core.sessions.spawn_revival(CHAT.to_owned(), opening_id, "opening".to_owned(), 1);
    let arrival = tokio::time::timeout(Duration::from_secs(10), arrived_rx.recv()).await;
    assert_eq!(arrival.expect("revival reaches the lock"), Some(2));
    // The explicit send runs its in-flight check while the revival waits (no
    // turn yet), then waits for the lock: behind the revival either way.
    let send = {
        let host = core.doc_host.clone();
        let urgent = urgent.clone();
        tokio::spawn(async move { host.send_queued_now(CHAT, &urgent).await })
    };
    let arrival = tokio::time::timeout(Duration::from_secs(10), arrived_rx.recv()).await;
    assert_eq!(arrival.expect("send reaches the lock"), Some(3));
    assert!(!core.sessions.turn_in_flight(CHAT), "nothing runs while the lock is held");
    drop(held);

    let sent = tokio::time::timeout(Duration::from_secs(20), send)
        .await
        .expect("send now settles")
        .expect("send task")
        .expect("send now succeeds");
    assert!(sent);
    // The revival ran first, then the explicit send replaced that run with a
    // run of its own (a new SessionStarted for it) instead of steering into it.
    wait_for(
        || prompts.lock().unwrap().as_slice() == ["opening", "opening", "urgent"],
        "the explicit send to start its own run after the revival",
    )
    .await;

    core.sessions.agent_tokens().manager_status().set_test_hook(None);
    core.shutdown().await;
}
