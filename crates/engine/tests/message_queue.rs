//! The pending-message queue: what happens to a message typed while the agent
//! is busy, and how it eventually reaches the agent.
//!
//! The policy under test (`DocHost::drain_queue`):
//! - idle agent → the queue drains immediately, in order;
//! - busy agent that only takes input at a turn boundary → the queue HOLDS,
//!   and flushes when the turn ends;
//! - busy agent, including one that takes input mid-turn → held until turn end;
//! - "send now" → interrupts whatever is running.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;

use mast_doc::{
    MessagePart, MessageRole, QueueDeliveryGate, SessionCommandPayload, SessionMessageEntry,
};
use mast_engine::doc_host::{BeginQueueEditOutcome, FinishQueueEditAction, FinishQueueEditOutcome};
use mast_engine::{EngineCore, HarnessRegistry};
use mast_harness::{Harness, HarnessError, RunControls};
use mast_proto::{
    AgentEvent, DoneStatus, HarnessId, Model, ReasoningLevel, RunRequest, SteeringMode,
    UserInputQuestion,
};

const CHAT: &str = "chat-queue";

/// A turn that does not end until the test says so, so "the agent is busy" is
/// a state the test controls rather than races.
struct HeldHarness {
    steering: SteeringMode,
    finish: tokio::sync::broadcast::Sender<()>,
    prompts: Arc<Mutex<Vec<String>>>,
    requests: Mutex<Vec<RunRequest>>,
    prompt_ready: tokio::sync::Notify,
    /// Park the first turn on a question instead of just hanging, so the chat
    /// sits in `AwaitingInput` rather than `Working`.
    asks: bool,
    /// The Mock id skips the per-turn quota gate; a tracked-or-untracked
    /// provider id takes the gated delivery path.
    id: HarnessId,
}

impl HeldHarness {
    fn new(steering: SteeringMode) -> (Arc<Self>, Arc<Mutex<Vec<String>>>) {
        Self::build(steering, false, HarnessId::Mock)
    }

    fn asking(steering: SteeringMode) -> (Arc<Self>, Arc<Mutex<Vec<String>>>) {
        Self::build(steering, true, HarnessId::Mock)
    }

    /// A harness the quota gate does not exempt as Mock, so queued rows go
    /// through the deferred transcript write (using an untracked harness so no
    /// live quota probe is needed).
    fn gated(steering: SteeringMode) -> (Arc<Self>, Arc<Mutex<Vec<String>>>) {
        Self::build(steering, false, HarnessId::Pi)
    }

    fn build(steering: SteeringMode, asks: bool, id: HarnessId) -> (Arc<Self>, Arc<Mutex<Vec<String>>>) {
        let (finish, _) = tokio::sync::broadcast::channel(16);
        let prompts = Arc::new(Mutex::new(Vec::new()));
        (
            Arc::new(Self {
                steering,
                finish,
                prompts: prompts.clone(),
                requests: Mutex::new(Vec::new()),
                prompt_ready: tokio::sync::Notify::new(),
                asks,
                id,
            }),
            prompts,
        )
    }

    async fn wait_for_prompt(&self, text: &str) {
        while !self.prompts.lock().unwrap().iter().any(|prompt| prompt == text) {
            self.prompt_ready.notified().await;
        }
    }
}

#[async_trait]
impl Harness for HeldHarness {
    fn id(&self) -> HarnessId {
        self.id
    }
    fn display_name(&self) -> &str {
        "Held"
    }
    fn supports_steering(&self) -> bool {
        true
    }
    fn steering_mode(&self) -> SteeringMode {
        self.steering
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
        // Publish the prompt only after the completion receiver exists: tests
        // use its appearance as the signal that the turn can be finished.
        let mut finish = self.finish.subscribe();
        self.prompts.lock().unwrap().push(request.prompt.clone());
        self.requests.lock().unwrap().push(request.clone());
        self.prompt_ready.notify_one();
        if self.asks {
            // Only the engine can mint a request id it will honour, so the
            // question has to go through controls rather than the stream.
            let _answer = (controls.request_input)(vec![UserInputQuestion { permission: None,
                command_approval: None,
                approval_scope: None,
                allow_custom: false,
                id: "q1".into(),
                header: "Choose".into(),
                question: "which one?".into(),
                options: vec!["a".into(), "b".into()],
                multi_select: false,
            }]);
        }
        let mut steering = controls.steering;
        let started = futures::stream::iter(vec![Ok(AgentEvent::SessionStarted {
            harness: HarnessId::Mock,
            model: "mock-1".into(),
            tools: vec![],
            cwd: request.cwd.clone(),
            session_id: "sess-queue".into(),
            assistant_message_id: format!("a-{}", request.prompt),
            chat_id: None,
            space_id: None,
        })]);
        let done = futures::stream::once(async move {
            loop {
                tokio::select! {
                    _ = finish.recv() => {
                        return Ok(AgentEvent::Done {
                            status: DoneStatus::Completed,
                            result: None,
                            error: None,
                            session_id: Some("sess-queue".into()),
                        });
                    }
                    steer = steering.recv() => {
                        if steer.is_none() {
                            return Ok(AgentEvent::Done {
                                status: DoneStatus::Completed,
                                result: None,
                                error: None,
                                session_id: Some("sess-queue".into()),
                            });
                        }
                    }
                }
            }
        });
        Ok(started.chain(done).boxed())
    }
}

async fn wait_for<F>(mut predicate: F, what: &str)
where
    F: FnMut() -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !predicate() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

fn queue_texts(core: &EngineCore) -> Vec<String> {
    core.doc_host
        .open(CHAT)
        .ok()
        .and_then(|h| h.doc().read_queue().ok())
        .unwrap_or_default()
        .into_iter()
        .map(|item| item.text)
        .collect()
}

fn user_messages(core: &EngineCore) -> Vec<String> {
    let entries: Vec<SessionMessageEntry> = core
        .doc_host
        .open(CHAT)
        .ok()
        .and_then(|h| h.doc().read_entries().ok())
        .unwrap_or_default();
    // Raw document order, never sorted: released rows are inserted ahead of
    // their note, and this is the order the UI and `read_chat` show.
    entries
        .iter()
        .filter(|e| e.role == MessageRole::User)
        .map(|e| {
            e.parts
                .iter()
                .filter_map(|p| match p {
                    MessagePart::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("")
        })
        .collect()
}

/// The transcript's user messages in raw document order, once every released row has landed. A
/// released row is written after its delivery is accepted, a moment after the note itself, and
/// is inserted ahead of the note.
async fn expect_user_messages<S: Into<String>>(core: &EngineCore, expected: impl IntoIterator<Item = S>) {
    let expected: Vec<String> = expected.into_iter().map(Into::into).collect();
    for _ in 0..200 {
        if user_messages(core) == expected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(user_messages(core), expected);
}

fn user_message_id(core: &EngineCore, text: &str) -> Option<String> {
    core.doc_host
        .open(CHAT)
        .ok()?
        .doc()
        .read_entries()
        .ok()?
        .into_iter()
        .find(|entry| {
            entry.role == MessageRole::User
                && entry.parts.iter().any(
                    |part| matches!(part, MessagePart::Text { text: body, .. } if body == text),
                )
        })
        .map(|entry| entry.id)
}

async fn setup(steering: SteeringMode) -> (EngineCore, Arc<HeldHarness>, Arc<Mutex<Vec<String>>>) {
    setup_with(HeldHarness::new(steering)).await
}

/// [`setup`] with a harness whose turn parks on a question.
async fn setup_asking(
    steering: SteeringMode,
) -> (EngineCore, Arc<HeldHarness>, Arc<Mutex<Vec<String>>>) {
    setup_with(HeldHarness::asking(steering)).await
}

async fn setup_with(
    built: (Arc<HeldHarness>, Arc<Mutex<Vec<String>>>),
) -> (EngineCore, Arc<HeldHarness>, Arc<Mutex<Vec<String>>>) {
    let tmp = tempfile::tempdir().unwrap();
    // Leak the tempdir guard: the engine outlives this helper and the test only
    // cares that the path is unique per run.
    let path = tmp.keep();
    let (harness, prompts) = built;
    let core = assemble_at(&path.join("data"), harness.clone());
    create_chat(&core).await;
    (core, harness, prompts)
}

fn assemble_at(path: &std::path::Path, harness: Arc<HeldHarness>) -> EngineCore {
    let registry = HarnessRegistry::new();
    let id = harness.id();
    registry.register(harness);
    EngineCore::assemble(path, Arc::new(registry), id, None)
        .expect("engine core assembles")
}

async fn create_chat(core: &EngineCore) {
    let client = mast_rpc::memory_client(core.rpc_service());
    client
        .call(
            mast_rpc::methods::MUTATE,
            serde_json::json!({
                "op": "createChat",
                "chatId": CHAT,
                "deviceId": core.device_id,
            }),
        )
        .await
        .expect("createChat");
    // Pre-title so the auto-titler never dispatches a harness request of its own.
    core.workspace
        .rename_chat(CHAT, "Pre-titled")
        .expect("rename chat");
}

/// Nothing is running, so a queued message is just a message: it goes out at
/// once, and the queue is empty again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_drains_immediately_when_the_agent_is_idle() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;

    let queued_id = core
        .doc_host
        .queue_message(CHAT, "first", Vec::new())
        .expect("queue message");

    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "first"),
        "the queued message to dispatch",
    )
    .await;
    wait_for(
        || user_message_id(&core, "first").as_deref() == Some(queued_id.as_str()),
        "the queue id to become the transcript message id",
    )
    .await;
    wait_for(|| queue_texts(&core).is_empty(), "the queue to empty").await;

    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// A turn-boundary agent cannot take a message mid-turn, so the queue holds it —
/// visible, editable — and sends it when the turn ends. This is the case the
/// composer's steering warning is about.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_holds_during_a_turn_and_flushes_in_order_at_its_end() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;

    // Start a turn and let it hang.
    core.doc_host
        .queue_message(CHAT, "opening", Vec::new())
        .expect("queue opening");
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "opening"),
        "the first turn to start",
    )
    .await;

    let second_id = core
        .doc_host
        .queue_message(CHAT, "second", Vec::new())
        .expect("queue second");
    let third_id = core
        .doc_host
        .queue_message(CHAT, "third", Vec::new())
        .expect("queue third");

    // Both must still be sitting there: the agent is busy and cannot be steered.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(queue_texts(&core), vec!["second", "third"]);
    assert!(!prompts.lock().unwrap().iter().any(|p| p == "second"));

    // Turn ends → the queue flushes, head first.
    let _ = harness.finish.send(());
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "second"),
        "the queue to flush at turn end",
    )
    .await;
    wait_for(
        || user_message_id(&core, "second").as_deref() == Some(second_id.as_str()),
        "the held queue id to become the next-turn message id",
    )
    .await;
    assert_eq!(
        queue_texts(&core),
        vec!["third"],
        "only the head goes: the next turn is now running"
    );

    let _ = harness.finish.send(());
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "third"),
        "the rest of the queue to flush",
    )
    .await;
    wait_for(
        || user_message_id(&core, "third").as_deref() == Some(third_id.as_str()),
        "the next held queue id to remain stable too",
    )
    .await;
    let order = prompts.lock().unwrap().clone();
    let sent: Vec<&String> = order
        .iter()
        .filter(|p| ["opening", "second", "third"].contains(&p.as_str()))
        .collect();
    assert_eq!(
        sent,
        vec!["opening", "second", "third"],
        "queued messages keep their order"
    );

    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// Quitting the host must neither release the queue through the interrupt's
/// Idle transition nor release it when the persisted document is reopened.
/// An explicit queue action remains the thaw gesture.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_restores_the_queue_frozen_until_an_explicit_send() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let (before_harness, before_prompts) = HeldHarness::new(SteeringMode::TurnBoundary);
    let before = assemble_at(&data_dir, before_harness.clone());
    create_chat(&before).await;

    before
        .doc_host
        .queue_message(CHAT, "opening", Vec::new())
        .expect("queue opening");
    before_harness.wait_for_prompt("opening").await;
    let queued_id = before
        .doc_host
        .queue_message(CHAT, "after restart", Vec::new())
        .expect("queue recovered message");
    assert_eq!(queue_texts(&before), vec!["after restart"]);

    before.shutdown().await;
    assert!(
        !before_prompts.lock().unwrap().iter().any(|prompt| prompt == "after restart"),
        "shutdown must not dispatch the queued row"
    );
    drop(before);

    let (after_harness, after_prompts) = HeldHarness::new(SteeringMode::TurnBoundary);
    let after = assemble_at(&data_dir, after_harness.clone());
    // Startup revives the interrupted opening turn. Wait for that dispatch so
    // the explicit send below never races it (a send that lost the race put
    // the row back and failed this test one run in eight).
    wait_for(
        || after_prompts.lock().unwrap().iter().any(|p| p == "opening"),
        "the interrupted opening turn to be revived",
    )
    .await;
    // Observe a drain reaching the paused decision, even if startup already ran.
    let handle = after.doc_host.open(CHAT).unwrap();
    let paused_drain = handle.test_paused_drain_observer();
    after.doc_host.drain_queue(&handle).await;
    assert!(paused_drain.has_changed().unwrap(), "drain reached the paused queue");
    assert!(
        !after_prompts.lock().unwrap().iter().any(|prompt| prompt == "after restart"),
        "startup must not dispatch the recovered queue row"
    );
    assert_eq!(queue_texts(&after), vec!["after restart"]);

    assert!(
        after
            .doc_host
            .send_queued_now(CHAT, &queued_id)
            .await
            .expect("explicit send succeeds")
    );
    after_harness.wait_for_prompt("after restart").await;

    after.shutdown().await;
}

/// Cancel is not a normal turn boundary: it freezes the visible queue instead
/// of immediately promoting its head into a new inference. The freeze survives
/// incidental queue edits and is lifted by an explicit send action.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_a_turn_freezes_the_queue_until_an_explicit_send() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;

    core.doc_host
        .queue_message(CHAT, "opening", Vec::new())
        .expect("queue opening");
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "opening"),
        "the first turn to start",
    )
    .await;

    for text in ["second", "third"] {
        core.doc_host
            .queue_message(CHAT, text, Vec::new())
            .expect("queue follow-up");
    }
    let second_id = core
        .doc_host
        .open(CHAT)
        .unwrap()
        .doc()
        .read_queue()
        .unwrap()[0]
        .id
        .clone();

    core.doc_host
        .queue_command(CHAT, SessionCommandPayload::Interrupt {})
        .expect("queue interrupt");
    wait_for(
        || !core.sessions.turn_in_flight(CHAT),
        "the interrupted turn to settle",
    )
    .await;

    core.doc_host
        .update_queued_message(CHAT, &second_id, "second edited")
        .await
        .expect("edit frozen row");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(queue_texts(&core), vec!["second edited", "third"]);
    assert!(
        !prompts.lock().unwrap().iter().any(|p| p == "second edited"),
        "Cancel must not turn a queued row into a new inference"
    );

    core.doc_host
        .send_queued_now(CHAT, &second_id)
        .await
        .expect("explicit queue send");
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "second edited"),
        "the explicitly selected row to start",
    )
    .await;
    assert_eq!(queue_texts(&core), vec!["third"]);

    let _ = harness.finish.send(());
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "third"),
        "normal draining to resume after the explicit send",
    )
    .await;
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// A `Steer` command asks for the running turn directly — a client that decided
/// for itself, and the path a question's follow-up prompt takes. It obeys the
/// same rule as a typed message: a turn-boundary agent's mailbox is not read
/// mid-turn, so the prompt is held rather than posted into it.
///
/// Posting it anyway is the 2026-08-13 report: on `cursor-agent` the follow-up
/// went into the mailbox, the turn ended interrupted, and the message sat in the
/// transcript looking sent with the agent never seeing it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steer_command_holds_for_an_agent_that_takes_no_mid_turn_prompt() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;

    core.doc_host
        .queue_message(CHAT, "opening", Vec::new())
        .expect("queue opening");
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "opening"),
        "the turn to start",
    )
    .await;

    core.doc_host
        .queue_command(
            CHAT,
            SessionCommandPayload::Steer {
                prompt: "and also this".into(),
                message_id: Some("m-steer".into()),
            },
        )
        .expect("queue steer command");
    wait_for(
        || queue_texts(&core) == vec!["and also this"],
        "the steer to be held in the queue",
    )
    .await;
    // Held means held: not shown as sent, and not with the agent.
    assert!(!user_messages(&core).iter().any(|m| m == "and also this"));
    assert!(!prompts.lock().unwrap().iter().any(|p| p == "and also this"));

    // And it goes on its own when the turn ends — nobody re-sends it.
    let _ = harness.finish.send(());
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "and also this"),
        "the held steer to flush at turn end",
    )
    .await;
    assert!(queue_texts(&core).is_empty());

    let _ = harness.finish.send(());
    core.shutdown().await;
}

fn auto_request(prompt: &str) -> RunRequest {
    serde_json::from_value(serde_json::json!({
        "prompt": prompt, "model": null, "reasoning": null, "cwd": "/tmp",
        "sandbox": "workspace-write", "resume": null
    })).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn automatic_commands_serialize_and_preserve_message_ids() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    let send = |command: &str, message: &str, prompt: &str| {
        core.doc_host.queue_command_with_transfers_and_id(CHAT, command,
            SessionCommandPayload::AutoMessage { request: auto_request(prompt), message_id: message.into(), instructions: None }, Vec::new())
    };
    send("auto-one", "message-one", "first").unwrap();
    send("auto-two", "message-two", "second").unwrap();
    send("auto-two", "message-two", "second").unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 1 && queue_texts(&core).len() == 1,
        "one automatic prompt to run and one to wait").await;
    let first = prompts.lock().unwrap()[0].clone();
    let second = if first == "first" { "second" } else { "first" };
    assert_eq!(queue_texts(&core), vec![second]);
    let _ = harness.finish.send(());
    wait_for(|| prompts.lock().unwrap().len() == 2, "the second automatic prompt").await;
    let expected = if first == "first" { [("first", "message-one"), ("second", "message-two")] }
        else { [("second", "message-two"), ("first", "message-one")] };
    for (prompt, id) in expected {
        assert_eq!(user_message_id(&core, prompt).as_deref(), Some(id));
        assert_eq!(user_messages(&core).iter().filter(|text| text.as_str() == prompt).count(), 1);
    }
    let _ = harness.finish.send(());
    core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn automatic_command_steers_a_working_chat() {
    let (core, harness, prompts) = setup(SteeringMode::StepBoundary).await;
    core.doc_host.queue_message(CHAT, "opening", Vec::new()).unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 1, "opening turn").await;
    core.doc_host.queue_command_with_transfers_and_id(CHAT, "auto-steer",
        SessionCommandPayload::AutoMessage { request: auto_request("follow up"), message_id: "auto-steer-message".into(), instructions: None }, Vec::new()).unwrap();
    wait_for(|| user_message_id(&core, "follow up").is_some(), "automatic steer").await;
    assert_eq!(user_message_id(&core, "follow up").as_deref(), Some("auto-steer-message"));
    assert!(queue_texts(&core).is_empty());
    let _ = harness.finish.send(());
    core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn automatic_command_rechecks_a_chat_that_started_after_enqueue() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    let handle = core.doc_host.open(CHAT).unwrap();
    let guard = handle.test_delivery_guard().await;
    core.doc_host.queue_command_with_transfers_and_id(CHAT, "auto-transition",
        SessionCommandPayload::AutoMessage { request: auto_request("follow up"), message_id: "auto-transition-message".into(), instructions: None }, Vec::new()).unwrap();
    let request: RunRequest = serde_json::from_value(serde_json::json!({
        "prompt": "opening", "model": null, "reasoning": null, "cwd": "/tmp",
        "sandbox": "workspace-write", "resume": null
    })).unwrap();
    core.sessions.dispatch(CHAT, HarnessId::Mock, request, Some("opening-message".into())).await.unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 1, "opening turn").await;
    drop(guard);
    wait_for(|| queue_texts(&core) == vec!["follow up"], "automatic prompt to wait").await;
    assert!(user_message_id(&core, "follow up").is_none());
    let _ = harness.finish.send(());
    wait_for(|| user_message_id(&core, "follow up").as_deref() == Some("auto-transition-message"), "automatic prompt to run").await;
    let _ = harness.finish.send(());
    core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn automatic_command_rejects_a_chat_waiting_for_input() {
    let (core, harness, _) = setup_asking(SteeringMode::StepBoundary).await;
    core.doc_host.queue_message(CHAT, "opening", Vec::new()).unwrap();
    wait_for(|| core.sessions.session_status(CHAT).is_some_and(|s|
        s.status == mast_proto::SessionStatus::AwaitingInput), "input request").await;
    core.doc_host.queue_command_with_transfers_and_id(CHAT, "auto-awaiting",
        SessionCommandPayload::AutoMessage { request: auto_request("follow up"), message_id: "auto-awaiting-message".into(), instructions: None }, Vec::new()).unwrap();
    wait_for(|| core.doc_host.open(CHAT).unwrap().doc().read_commands().unwrap().iter().any(|c|
        c.id == "auto-awaiting" && c.status == mast_doc::SessionCommandStatus::Rejected), "rejected automatic command").await;
    assert!(user_message_id(&core, "follow up").is_none());
    assert!(queue_texts(&core).is_empty());
    let _ = harness.finish.send(());
    core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steer_from_a_sender_delivers_its_queued_notes_first() {
    let (core, harness, prompts) = setup(SteeringMode::StepBoundary).await;
    core.doc_host.queue_message(CHAT, "opening", Vec::new()).unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 1, "opening turn").await;
    for (text, sender) in [("note a", "mgr"), ("other", "peer"), ("note b", "mgr")] {
        core.doc_host.queue_user_message(CHAT, None, text, Vec::new(), true, Some(sender.into()))
            .await.unwrap();
    }
    assert_eq!(queue_texts(&core), vec!["note a", "other", "note b"]);
    // The steer must be stamped later than the notes it takes along.
    tokio::time::sleep(Duration::from_millis(3)).await;
    core.doc_host.queue_command_from_sender(CHAT, "steer-fold",
        SessionCommandPayload::Steer { prompt: "now".into(), message_id: Some("steer-fold-message".into()) },
        Vec::new(), Some("mgr".into())).unwrap();
    wait_for(|| user_message_id(&core, "now").is_some(), "folded steer").await;
    expect_user_messages(&core, ["opening", "note a", "note b", "now"]).await;
    assert_eq!(queue_texts(&core), vec!["other"]);
    let _ = harness.finish.send(());
    core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steer_without_a_sender_leaves_queued_notes_alone() {
    let (core, harness, prompts) = setup(SteeringMode::StepBoundary).await;
    core.doc_host.queue_message(CHAT, "opening", Vec::new()).unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 1, "opening turn").await;
    core.doc_host.queue_user_message(CHAT, None, "note a", Vec::new(), true, Some("mgr".into()))
        .await.unwrap();
    core.doc_host.queue_command_with_transfers_and_id(CHAT, "steer-plain",
        SessionCommandPayload::Steer { prompt: "now".into(), message_id: Some("steer-plain-message".into()) },
        Vec::new()).unwrap();
    wait_for(|| user_message_id(&core, "now").is_some(), "plain steer").await;
    assert_eq!(queue_texts(&core), vec!["note a"]);
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// Remote sync can land a whole batch before the host gets a chance to drain.
/// Every steer is a user message, including those preceding a newer steer.
#[tokio::test]
async fn batched_remote_steers_preserve_every_message_in_order_exactly_once() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    core.doc_host
        .queue_message(CHAT, "opening", Vec::new())
        .unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 1, "opening turn").await;
    let handle = core.doc_host.open(CHAT).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let expected: Vec<_> = (0..20).map(|i| format!("remote message {i}")).collect();
    // No await: all entries are visible together, as with a remote document import.
    for (i, prompt) in expected.iter().enumerate() {
        handle
            .doc()
            .queue_command(&mast_doc::SessionCommandEntry {
                id: format!("remote-command-{i}"),
                payload: SessionCommandPayload::Steer {
                    prompt: prompt.clone(),
                    message_id: Some(format!("remote-message-{i}")),
                },
                issued_by: "remote-device".into(),
                issued_at: now + i as i64,
                based_on: None,
                expires_at: None,
                status: mast_doc::SessionCommandStatus::Pending,
                resolution: None,
                source_chat_id: None,
            })
            .unwrap();
    }
    core.doc_host.drain_commands(&handle).await;
    assert_eq!(queue_texts(&core), expected);
    // Repeated drains must not enqueue the same command again.
    core.doc_host.drain_commands(&handle).await;
    assert_eq!(queue_texts(&core), expected);
    assert!(
        handle
            .doc()
            .read_commands()
            .unwrap()
            .iter()
            .all(|c| c.status == mast_doc::SessionCommandStatus::Applied)
    );
    for (i, prompt) in expected.iter().enumerate() {
        harness.finish.send(()).unwrap();
        wait_for(
            || prompts.lock().unwrap().len() == i + 2,
            "next queued turn",
        )
        .await;
        assert_eq!(prompts.lock().unwrap()[i + 1], *prompt);
    }
    let mut all = vec!["opening".to_owned()];
    all.extend(expected);
    assert_eq!(*prompts.lock().unwrap(), all);
    assert_eq!(user_messages(&core), all);
    assert!(queue_texts(&core).is_empty());
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// Even agents that support mid-turn input deliver queue rows one turn at a time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_text_waits_for_a_steerable_turn_even_with_legacy_policy() {
    let (core, harness, prompts) = setup(SteeringMode::StepBoundary).await;
    core.doc_host
        .queue_message(CHAT, "opening", Vec::new())
        .unwrap();
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "opening"),
        "first turn",
    )
    .await;

    // Omitted and explicitly false policies from old clients must both wait.
    core.doc_host
        .queue_message(CHAT, "first queued", Vec::new())
        .unwrap();
    core.doc_host
        .queue_message_with_behavior(CHAT, "second queued", Vec::new(), false)
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(queue_texts(&core), vec!["first queued", "second queued"]);
    assert_eq!(user_messages(&core), vec!["opening"]);

    harness.finish.send(()).unwrap();
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "first queued"),
        "first queued turn",
    )
    .await;
    assert_eq!(queue_texts(&core), vec!["second queued"]);
    assert!(!user_messages(&core).iter().any(|m| m == "second queued"));
    harness.finish.send(()).unwrap();
    wait_for(
        || user_messages(&core).iter().any(|m| m == "second queued"),
        "second queued turn",
    )
    .await;
    assert!(queue_texts(&core).is_empty());
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// The legacy explicit-steer RPC remains compatible with older clients;
/// current clients offer only Send now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_policy_keeps_a_steerable_message_visible_until_steer_now() {
    let (core, harness, prompts) = setup(SteeringMode::StepBoundary).await;
    let client = mast_rpc::memory_client(core.rpc_service());

    core.doc_host
        .queue_message(CHAT, "opening", Vec::new())
        .expect("queue opening");
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "opening"),
        "the first turn to start",
    )
    .await;

    let reply = client
        .call(
            mast_rpc::methods::QUEUE_MESSAGE,
            serde_json::json!({
                "chatId": CHAT,
                "text": "hold this",
                "holdForTurnEnd": true,
            }),
        )
        .await
        .expect("queue held message");
    let id = reply["id"].as_str().expect("queue id").to_string();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(queue_texts(&core), vec!["hold this"]);
    assert!(!user_messages(&core).iter().any(|m| m == "hold this"));

    let reply = client
        .call(
            mast_rpc::methods::STEER_QUEUED_MESSAGE_NOW,
            serde_json::json!({ "chatId": CHAT, "id": id }),
        )
        .await
        .expect("steer now");
    assert_eq!(reply["sent"], true);
    wait_for(
        || user_messages(&core).iter().any(|m| m == "hold this"),
        "the held message to steer",
    )
    .await;
    assert!(queue_texts(&core).is_empty());

    let _ = harness.finish.send(());
    core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steer_now_leaves_the_row_when_the_agent_cannot_steer_mid_turn() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;

    core.doc_host
        .queue_message(CHAT, "opening", Vec::new())
        .expect("queue opening");
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "opening"),
        "the first turn to start",
    )
    .await;
    let id = core
        .doc_host
        .queue_message(CHAT, "still queued", Vec::new())
        .expect("queue held message");

    assert!(core.doc_host.steer_queued_now(CHAT, &id).await.is_err());
    assert_eq!(queue_texts(&core), vec!["still queued"]);

    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// A provider's queue action remains `Steer` even if the active turn finishes
/// before the click lands. With nothing left to interrupt, the selected row
/// becomes the next turn and unpauses normal queue draining.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steer_now_starts_the_next_turn_when_the_previous_turn_is_already_idle() {
    let (core, harness, prompts) = setup(SteeringMode::StepBoundary).await;

    core.doc_host
        .queue_message(CHAT, "opening", Vec::new())
        .expect("queue opening");
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "opening"),
        "the first turn to start",
    )
    .await;

    let client = mast_rpc::memory_client(core.rpc_service());
    let reply = client
        .call(
            mast_rpc::methods::QUEUE_MESSAGE,
            serde_json::json!({
                "chatId": CHAT,
                "text": "after cancel",
                "holdForTurnEnd": true,
            }),
        )
        .await
        .expect("queue held message");
    let id = reply["id"].as_str().expect("queue id").to_string();

    core.doc_host
        .queue_command(CHAT, SessionCommandPayload::Interrupt {})
        .expect("queue interrupt");
    wait_for(
        || !core.sessions.turn_in_flight(CHAT),
        "the interrupted turn to settle",
    )
    .await;
    assert_eq!(queue_texts(&core), vec!["after cancel"]);

    assert!(
        core.doc_host
            .steer_queued_now(CHAT, &id)
            .await
            .expect("non-interrupting queue promotion")
    );
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "after cancel"),
        "the selected row to start the next turn",
    )
    .await;
    assert_eq!(
        user_message_id(&core, "after cancel").as_deref(),
        Some(id.as_str()),
        "promoting an idle queued row preserves its transcript identity"
    );
    assert!(queue_texts(&core).is_empty());

    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// Attachments never steer: the steer path carries a prompt and nothing else,
/// so a message with files waits for a turn that can inline them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_with_attachments_holds_even_for_a_steerable_agent() {
    let (core, harness, prompts) = setup(SteeringMode::StepBoundary).await;

    core.doc_host
        .queue_message(CHAT, "opening", Vec::new())
        .expect("queue opening");
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "opening"),
        "the first turn to start",
    )
    .await;

    core.doc_host
        .queue_message(CHAT, "with a file", vec!["att-1".into()])
        .expect("queue attachment message");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        queue_texts(&core),
        vec!["with a file"],
        "a message carrying files must not be steered"
    );
    assert!(
        user_messages(&core)
            .iter()
            .all(|message| !message.contains("with a file")),
        "a held attachment row must not appear in the transcript before dispatch"
    );

    let _ = harness.finish.send(());
    wait_for(
        || {
            prompts.lock().unwrap().iter().any(|p| {
                p == "with a file\n\nAttached images (local files — open them to view):\n- att-1"
            })
        },
        "the held message to flush at turn end",
    )
    .await;
    assert!(
        user_messages(&core)
            .iter()
            .any(|message| message.contains("Attached images (local files")),
        "the transport trailer is materialized only when the queued row dispatches"
    );

    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// "Send now" interrupts the running turn and sends that one message, leaving
/// the rest queued. The UI selects this action for providers that cannot steer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_now_interrupts_the_running_turn() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;

    core.doc_host
        .queue_message(CHAT, "opening", Vec::new())
        .expect("queue opening");
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "opening"),
        "the first turn to start",
    )
    .await;

    let first = core
        .doc_host
        .queue_message(CHAT, "urgent", Vec::new())
        .expect("queue urgent");
    core.doc_host
        .queue_message(CHAT, "later", Vec::new())
        .expect("queue later");

    assert!(
        core.doc_host
            .send_queued_now(CHAT, &first)
            .await
            .expect("send now"),
        "send now takes the row"
    );
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "urgent"),
        "the urgent message to reach the agent",
    )
    .await;
    assert_eq!(
        queue_texts(&core),
        vec!["later"],
        "the rest of the queue is untouched"
    );

    // A row someone else already took is not an error, just `false`.
    assert!(
        !core
            .doc_host
            .send_queued_now(CHAT, &first)
            .await
            .expect("second send now")
    );

    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// Editing a queued message to nothing is the delete gesture.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editing_a_queued_message_to_empty_removes_it() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;

    core.doc_host
        .queue_message(CHAT, "opening", Vec::new())
        .expect("queue opening");
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "opening"),
        "the first turn to start",
    )
    .await;

    let id = core
        .doc_host
        .queue_message(CHAT, "typo", Vec::new())
        .expect("queue typo");
    assert!(
        core.doc_host
            .update_queued_message(CHAT, &id, "fixed")
            .await
            .expect("edit")
    );
    assert_eq!(queue_texts(&core), vec!["fixed"]);

    assert!(
        core.doc_host
            .update_queued_message(CHAT, &id, "   ")
            .await
            .expect("empty edit")
    );
    assert!(
        queue_texts(&core).is_empty(),
        "emptying a queued message deletes it"
    );

    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// A positive removal acknowledgement is stronger than a local CRDT delete:
/// the host has serialized it against automatic drain, so ending the current
/// turn cannot materialize the cancelled row in the transcript afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acknowledged_removal_cannot_materialize_after_turn_end() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;

    core.doc_host
        .queue_message(CHAT, "opening", Vec::new())
        .expect("queue opening");
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "opening"),
        "the first turn to start",
    )
    .await;

    let id = core
        .doc_host
        .queue_message(CHAT, "cancelled", Vec::new())
        .expect("queue cancelled row");
    assert!(
        core.doc_host
            .remove_queued_message(CHAT, &id)
            .await
            .expect("host removal acknowledgement")
    );

    let _ = harness.finish.send(());
    let handle = core.doc_host.open(CHAT).expect("open chat doc");
    core.doc_host.drain_queue(&handle).await;

    assert!(queue_texts(&core).is_empty());
    assert!(
        !prompts.lock().unwrap().iter().any(|p| p == "cancelled"),
        "an acknowledged removal must never reach the harness"
    );
    assert!(
        !user_messages(&core).iter().any(|p| p == "cancelled"),
        "an acknowledged removal must never reach the transcript"
    );

    core.shutdown().await;
}

/// Reordering, over the RPC surface the UIs actually call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_rpc_reorders_and_streams() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    let client = mast_rpc::memory_client(core.rpc_service());

    core.doc_host
        .queue_message(CHAT, "opening", Vec::new())
        .expect("queue opening");
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "opening"),
        "the first turn to start",
    )
    .await;

    let mut rx = client
        .subscribe(
            mast_rpc::methods::WATCH_QUEUE,
            serde_json::json!({ "chatId": CHAT }),
        )
        .await
        .expect("WatchQueue");
    let first = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("first queue frame")
        .expect("stream open");
    assert_eq!(
        first["items"].as_array().map(Vec::len),
        Some(0),
        "the stream opens with the current queue"
    );

    for text in ["a", "b", "c"] {
        client
            .call(
                mast_rpc::methods::QUEUE_MESSAGE,
                serde_json::json!({ "chatId": CHAT, "text": text }),
            )
            .await
            .expect("QueueMessage");
    }
    assert_eq!(queue_texts(&core), vec!["a", "b", "c"]);

    let last_id = core
        .doc_host
        .open(CHAT)
        .unwrap()
        .doc()
        .read_queue()
        .unwrap()
        .last()
        .unwrap()
        .id
        .clone();
    client
        .call(
            mast_rpc::methods::MOVE_QUEUED_MESSAGE,
            serde_json::json!({ "chatId": CHAT, "id": last_id, "toIndex": 0 }),
        )
        .await
        .expect("MoveQueuedMessage");
    assert_eq!(queue_texts(&core), vec!["c", "a", "b"]);

    client
        .call(
            mast_rpc::methods::REMOVE_QUEUED_MESSAGE,
            serde_json::json!({ "chatId": CHAT, "id": last_id }),
        )
        .await
        .expect("RemoveQueuedMessage");
    assert_eq!(queue_texts(&core), vec!["a", "b"]);

    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// Even a malformed or version-skewed UI must not make a non-host engine take
/// a shared queue row and start the chat on the wrong machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_queue_delivery_is_rejected_off_host_without_taking_the_row() {
    let (core, harness, _prompts) = setup(SteeringMode::StepBoundary).await;
    core.workspace
        .set_chat_host(CHAT, "device-remote")
        .expect("move chat host");
    let id = core
        .doc_host
        .queue_message_with_behavior(CHAT, "remote-only", Vec::new(), true)
        .expect("queue held row");

    let send_error = core
        .doc_host
        .send_queued_now(CHAT, &id)
        .await
        .expect_err("non-host send-now must fail");
    assert!(send_error.to_string().contains("does not host chat"));
    assert_eq!(queue_texts(&core), vec!["remote-only"]);

    let steer_error = core
        .doc_host
        .steer_queued_now(CHAT, &id)
        .await
        .expect_err("non-host steer-now must fail");
    assert!(steer_error.to_string().contains("does not host chat"));

    let remove_error = core
        .doc_host
        .remove_queued_message(CHAT, &id)
        .await
        .expect_err("non-host removal must fail");
    assert!(remove_error.to_string().contains("does not host chat"));
    assert_eq!(queue_texts(&core), vec!["remote-only"]);

    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// The regression the review caught: `drain_queue` runs from both the
/// doc-change task and the turn-end status watcher, and there is nothing about
/// those two callers that keeps them apart. Driven concurrently against an idle
/// agent, an unserialized drain has both take a different head across the
/// `dispatch` await and both send — the queue empties in one go, which is the
/// "looks sent" failure the whole feature exists to prevent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_drains_release_one_message() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    let handle = core.doc_host.open(CHAT).expect("open chat");

    for text in ["first", "second", "third"] {
        core.doc_host
            .queue_message(CHAT, text, Vec::new())
            .expect("queue");
    }

    tokio::join!(
        core.doc_host.drain_queue(&handle),
        core.doc_host.drain_queue(&handle),
        core.doc_host.drain_queue(&handle),
    );

    wait_for(
        || !prompts.lock().unwrap().is_empty(),
        "the released message to reach the agent",
    )
    .await;
    // Long enough for a second escapee to show up if the drains interleaved.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        queue_texts(&core),
        vec!["second", "third"],
        "one drain released the head; the others found a busy agent"
    );
    assert_eq!(
        prompts.lock().unwrap().clone(),
        vec!["first".to_string()],
        "the agent was handed exactly one prompt"
    );

    let _ = harness.finish.send(());
    core.shutdown().await;
}

#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn append_during_drain_delivers_each_message_once() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    core.doc_host.queue_message(CHAT, "opening", Vec::new()).unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 1, "opening turn").await;
    core.doc_host.queue_message(CHAT, "first", Vec::new()).unwrap();
    let handle = core.doc_host.open(CHAT).unwrap();
    let guard = handle.test_queue_drain_guard().await;
    harness.finish.send(()).unwrap();
    wait_for(|| !core.sessions.turn_in_flight(CHAT), "opening turn to finish").await;
    let host = core.doc_host.clone();
    let drain_handle = handle.clone();
    let (drain_started, drain_waiting) = tokio::sync::oneshot::channel();
    let drain = tokio::spawn(async move {
        let drain = host.drain_queue(&drain_handle);
        tokio::pin!(drain);
        assert!(futures::poll!(drain.as_mut()).is_pending());
        drain_started.send(()).unwrap();
        drain.await;
    });
    drain_waiting.await.unwrap();
    let host = core.doc_host.clone();
    let (append_started, append_waiting) = tokio::sync::oneshot::channel();
    let append = tokio::spawn(async move {
        let append = host.queue_message_with_id(CHAT, "second-id", "second", Vec::new(), true);
        tokio::pin!(append);
        assert!(futures::poll!(append.as_mut()).is_pending());
        append_started.send(()).unwrap();
        append.await.unwrap();
    });
    append_waiting.await.unwrap();
    drop(guard);
    drain.await.unwrap();
    append.await.unwrap();
    assert_eq!(queue_texts(&core), vec!["second"]);
    wait_for(|| prompts.lock().unwrap().len() == 2, "first queued turn").await;
    harness.finish.send(()).unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 3, "second queued turn").await;
    assert_eq!(*prompts.lock().unwrap(), vec!["opening", "first", "second"]);
    assert!(queue_texts(&core).is_empty());
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// An agent parked on a question still owns the turn. The composer queues on
/// that state, so the drain has to hold there too — reading `AwaitingInput` as
/// idle sends the follow-up as a fresh turn and abandons the question.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_holds_while_the_agent_waits_on_a_question() {
    let (core, harness, prompts) = setup_asking(SteeringMode::TurnBoundary).await;

    core.doc_host
        .queue_message(CHAT, "opening", Vec::new())
        .expect("queue opening");
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "opening"),
        "the first turn to start",
    )
    .await;
    wait_for(
        || {
            core.sessions
                .session_status(CHAT)
                .is_some_and(|s| s.status == mast_proto::SessionStatus::AwaitingInput)
        },
        "the agent to park on its question",
    )
    .await;

    core.doc_host
        .queue_message(CHAT, "follow-up", Vec::new())
        .expect("queue follow-up");
    tokio::time::sleep(Duration::from_millis(150)).await;

    assert_eq!(
        queue_texts(&core),
        vec!["follow-up"],
        "the follow-up waits for the question to be answered"
    );
    assert!(
        !prompts.lock().unwrap().iter().any(|p| p == "follow-up"),
        "no fresh turn started under the parked question"
    );

    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// Core regression: once BeginEdit wins the same lock as the drain, ending the
/// current turn cannot promote the row until the lease is explicitly resolved.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_acquired_edit_blocks_turn_end_and_commit_sends_the_new_text() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    core.doc_host
        .queue_message(CHAT, "opening", Vec::new())
        .expect("queue opening");
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "opening"),
        "opening turn",
    )
    .await;
    let id = core
        .doc_host
        .queue_message(CHAT, "old text", Vec::new())
        .expect("queue editable row");

    let BeginQueueEditOutcome::Acquired {
        lease_id,
        base_text_hash,
        ..
    } = core
        .doc_host
        .begin_queued_message_edit(CHAT, &id, "phone", "view-1")
        .await
        .expect("begin edit")
    else {
        panic!("edit must be acquired");
    };
    let _ = harness.finish.send(());
    wait_for(
        || !core.sessions.turn_in_flight(CHAT),
        "opening turn to end",
    )
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(queue_texts(&core), vec!["old text"]);
    assert!(!prompts.lock().unwrap().iter().any(|p| p == "old text"));
    assert!(core.doc_host.send_queued_now(CHAT, &id).await.is_err());

    assert!(matches!(
        core.doc_host
            .finish_queued_message_edit(
                CHAT,
                &id,
                &lease_id,
                FinishQueueEditAction::Commit,
                Some("new text"),
                Some(&base_text_hash),
            )
            .await
            .expect("finish edit"),
        FinishQueueEditOutcome::Committed
    ));
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "new text"),
        "edited row to dispatch",
    )
    .await;
    assert!(!prompts.lock().unwrap().iter().any(|p| p == "old text"));

    let _ = harness.finish.send(());
    core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_one_editor_wins_and_an_expired_edit_requires_review() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    core.doc_host
        .queue_message(CHAT, "opening", Vec::new())
        .expect("queue opening");
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "opening"),
        "opening turn",
    )
    .await;
    let id = core
        .doc_host
        .queue_message(CHAT, "review me", Vec::new())
        .expect("queue row");

    let (a, b) = tokio::join!(
        core.doc_host
            .begin_queued_message_edit(CHAT, &id, "a", "view-a"),
        core.doc_host
            .begin_queued_message_edit(CHAT, &id, "b", "view-b"),
    );
    let outcomes = [a.unwrap(), b.unwrap()];
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(outcome, BeginQueueEditOutcome::Acquired { .. }))
            .count(),
        1
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(outcome, BeginQueueEditOutcome::Locked { .. }))
            .count(),
        1
    );

    // Force the persisted deadline into the past; turn-end must convert it to
    // ReviewRequired, never treat expiry as permission to send.
    let row = core
        .doc_host
        .open(CHAT)
        .unwrap()
        .doc()
        .read_queue()
        .unwrap()[0]
        .clone();
    let QueueDeliveryGate::Editing {
        lease_id,
        owner_device_id,
        base_text_hash,
        ..
    } = row.delivery_gate.unwrap()
    else {
        panic!("editing gate expected");
    };
    core.doc_host
        .open(CHAT)
        .unwrap()
        .doc()
        .set_queued_delivery_gate(
            &id,
            Some(&QueueDeliveryGate::Editing {
                lease_id,
                owner_device_id,
                owner_instance_id: "expired".into(),
                acquired_at_ms: 0,
                expires_at_ms: 0,
                base_text_hash,
            }),
        )
        .unwrap();
    let _ = harness.finish.send(());
    wait_for(
        || {
            core.doc_host
                .open(CHAT)
                .unwrap()
                .doc()
                .read_queue()
                .unwrap()
                .first()
                .is_some_and(|row| {
                    matches!(
                        row.delivery_gate,
                        Some(QueueDeliveryGate::ReviewRequired { .. })
                    )
                })
        },
        "expired edit to require review",
    )
    .await;
    assert!(!prompts.lock().unwrap().iter().any(|p| p == "review me"));

    core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protected_edit_rpc_round_trips_its_camel_case_protocol() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    core.doc_host
        .queue_message(CHAT, "opening", Vec::new())
        .expect("queue opening");
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "opening"),
        "opening turn",
    )
    .await;
    let id = core
        .doc_host
        .queue_message(CHAT, "rpc edit", Vec::new())
        .expect("queue row");
    let client = mast_rpc::memory_client(core.rpc_service());
    let begin = client
        .call(
            mast_rpc::methods::BEGIN_QUEUED_MESSAGE_EDIT,
            serde_json::json!({
                "chatId": CHAT,
                "id": id,
                "editorDeviceId": "phone",
                "editorInstanceId": "view-1",
            }),
        )
        .await
        .expect("begin edit rpc");
    assert_eq!(begin["outcome"], "acquired");
    assert!(begin["baseTextHash"].as_str().is_some());

    let finish = client
        .call(
            mast_rpc::methods::FINISH_QUEUED_MESSAGE_EDIT,
            serde_json::json!({
                "chatId": CHAT,
                "id": id,
                "leaseId": begin["leaseId"],
                "action": "commit",
                "text": "rpc revised",
                "expectedTextHash": begin["baseTextHash"],
            }),
        )
        .await
        .expect("finish edit rpc");
    assert_eq!(finish["outcome"], "committed");
    // The current turn is still live, so the revised row remains queued.
    assert_eq!(queue_texts(&core), vec!["rpc revised"]);

    let _ = harness.finish.send(());
    core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn composer_edit_commits_attachments_in_place_and_cancel_preserves_them() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    core.doc_host
        .queue_message(CHAT, "opening", Vec::new())
        .unwrap();
    wait_for(
        || prompts.lock().unwrap().iter().any(|p| p == "opening"),
        "opening turn",
    )
    .await;
    core.doc_host
        .queue_message(CHAT, "before", Vec::new())
        .unwrap();
    let id = core
        .doc_host
        .queue_message(CHAT, "original", vec!["old.png".into()])
        .unwrap();
    core.doc_host
        .queue_message(CHAT, "after", Vec::new())
        .unwrap();
    let BeginQueueEditOutcome::Acquired {
        lease_id,
        base_text_hash,
        attachments,
        ..
    } = core
        .doc_host
        .begin_queued_message_edit(CHAT, &id, "desktop", "composer")
        .await
        .unwrap()
    else {
        panic!("edit must be acquired");
    };
    assert_eq!(attachments, vec!["old.png"]);
    let paths = vec!["new.png".to_string()];
    assert!(matches!(
        core.doc_host
            .finish_queued_message_edit_with_attachments(
                CHAT,
                &id,
                &lease_id,
                FinishQueueEditAction::Commit,
                Some("revised"),
                Some(&base_text_hash),
                Some(&paths),
            )
            .await
            .unwrap(),
        FinishQueueEditOutcome::Committed
    ));
    assert_eq!(queue_texts(&core), vec!["before", "revised", "after"]);
    let BeginQueueEditOutcome::Acquired {
        lease_id,
        attachments,
        ..
    } = core
        .doc_host
        .begin_queued_message_edit(CHAT, &id, "desktop", "composer")
        .await
        .unwrap()
    else {
        panic!("second edit must be acquired");
    };
    assert_eq!(attachments, paths);
    assert!(matches!(
        core.doc_host
            .finish_queued_message_edit_with_attachments(
                CHAT,
                &id,
                &lease_id,
                FinishQueueEditAction::Cancel,
                None,
                None,
                Some(&[]),
            )
            .await
            .unwrap(),
        FinishQueueEditOutcome::Cancelled
    ));
    let BeginQueueEditOutcome::Acquired { attachments, .. } = core
        .doc_host
        .begin_queued_message_edit(CHAT, &id, "desktop", "composer")
        .await
        .unwrap()
    else {
        panic!("cancel must release the lease");
    };
    assert_eq!(attachments, paths);
    assert_eq!(queue_texts(&core), vec!["before", "revised", "after"]);
    let _ = harness.finish.send(());
    core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_queue_dispatch_stays_paused_until_explicit_retry() {
    let tmp = tempfile::tempdir().unwrap();
    let (harness, prompts) = HeldHarness::new(SteeringMode::TurnBoundary);
    let core = assemble_at(tmp.path(), harness.clone());
    let handle = core.doc_host.open(CHAT).unwrap();
    let id = core
        .doc_host
        .queue_message(CHAT, "recover me", Vec::new())
        .unwrap();
    core.doc_host.drain_queue(&handle).await;
    assert!(
        handle.doc().delivery_claims().unwrap().is_empty(),
        "a failed send puts the row back and settles its delivery claim"
    );
    let version = handle.doc().doc().oplog_vv();
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(handle.doc().doc().oplog_vv(), version);
    assert_eq!(queue_texts(&core), vec!["recover me"]);
    assert!(prompts.lock().unwrap().is_empty());
    create_chat(&core).await;
    core.doc_host.drain_queue(&handle).await;
    assert_eq!(queue_texts(&core), vec!["recover me"]);
    assert!(core.doc_host.send_queued_now(CHAT, &id).await.unwrap());
    wait_for(|| prompts.lock().unwrap().len() == 1, "explicit recovery").await;
    assert_eq!(user_message_id(&core, "recover me"), Some(id));
    let _ = harness.finish.send(());
    core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_turn_uses_current_config_at_turn_end_and_send_now() {
    for send_now in [false, true] {
        let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
        let mut config = mast_proto::ChatConfig { approval_rules: false,
            harness: HarnessId::Mock,
            model: Some("old-model".into()),
            reasoning: Some(ReasoningLevel::Medium),
            model_options: Default::default(),
            sandbox: mast_proto::SandboxLevel::WorkspaceWrite,
            auto_approve: false,
        };
        core.workspace.set_chat_config(CHAT, &config).unwrap();
        core.doc_host
            .queue_message(CHAT, "opening", Vec::new())
            .unwrap();
        wait_for(|| prompts.lock().unwrap().len() == 1, "first turn").await;
        config.model = Some("new-model".into());
        config.reasoning = None;
        config
            .model_options
            .insert("contextWindow".into(), serde_json::json!("1m"));
        core.workspace.set_chat_config(CHAT, &config).unwrap();
        let id = core
            .doc_host
            .queue_message(CHAT, "follow-up", Vec::new())
            .unwrap();
        if send_now {
            assert!(core.doc_host.send_queued_now(CHAT, &id).await.unwrap());
        } else {
            let _ = harness.finish.send(());
        }
        wait_for(|| prompts.lock().unwrap().len() == 2, "queued turn").await;
        {
            let requests = harness.requests.lock().unwrap();
            assert_eq!(requests[0].model.as_deref(), Some("old-model"));
            assert_eq!(requests[1].model, config.model);
            assert_eq!(requests[1].reasoning, config.reasoning);
            assert_eq!(requests[1].model_options, config.model_options);
        }
        let _ = harness.finish.send(());
        core.shutdown().await;
    }
}

/// Normal queued turns each publish a completion; Send now's interrupted
/// predecessor does not. The replacement's own completion must still arrive.
/// The per-chat approval mode (`config.autoApprove`, the composer's Ask/Auto
/// chip) is read at each turn: a mid-chat `setChatAutoApprove` applies to the
/// NEXT queued turn instead of the previous run's carried value.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_turn_uses_the_chats_current_approval_mode() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    let client = mast_rpc::memory_client(core.rpc_service());
    let config = mast_proto::ChatConfig { approval_rules: false,
        harness: HarnessId::Mock,
        model: None,
        reasoning: None,
        model_options: Default::default(),
        sandbox: mast_proto::SandboxLevel::WorkspaceWrite,
        auto_approve: false,
    };
    core.workspace.set_chat_config(CHAT, &config).unwrap();
    core.doc_host
        .queue_message(CHAT, "opening", Vec::new())
        .unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 1, "first turn").await;

    let set_mode = |auto_approve: bool| {
        client.call(
            mast_rpc::methods::MUTATE,
            serde_json::json!({ "op": "setChatAutoApprove", "chatId": CHAT, "autoApprove": auto_approve }),
        )
    };
    set_mode(true).await.expect("setChatAutoApprove true");
    core.doc_host
        .queue_message(CHAT, "yolo turn", Vec::new())
        .unwrap();
    let _ = harness.finish.send(());
    wait_for(|| prompts.lock().unwrap().len() == 2, "auto-approve turn").await;

    set_mode(false).await.expect("setChatAutoApprove false");
    core.doc_host
        .queue_message(CHAT, "ask turn", Vec::new())
        .unwrap();
    let _ = harness.finish.send(());
    wait_for(|| prompts.lock().unwrap().len() == 3, "ask turn").await;
    {
        let requests = harness.requests.lock().unwrap();
        let modes: Vec<bool> = requests.iter().map(|r| r.auto_approve).collect();
        assert_eq!(modes, vec![false, true, false]);
    }
    let _ = harness.finish.send(());
    core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_completion_markers_distinguish_normal_turns_from_interrupts() {
    for send_now in [false, true] {
        let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
        core.doc_host
            .queue_message(CHAT, "opening", Vec::new())
            .unwrap();
        wait_for(|| prompts.lock().unwrap().len() == 1, "opening turn").await;
        let id = core
            .doc_host
            .queue_message(CHAT, "follow-up", Vec::new())
            .unwrap();
        let completion = || {
            core.sessions
                .session_status(CHAT)
                .and_then(|s| s.last_completed_turn)
        };
        assert_eq!(completion(), None);
        if send_now {
            assert!(core.doc_host.send_queued_now(CHAT, &id).await.unwrap());
        } else {
            harness.finish.send(()).unwrap();
        }
        wait_for(|| prompts.lock().unwrap().len() == 2, "follow-up turn").await;
        let first_completion = completion();
        assert_eq!(
            first_completion.is_some(),
            !send_now,
            "only a naturally completed predecessor should notify"
        );
        harness.finish.send(()).unwrap();
        wait_for(
            || completion().is_some() && completion() != first_completion,
            "follow-up completion marker",
        )
        .await;
        core.shutdown().await;
    }
}

// ---------------------------------------------------------------------------
// A hard crash between taking a queued row and writing it to the transcript
// ---------------------------------------------------------------------------

/// Make the delivery paths walk away right after taking a row, leaving what a
/// killed process would have left: the row gone, a durable delivery claim, and
/// nothing in the transcript. This is a simulation: the engine is then shut
/// down gracefully, so these tests show the claim is part of what a snapshot
/// keeps and that recovery works from it, not that a SIGKILL flushed it. The
/// claim and the row removal are one Loro commit, so whichever persistence
/// path (snapshot or the outbox replay on open) brings it back, they come back
/// together.
fn crash_after_take(core: &EngineCore, armed: bool) {
    #[allow(clippy::type_complexity)] // inline type kept as is; an alias only adds churn
    let hook: Option<Arc<dyn Fn(&str, &str) -> bool + Send + Sync>> = armed.then(|| {
        Arc::new(|event: &str, chat: &str| event == "queued_delivery_crash_after_take" && chat == CHAT)
            as Arc<dyn Fn(&str, &str) -> bool + Send + Sync>
    });
    core.sessions.agent_tokens().manager_status().set_test_hook(hook);
}

fn recovery_notices(core: &EngineCore) -> usize {
    core.doc_host
        .open(CHAT)
        .unwrap()
        .doc()
        .read_entries()
        .unwrap()
        .iter()
        .filter(|entry| {
            entry.parts.iter().any(|part| {
                matches!(part, MessagePart::Text { text, .. } if text.contains("queued message was interrupted while sending"))
            })
        })
        .count()
}

/// Restart on the same data and check the interrupted row came back once,
/// behind review, without reaching the agent; then review it and send it.
async fn restart_and_review_interrupted_row(data_dir: &std::path::Path, id: &str, text: &str) {
    let (harness, prompts) = HeldHarness::new(SteeringMode::TurnBoundary);
    let after = assemble_at(data_dir, harness.clone());
    let handle = after.doc_host.open(CHAT).unwrap();
    // Duplicate recovery passes must not duplicate the row or the notice.
    for _ in 0..3 {
        after.doc_host.drain_queue(&handle).await;
    }
    let rows = handle.doc().read_queue().unwrap();
    assert_eq!(rows.len(), 1, "the interrupted row comes back exactly once: {rows:?}");
    assert_eq!((rows[0].id.as_str(), rows[0].text.as_str()), (id, text));
    assert!(
        matches!(rows[0].delivery_gate, Some(QueueDeliveryGate::ReviewRequired { .. })),
        "the row waits for review, it is not resent on its own"
    );
    assert!(handle.doc().delivery_claims().unwrap().is_empty());
    assert_eq!(recovery_notices(&after), 1, "the recovery is visible in the transcript");
    assert!(!prompts.lock().unwrap().iter().any(|p| p == text));
    assert!(!user_messages(&after).iter().any(|m| m == text));

    let BeginQueueEditOutcome::Acquired { lease_id, .. } = after
        .doc_host
        .begin_queued_message_edit(CHAT, id, "device", "client")
        .await
        .expect("begin review")
    else {
        panic!("the recovered row could not be reviewed");
    };
    assert!(matches!(
        after
            .doc_host
            .finish_queued_message_edit(CHAT, id, &lease_id, FinishQueueEditAction::ReleaseUnchanged, None, None)
            .await
            .unwrap(),
        FinishQueueEditOutcome::Released
    ));
    // After a restart the queue is frozen until an explicit send. The restart
    // may also be reviving the interrupted opening turn, so a send can lose
    // that race and put the row back; the user simply sends again.
    let mut attempts = Vec::new();
    for _ in 0..50 {
        if prompts.lock().unwrap().iter().any(|p| p == text) {
            break;
        }
        attempts.push(format!("{:?}", after.doc_host.send_queued_now(CHAT, id).await));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        prompts.lock().unwrap().iter().any(|p| p == text),
        "the reviewed row never reached the agent; sends: {attempts:?}"
    );
    assert_eq!(user_messages(&after).iter().filter(|m| m.as_str() == text).count(), 1);
    assert!(handle.doc().delivery_claims().unwrap().is_empty());
    let _ = harness.finish.send(());
    after.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_row_taken_at_turn_end_survives_a_hard_crash_before_dispatch() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let (harness, prompts) = HeldHarness::new(SteeringMode::TurnBoundary);
    let before = assemble_at(&data_dir, harness.clone());
    create_chat(&before).await;
    before.doc_host.queue_message(CHAT, "opening", Vec::new()).unwrap();
    wait_for(|| prompts.lock().unwrap().iter().any(|p| p == "opening"), "the first turn").await;
    let id = before.doc_host.queue_message(CHAT, "interrupted", Vec::new()).unwrap();
    wait_for(|| queue_texts(&before) == vec!["interrupted"], "the row to stay queued").await;

    // Turn end drains the row; the process dies right after taking it.
    crash_after_take(&before, true);
    let _ = harness.finish.send(());
    let handle = before.doc_host.open(CHAT).unwrap();
    wait_for(|| handle.doc().read_queue().unwrap().is_empty(), "the row to be taken").await;
    assert_eq!(handle.doc().delivery_claims().unwrap().len(), 1, "the take left a durable claim");
    assert!(!user_messages(&before).iter().any(|m| m == "interrupted"));
    // The dead process recovers nothing, including while it shuts down.
    before.shutdown().await;
    crash_after_take(&before, false);
    drop(before);

    restart_and_review_interrupted_row(&data_dir, &id, "interrupted").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_warm_steer_taken_for_a_live_turn_survives_a_hard_crash_before_it_lands() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let (harness, prompts) = HeldHarness::new(SteeringMode::StepBoundary);
    let before = assemble_at(&data_dir, harness.clone());
    create_chat(&before).await;
    before.doc_host.queue_message(CHAT, "opening", Vec::new()).unwrap();
    wait_for(|| prompts.lock().unwrap().iter().any(|p| p == "opening"), "the first turn").await;
    let id = before
        .doc_host
        .queue_message_with_id(CHAT, "warm-row", "warm steer", Vec::new(), true)
        .await
        .unwrap();

    crash_after_take(&before, true);
    assert!(before.doc_host.steer_queued_now(CHAT, &id).await.unwrap());
    let handle = before.doc_host.open(CHAT).unwrap();
    assert!(handle.doc().read_queue().unwrap().is_empty());
    assert_eq!(handle.doc().delivery_claims().unwrap().len(), 1);
    assert!(!user_messages(&before).iter().any(|m| m == "warm steer"));
    // Let the live turn end first so the restart has no revival of it racing
    // the explicit send (an unrelated, existing intermittent).
    let _ = harness.finish.send(());
    wait_for(|| !before.sessions.has_live_run(CHAT), "the live turn to end").await;
    before.shutdown().await;
    crash_after_take(&before, false);
    drop(before);

    restart_and_review_interrupted_row(&data_dir, &id, "warm steer").await;
}

/// The reply was lost, not the delivery: the message reached the transcript
/// but the claim was never settled. Recovery settles it and sends nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delivered_row_with_an_unsettled_claim_is_not_resent_after_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let (harness, prompts) = HeldHarness::new(SteeringMode::TurnBoundary);
    let before = assemble_at(&data_dir, harness.clone());
    create_chat(&before).await;
    let handle = before.doc_host.open(CHAT).unwrap();
    let setup = handle.test_queue_drain_guard().await;
    handle
        .doc()
        .push_queued(&mast_doc::QueuedMessage::new("landed-row", "already delivered", "dev"))
        .unwrap();
    let taken = handle
        .doc()
        .take_queued_for_delivery_claimed("landed-row", &before.device_id, 1)
        .unwrap()
        .expect("taken");
    handle.write_user_message(&taken.id, &taken.text, 1).unwrap();
    assert_eq!(handle.doc().delivery_claims().unwrap().len(), 1);
    drop(setup);
    before.shutdown().await;
    drop(before);

    let (after_harness, after_prompts) = HeldHarness::new(SteeringMode::TurnBoundary);
    let after = assemble_at(&data_dir, after_harness.clone());
    let handle = after.doc_host.open(CHAT).unwrap();
    for _ in 0..2 {
        after.doc_host.drain_queue(&handle).await;
    }
    assert!(handle.doc().read_queue().unwrap().is_empty(), "a landed message is not restored");
    assert!(handle.doc().delivery_claims().unwrap().is_empty());
    assert_eq!(recovery_notices(&after), 0);
    assert_eq!(user_messages(&after).iter().filter(|m| m.as_str() == "already delivered").count(), 1);
    assert!(!after_prompts.lock().unwrap().iter().any(|p| p == "already delivered"));
    drop(prompts);
    after.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_now_row_survives_a_hard_crash_before_dispatch() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let (harness, prompts) = HeldHarness::new(SteeringMode::TurnBoundary);
    let before = assemble_at(&data_dir, harness.clone());
    create_chat(&before).await;
    before.doc_host.queue_message(CHAT, "opening", Vec::new()).unwrap();
    wait_for(|| prompts.lock().unwrap().iter().any(|p| p == "opening"), "the first turn").await;
    let id = before.doc_host.queue_message(CHAT, "urgent", Vec::new()).unwrap();
    wait_for(|| queue_texts(&before) == vec!["urgent"], "the row to stay queued").await;

    crash_after_take(&before, true);
    assert!(before.doc_host.send_queued_now(CHAT, &id).await.unwrap());
    let handle = before.doc_host.open(CHAT).unwrap();
    assert!(handle.doc().read_queue().unwrap().is_empty());
    assert_eq!(handle.doc().delivery_claims().unwrap().len(), 1);
    let _ = harness.finish.send(());
    wait_for(|| !before.sessions.has_live_run(CHAT), "the live turn to end").await;
    before.shutdown().await;
    crash_after_take(&before, false);
    drop(before);

    restart_and_review_interrupted_row(&data_dir, &id, "urgent").await;
}

/// System rows (status reminders, worker reports) have their own ledgers.
/// They never get a claim, so a crash cannot park one behind a human review.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn system_rows_do_not_get_a_delivery_claim() {
    let (core, harness, _prompts) = setup(SteeringMode::TurnBoundary).await;
    crash_after_take(&core, true);
    core.doc_host
        .queue_message(CHAT, "[Mast system message: status check]", Vec::new())
        .unwrap();
    let handle = core.doc_host.open(CHAT).unwrap();
    wait_for(|| handle.doc().read_queue().unwrap().is_empty(), "the system row to be taken").await;
    assert!(handle.doc().delivery_claims().unwrap().is_empty());
    core.shutdown().await;
    crash_after_take(&core, false);
    let _ = harness.finish.send(());
}

/// A claim this build cannot read back neither blocks recovery of a readable
/// one beside it nor is deleted: another build or device may still read it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_that_cannot_be_read_does_not_block_recovery_and_is_left_in_place() {
    use loro::ToJson;
    let (core, harness, _prompts) = setup(SteeringMode::TurnBoundary).await;
    let handle = core.doc_host.open(CHAT).unwrap();
    {
        let _quiet = handle.test_queue_drain_guard().await;
        let claims = handle.doc().doc().get_map("queueDeliveryClaims");
        let broken = claims.insert_container("broken", loro::LoroMap::new()).unwrap();
        broken.insert("id", "broken").unwrap();
        broken.insert("text", "   ").unwrap();
        handle.doc().doc().commit();
        handle.doc().push_queued(&mast_doc::QueuedMessage::new("readable", "send me", "dev")).unwrap();
        handle.doc().take_queued_for_delivery_claimed("readable", &core.device_id, 1).unwrap();
        assert_eq!(handle.doc().delivery_claims().unwrap().len(), 1, "only the readable claim is listed");
    }
    core.doc_host.drain_queue(&handle).await;
    let rows = handle.doc().read_queue().unwrap();
    assert_eq!(rows.len(), 1, "the readable claim is restored: {rows:?}");
    assert_eq!(rows[0].id, "readable");
    assert_eq!(recovery_notices(&core), 1);
    assert_eq!(handle.doc().unreadable_delivery_claim_ids(), vec!["broken"]);
    let left = handle.doc().doc().get_map("queueDeliveryClaims").get_deep_value().to_json_value();
    assert!(left.get("broken").is_some(), "the unreadable claim is still there: {left}");
    core.shutdown().await;
    let _ = harness.finish.send(());
}

/// Claims left by two interrupted deliveries come back in the order the
/// messages were queued, and another device's recent claim is left alone
/// until it has had time to finish.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_claims_restore_in_queue_order_and_foreign_ones_wait_out_a_grace_period() {
    let (core, harness, _prompts) = setup(SteeringMode::TurnBoundary).await;
    let handle = core.doc_host.open(CHAT).unwrap();
    let claim = |id: &str, issued_at: i64, device: &str, at: i64| {
        let mut row = mast_doc::QueuedMessage::new(id, format!("text {id}"), "dev");
        row.issued_at = issued_at;
        handle.doc().push_queued(&row).unwrap();
        handle.doc().take_queued_for_delivery_claimed(id, device, at).unwrap().expect("taken");
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    // Hold the drain lock while setting up so no background drain recovers a
    // claim before the next one exists.
    let setup = handle.test_queue_drain_guard().await;
    claim("foreign", 1, "some-other-device", now);
    drop(setup);
    core.doc_host.drain_queue(&handle).await;
    assert!(handle.doc().read_queue().unwrap().is_empty(), "a recent foreign claim is left alone");
    assert_eq!(handle.doc().delivery_claims().unwrap().len(), 1);

    let setup = handle.test_queue_drain_guard().await;
    claim("first", 2, &core.device_id, now);
    claim("second", 3, &core.device_id, now);
    drop(setup);
    core.doc_host.drain_queue(&handle).await;
    let ids: Vec<String> = handle.doc().read_queue().unwrap().into_iter().map(|row| row.id).collect();
    assert_eq!(ids, vec!["first", "second"]);
    assert_eq!(handle.doc().delivery_claims().unwrap().len(), 1, "only the foreign claim is still open");

    // Long after: the other device is not coming back for it.
    let setup = handle.test_queue_drain_guard().await;
    handle.doc().clear_delivery_claim("foreign").unwrap();
    handle
        .doc()
        .push_queued(&mast_doc::QueuedMessage::new("stale", "text stale", "dev"))
        .unwrap();
    handle
        .doc()
        .take_queued_for_delivery_claimed("stale", "some-other-device", now - 11 * 60 * 1000)
        .unwrap();
    drop(setup);
    core.doc_host.drain_queue(&handle).await;
    assert!(handle.doc().read_queue().unwrap().iter().any(|row| row.id == "stale"));
    assert!(handle.doc().delivery_claims().unwrap().is_empty());
    assert_eq!(recovery_notices(&core), 3);

    // The same message interrupted a second time gets its own notice.
    let setup = handle.test_queue_drain_guard().await;
    handle.doc().remove_queued("first").unwrap();
    handle
        .doc()
        .push_queued(&mast_doc::QueuedMessage::new("first", "text first", "dev"))
        .unwrap();
    handle
        .doc()
        .take_queued_for_delivery_claimed("first", &core.device_id, now + 1)
        .unwrap();
    drop(setup);
    core.doc_host.drain_queue(&handle).await;
    assert_eq!(recovery_notices(&core), 4);
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// Another device's claim that was still inside its grace period is revisited
/// when the period ends, without anything else waking the chat's drain.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_foreign_claim_is_rechecked_when_its_grace_period_ends() {
    let (core, harness, _prompts) = setup(SteeringMode::TurnBoundary).await;
    let handle = core.doc_host.open(CHAT).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let setup = handle.test_queue_drain_guard().await;
    handle
        .doc()
        .push_queued(&mast_doc::QueuedMessage::new("late", "text late", "dev"))
        .unwrap();
    // Ten minutes of grace, less 300ms already spent.
    handle
        .doc()
        .take_queued_for_delivery_claimed("late", "some-other-device", now - 10 * 60 * 1000 + 300)
        .unwrap();
    drop(setup);
    core.doc_host.drain_queue(&handle).await;
    assert!(handle.doc().read_queue().unwrap().is_empty(), "still inside the grace period");
    wait_for(
        || handle.doc().read_queue().unwrap().iter().any(|row| row.id == "late"),
        "the expired foreign claim to be recovered",
    )
    .await;
    assert!(handle.doc().delivery_claims().unwrap().is_empty());
    let _ = harness.finish.send(());
    core.shutdown().await;
}

// Held instruction-only notes (§4.8) and the same-sender fold (§4.3).

fn is_held(row: &mast_doc::QueuedMessage) -> bool {
    matches!(row.delivery_gate, Some(QueueDeliveryGate::HeldUntilWork { .. }))
}

fn held_ids_in(core: &EngineCore, chat: &str) -> Vec<String> {
    core.doc_host
        .open(chat)
        .ok()
        .and_then(|h| h.doc().read_queue().ok())
        .unwrap_or_default()
        .into_iter()
        .filter(is_held)
        .map(|row| row.id)
        .collect()
}

fn held_ids(core: &EngineCore) -> Vec<String> {
    held_ids_in(core, CHAT)
}

async fn hold_in(core: &EngineCore, chat: &str, id: &str, text: &str) -> Result<String, String> {
    let held = core.doc_host.hold_message(chat, id, text, "mgr").await.map_err(|error| error.to_string());
    // A later note must carry a later timestamp: the transcript is read in time order.
    tokio::time::sleep(Duration::from_millis(3)).await;
    held
}

async fn hold(core: &EngineCore, id: &str, text: &str) -> Result<String, String> {
    hold_in(core, CHAT, id, text).await
}

fn send_run(core: &EngineCore, command: &str, text: &str, sender: Option<&str>) {
    core.doc_host
        .queue_command_from_sender(
            CHAT,
            command,
            SessionCommandPayload::Run { request: auto_request(text), message_id: format!("{command}-message") },
            Vec::new(),
            sender.map(str::to_owned),
        )
        .unwrap();
}

fn send_steer(core: &EngineCore, command: &str, text: &str, sender: Option<&str>) {
    core.doc_host
        .queue_command_from_sender(
            CHAT,
            command,
            SessionCommandPayload::Steer { prompt: text.into(), message_id: Some(format!("{command}-message")) },
            Vec::new(),
            sender.map(str::to_owned),
        )
        .unwrap();
}

/// The parts appear in the prompt in this order.
fn assert_in_order(prompt: &str, parts: &[&str]) {
    let mut at = 0;
    for part in parts {
        let found = prompt[at..]
            .find(part)
            .unwrap_or_else(|| panic!("{part:?} is missing or out of order in {prompt:?}"));
        at += found + part.len();
    }
}

async fn create_other_chat(core: &EngineCore, id: &str) {
    let client = mast_rpc::memory_client(core.rpc_service());
    client
        .call(
            mast_rpc::methods::MUTATE,
            serde_json::json!({ "op": "createChat", "chatId": id, "deviceId": core.device_id }),
        )
        .await
        .expect("createChat");
    core.workspace.rename_chat(id, "Pre-titled").expect("rename chat");
}

async fn settle(core: &EngineCore) {
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _ = core;
}

/// H1
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broadcast_of_held_instructions_to_idle_chats_starts_no_turns() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    create_other_chat(&core, "chat-w2").await;
    create_other_chat(&core, "chat-w3").await;
    for chat in [CHAT, "chat-w2", "chat-w3"] {
        hold_in(&core, chat, &format!("h-{chat}"), "keep tests small").await.unwrap();
    }
    settle(&core).await;
    assert!(prompts.lock().unwrap().is_empty(), "no turn started");
    for chat in [CHAT, "chat-w2", "chat-w3"] {
        assert_eq!(held_ids_in(&core, chat), vec![format!("h-{chat}")]);
        assert!(!core.sessions.has_live_run(chat));
    }
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// H2
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_instructions_survive_a_turn_end_without_waking() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    core.doc_host.queue_message(CHAT, "opening", Vec::new()).unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 1, "opening turn").await;
    hold(&core, "h1", "held one").await.unwrap();
    let _ = harness.finish.send(());
    wait_for(|| !core.sessions.has_live_run(CHAT), "the turn to end").await;
    settle(&core).await;
    assert_eq!(prompts.lock().unwrap().len(), 1, "the turn end did not wake the worker");
    assert_eq!(held_ids(&core), vec!["h1"]);
    assert_eq!(user_messages(&core), vec!["opening"]);

    // A user row queued behind them is not blocked, and takes them along.
    core.doc_host.queue_message(CHAT, "user note", Vec::new()).unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 2, "the user note's turn").await;
    assert_in_order(&prompts.lock().unwrap()[1], &["held one", "user note"]);
    assert!(held_ids(&core).is_empty());
    expect_user_messages(&core, ["opening", "held one", "user note"]).await;
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// H3
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn further_held_notes_do_not_flush_earlier_ones() {
    let (core, harness, prompts) = setup(SteeringMode::StepBoundary).await;
    core.doc_host.queue_message(CHAT, "opening", Vec::new()).unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 1, "opening turn").await;
    for (id, text) in [("h1", "one"), ("h2", "two"), ("h3", "three")] {
        hold(&core, id, text).await.unwrap();
    }
    settle(&core).await;
    assert_eq!(held_ids(&core), vec!["h1", "h2", "h3"]);
    assert_eq!(queue_texts(&core), vec!["one", "two", "three"]);
    assert_eq!(user_messages(&core), vec!["opening"]);
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// With the per-turn quota gate on, the transcript note is written after the
/// gate admits the turn, in the run's own task. It still carries the row's own
/// text, so each held note appears once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quota_gated_queued_row_writes_its_own_text_and_each_held_note_once() {
    let (core, harness, prompts) = setup_with(HeldHarness::gated(SteeringMode::TurnBoundary)).await;
    core.test_disable_launch_quota_gate();
    hold(&core, "h1", "held a").await.unwrap();
    hold(&core, "h2", "held b").await.unwrap();
    core.doc_host.queue_message(CHAT, "go", Vec::new()).unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 1, "the gated run").await;
    let prompt = prompts.lock().unwrap()[0].clone();
    assert_in_order(&prompt, &["held a", "held b", "go"]);
    expect_user_messages(&core, ["held a", "held b", "go"]).await;
    assert_eq!(user_message_id(&core, "held a").as_deref(), Some("h1"));
    assert_eq!(user_message_id(&core, "held b").as_deref(), Some("h2"));
    assert!(held_ids(&core).is_empty());
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// H4
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_instructions_ride_the_next_actionable_delivery_in_order() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    hold(&core, "h1", "held a").await.unwrap();
    hold(&core, "h2", "held b").await.unwrap();
    send_run(&core, "run-go", "go", Some("mgr"));
    wait_for(|| prompts.lock().unwrap().len() == 1, "the run").await;
    let prompt = prompts.lock().unwrap()[0].clone();
    assert_in_order(&prompt, &["was held since", "held a", "was held since", "held b", "The user's own message follows.", "go"]);
    expect_user_messages(&core, ["held a", "held b", "go"]).await;
    assert_eq!(user_message_id(&core, "held a").as_deref(), Some("h1"));
    assert_eq!(user_message_id(&core, "held b").as_deref(), Some("h2"));
    assert!(held_ids(&core).is_empty());
    assert_eq!(prompts.lock().unwrap().len(), 1, "one provider prompt, one turn");
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// H6
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_backlog_over_the_fold_caps_reaches_the_first_actionable_turn() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    let texts: Vec<String> = (0..12).map(|i| format!("backlog {i:02} {}", "x".repeat(3_000))).collect();
    for (i, text) in texts.iter().enumerate() {
        hold(&core, &format!("h{i:02}"), text).await.unwrap();
    }
    settle(&core).await;
    assert!(prompts.lock().unwrap().is_empty(), "nothing wakes for the backlog");
    send_run(&core, "run-go", "go", Some("mgr"));
    wait_for(|| prompts.lock().unwrap().len() == 1, "the run").await;
    let prompt = prompts.lock().unwrap()[0].clone();
    let mut parts: Vec<&str> = texts.iter().map(String::as_str).collect();
    parts.push("go");
    assert_in_order(&prompt, &parts);
    let mut expected = texts.clone();
    expected.push("go".into());
    expect_user_messages(&core, expected).await;
    assert!(held_ids(&core).is_empty());
    let _ = harness.finish.send(());
    core.shutdown().await;
}

async fn fill_held_budget(core: &EngineCore) {
    for i in 0..32 {
        hold(core, &format!("h{i:02}"), "0123456789").await.unwrap();
    }
}

const BUDGET_REFUSAL: &str = "held budget full for chat-queue (32 rows, 320 bytes). Send this as actionable work (auto, run or steer), which delivers every held row first.";

/// H6
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hold_beyond_the_held_budget_is_refused_not_dropped() {
    let (core, harness, _prompts) = setup(SteeringMode::TurnBoundary).await;
    fill_held_budget(&core).await;
    let refused = hold(&core, "over", "one too many").await.unwrap_err();
    assert!(refused.contains(BUDGET_REFUSAL), "{refused}");
    assert_eq!(held_ids(&core).len(), 32, "nothing dropped, nothing added");
    assert!(!held_ids(&core).contains(&"over".to_owned()));
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// H6
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_hold_retried_with_the_same_operation_id_is_refused_again() {
    let (core, harness, _prompts) = setup(SteeringMode::TurnBoundary).await;
    fill_held_budget(&core).await;
    let first = hold(&core, "over", "one too many").await.unwrap_err();
    let retry = hold(&core, "over", "one too many").await.unwrap_err();
    assert_eq!(first, retry);
    assert_eq!(held_ids(&core).len(), 32);
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// H6
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_takes_every_held_row_even_past_the_budget() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    fill_held_budget(&core).await;
    send_run(&core, "run-go", "go", Some("mgr"));
    wait_for(|| prompts.lock().unwrap().len() == 1, "the run").await;
    assert!(held_ids(&core).is_empty());
    wait_for(|| user_messages(&core).len() == 33, "every held row and the note").await;
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// H7: the process dies after a release claimed three rows and landed only the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_midway_through_releasing_an_over_cap_backlog_restores_unlanded_rows_behind_review() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let (harness, prompts) = HeldHarness::new(SteeringMode::TurnBoundary);
    let before = assemble_at(&data_dir, harness.clone());
    create_chat(&before).await;
    for (id, text) in [("h1", "held one"), ("h2", "held two"), ("h3", "held three")] {
        hold(&before, id, text).await.unwrap();
    }
    let handle = before.doc_host.open(CHAT).unwrap();
    let guard = handle.test_queue_drain_guard().await;
    let taken = handle.doc().take_release_rows(None, None, &before.device_id, 1, true).unwrap();
    assert_eq!(taken.len(), 3);
    handle.write_user_message(&taken[0].id, &taken[0].text, 1).unwrap();
    drop(guard);
    before.shutdown().await;
    drop(before);

    let (after_harness, after_prompts) = HeldHarness::new(SteeringMode::TurnBoundary);
    let after = assemble_at(&data_dir, after_harness.clone());
    let handle = after.doc_host.open(CHAT).unwrap();
    for _ in 0..3 {
        after.doc_host.drain_queue(&handle).await;
    }
    let rows = handle.doc().read_queue().unwrap();
    assert_eq!(rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["h2", "h3"]);
    assert!(rows.iter().all(|row| matches!(row.delivery_gate, Some(QueueDeliveryGate::ReviewRequired { .. }))));
    assert!(handle.doc().delivery_claims().unwrap().is_empty());
    assert!(recovery_notices(&after) >= 1, "the recovery is visible in the transcript");
    assert_eq!(user_messages(&after).iter().filter(|m| m.as_str() == "held one").count(), 1);
    assert!(after_prompts.lock().unwrap().is_empty(), "nothing is auto-resent");
    drop(prompts);
    after.shutdown().await;
}

/// A crash after the take and before the provider accepts: the folded rows were never written
/// to the transcript, so recovery restores every one of them behind review.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_before_accept_restores_folded_rows_behind_review() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let (harness, prompts) = HeldHarness::new(SteeringMode::TurnBoundary);
    let before = assemble_at(&data_dir, harness.clone());
    create_chat(&before).await;
    hold(&before, "h1", "held one").await.unwrap();
    hold(&before, "h2", "held two").await.unwrap();
    crash_after_take(&before, true);
    before.doc_host.queue_message(CHAT, "typed", Vec::new()).unwrap();
    let handle = before.doc_host.open(CHAT).unwrap();
    wait_for(|| handle.doc().read_queue().unwrap().is_empty(), "the rows to be taken").await;
    assert_eq!(handle.doc().delivery_claims().unwrap().len(), 3, "the take left a durable claim per row");
    assert!(user_messages(&before).is_empty(), "nothing is written before the provider accepts");
    assert!(prompts.lock().unwrap().is_empty());
    before.shutdown().await;
    crash_after_take(&before, false);
    drop(before);

    let (after_harness, after_prompts) = HeldHarness::new(SteeringMode::TurnBoundary);
    let after = assemble_at(&data_dir, after_harness.clone());
    let handle = after.doc_host.open(CHAT).unwrap();
    for _ in 0..3 {
        after.doc_host.drain_queue(&handle).await;
    }
    let rows = handle.doc().read_queue().unwrap();
    assert_eq!(rows.iter().map(|row| row.text.as_str()).collect::<Vec<_>>(), ["held one", "held two", "typed"]);
    assert!(rows.iter().all(|row| matches!(row.delivery_gate, Some(QueueDeliveryGate::ReviewRequired { .. }))));
    assert!(handle.doc().delivery_claims().unwrap().is_empty());
    assert!(user_messages(&after).is_empty());
    assert!(after_prompts.lock().unwrap().is_empty(), "nothing is auto-resent");
    after.shutdown().await;
}

/// H8
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_rows_survive_an_engine_restart_unsent() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let (harness, _prompts) = HeldHarness::new(SteeringMode::TurnBoundary);
    let before = assemble_at(&data_dir, harness.clone());
    create_chat(&before).await;
    for (id, text) in [("h1", "one"), ("h2", "two")] {
        hold(&before, id, text).await.unwrap();
    }
    before.shutdown().await;
    drop(before);

    let (after_harness, after_prompts) = HeldHarness::new(SteeringMode::TurnBoundary);
    let after = assemble_at(&data_dir, after_harness.clone());
    let handle = after.doc_host.open(CHAT).unwrap();
    for _ in 0..3 {
        after.doc_host.drain_queue(&handle).await;
    }
    settle(&after).await;
    assert_eq!(held_ids(&after), vec!["h1", "h2"]);
    assert!(after_prompts.lock().unwrap().is_empty());
    assert!(user_messages(&after).is_empty());
    after.shutdown().await;
}

/// H9: the provider accepted and every row's id landed, but no claim was settled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_after_provider_accept_clears_held_claims_and_restores_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let (harness, _prompts) = HeldHarness::new(SteeringMode::TurnBoundary);
    let before = assemble_at(&data_dir, harness.clone());
    create_chat(&before).await;
    for (id, text) in [("h1", "held one"), ("h2", "held two")] {
        hold(&before, id, text).await.unwrap();
    }
    let handle = before.doc_host.open(CHAT).unwrap();
    let guard = handle.test_queue_drain_guard().await;
    let taken = handle.doc().take_release_rows(None, None, &before.device_id, 1, true).unwrap();
    for row in &taken {
        handle.write_user_message(&row.id, &row.text, 1).unwrap();
    }
    assert_eq!(handle.doc().delivery_claims().unwrap().len(), 2);
    drop(guard);
    before.shutdown().await;
    drop(before);

    let (after_harness, after_prompts) = HeldHarness::new(SteeringMode::TurnBoundary);
    let after = assemble_at(&data_dir, after_harness.clone());
    let handle = after.doc_host.open(CHAT).unwrap();
    for _ in 0..2 {
        after.doc_host.drain_queue(&handle).await;
    }
    assert!(handle.doc().read_queue().unwrap().is_empty(), "no landed row is restored");
    assert!(handle.doc().delivery_claims().unwrap().is_empty());
    assert_eq!(recovery_notices(&after), 0);
    assert_eq!(user_messages(&after), vec!["held one", "held two"]);
    assert!(after_prompts.lock().unwrap().is_empty());
    after.shutdown().await;
}

/// H10
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retried_hold_with_the_same_operation_id_holds_one_row() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    hold(&core, "h1", "held one").await.unwrap();
    hold(&core, "h1", "held one").await.unwrap();
    assert_eq!(held_ids(&core), vec!["h1"]);
    send_run(&core, "run-go", "go", Some("mgr"));
    wait_for(|| prompts.lock().unwrap().len() == 1, "the run").await;
    // A retry after the release finds the transcript entry and holds nothing.
    hold(&core, "h1", "held one").await.unwrap();
    assert!(held_ids(&core).is_empty());
    wait_for(|| user_messages(&core).iter().filter(|m| m.as_str() == "held one").count() == 1, "the released row").await;
    settle(&core).await;
    assert_eq!(user_messages(&core).iter().filter(|m| m.as_str() == "held one").count(), 1);
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// H10: the host refuses a hold with no message id, so a retry can never double it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hold_without_an_operation_id_is_rejected() {
    let (core, harness, _prompts) = setup(SteeringMode::TurnBoundary).await;
    let client = mast_rpc::memory_client(core.rpc_service());
    let refused = client
        .call(
            mast_rpc::methods::QUEUE_MESSAGE,
            serde_json::json!({ "chatId": CHAT, "text": "no id", "holdUntilWork": true, "sourceChatId": "mgr" }),
        )
        .await;
    assert!(refused.is_err());
    assert!(held_ids(&core).is_empty());
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// H12: a row that carries no hold gate is delivered as an ordinary note.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_host_row_with_no_hold_gate_delivers_as_an_ordinary_note() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    core.doc_host.queue_user_message(CHAT, Some("plain"), "plain note", Vec::new(), true, Some("mgr".into())).await.unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 1, "the ordinary note").await;
    assert_eq!(prompts.lock().unwrap()[0], "plain note");
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// H13
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_a_held_row_while_it_is_released_resolves_once() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    hold(&core, "h1", "held one").await.unwrap();
    let (removed, ()) = tokio::join!(core.doc_host.remove_queued_message(CHAT, "h1"), async {
        send_run(&core, "run-go", "go", Some("mgr"));
    });
    wait_for(|| prompts.lock().unwrap().len() == 1, "the run").await;
    let removed = matches!(removed, Ok(true));
    settle(&core).await;
    let delivered = user_messages(&core).iter().any(|m| m == "held one");
    assert_ne!(removed, delivered, "exactly one side wins: removed={removed} delivered={delivered}");
    assert!(!matches!(core.doc_host.remove_queued_message(CHAT, "h1").await, Ok(true)));
    assert!(held_ids(&core).is_empty());
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// H14
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actionable_commands_dispatch_immediately_with_held_rows_present() {
    let (core, harness, prompts) = setup(SteeringMode::StepBoundary).await;
    hold(&core, "h1", "held one").await.unwrap();
    send_run(&core, "run-go", "go", Some("mgr"));
    wait_for(|| prompts.lock().unwrap().len() == 1, "the run").await;
    hold(&core, "h2", "held two").await.unwrap();
    send_steer(&core, "steer-now", "now", Some("mgr"));
    wait_for(|| user_message_id(&core, "now").is_some(), "the steer").await;
    expect_user_messages(&core, ["held one", "go", "held two", "now"]).await;
    assert!(held_ids(&core).is_empty());
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// H15: a delivery that fails before the provider accepts leaves the rows held and unsent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_held_release_restores_rows_with_the_held_gate() {
    let tmp = tempfile::tempdir().unwrap();
    let (harness, prompts) = HeldHarness::new(SteeringMode::TurnBoundary);
    let core = assemble_at(tmp.path(), harness.clone());
    let handle = core.doc_host.open(CHAT).unwrap();
    hold(&core, "h1", "held one").await.unwrap();
    hold(&core, "h2", "held two").await.unwrap();
    let id = core.doc_host.queue_message(CHAT, "typed", Vec::new()).unwrap();
    core.doc_host.drain_queue(&handle).await;
    assert!(handle.doc().delivery_claims().unwrap().is_empty());
    assert_eq!(held_ids(&core), vec!["h1", "h2"], "the held rows are back, still gated");
    assert!(prompts.lock().unwrap().is_empty());
    assert!(user_messages(&core).is_empty(), "a failed release writes no transcript entries");
    create_chat(&core).await;
    assert!(core.doc_host.send_queued_now(CHAT, &id).await.unwrap());
    wait_for(|| prompts.lock().unwrap().len() == 1, "the retry").await;
    assert_in_order(&prompts.lock().unwrap()[0], &["held one", "held two", "typed"]);
    expect_user_messages(&core, ["held one", "held two", "typed"]).await;
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// H16 at the host: a hold is a queued instruction, never a run or a steer command.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hold_with_wait_or_an_explicit_mode_is_rejected() {
    let (core, harness, _prompts) = setup(SteeringMode::TurnBoundary).await;
    let client = mast_rpc::memory_client(core.rpc_service());
    let with_attachment = client
        .call(
            mast_rpc::methods::QUEUE_MESSAGE,
            serde_json::json!({ "chatId": CHAT, "messageId": "h1", "text": "x", "holdUntilWork": true,
                                "sourceChatId": "mgr", "attachments": ["uploads/a.png"] }),
        )
        .await;
    assert!(with_attachment.is_err());
    assert!(held_ids(&core).is_empty());
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// H17
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hold_to_an_archived_chat_is_refused() {
    let (core, harness, _prompts) = setup(SteeringMode::TurnBoundary).await;
    core.workspace.set_chat_archived(CHAT, true).unwrap();
    let refused = hold(&core, "h1", "held one").await.unwrap_err();
    assert!(refused.contains("archived"), "{refused}");
    assert!(held_ids(&core).is_empty());
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// H17
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rows_held_when_a_chat_is_archived_stay_held_until_it_is_unarchived_and_given_work() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    hold(&core, "h1", "held one").await.unwrap();
    core.workspace.set_chat_archived(CHAT, true).unwrap();
    let handle = core.doc_host.open(CHAT).unwrap();
    core.doc_host.drain_queue(&handle).await;
    settle(&core).await;
    assert_eq!(held_ids(&core), vec!["h1"]);
    assert!(prompts.lock().unwrap().is_empty());
    core.workspace.set_chat_archived(CHAT, false).unwrap();
    send_run(&core, "run-go", "go", Some("mgr"));
    wait_for(|| prompts.lock().unwrap().len() == 1, "the run").await;
    assert_in_order(&prompts.lock().unwrap()[0], &["held one", "go"]);
    assert!(held_ids(&core).is_empty());
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// H18: the held-since line is for the provider only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_held_row_is_delivered_as_written_and_a_later_note_follows_it() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    hold(&core, "h1", "use the old branch").await.unwrap();
    hold(&core, "h2", "correction: use main").await.unwrap();
    send_run(&core, "run-go", "go", Some("mgr"));
    wait_for(|| prompts.lock().unwrap().len() == 1, "the run").await;
    let prompt = prompts.lock().unwrap()[0].clone();
    assert_in_order(&prompt, &["was held since", "use the old branch", "was held since", "correction: use main", "go"]);
    expect_user_messages(&core, ["use the old branch", "correction: use main", "go"]).await;
    assert!(user_messages(&core).iter().all(|m| !m.contains("held since")));
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// H21
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_system_wake_or_auto_continue_does_not_release_held_rows() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    hold(&core, "h1", "held one").await.unwrap();
    send_run(&core, "run-wake", "[Mast system message: auto-continue] carry on", None);
    wait_for(|| prompts.lock().unwrap().len() == 1, "the system turn").await;
    assert_eq!(prompts.lock().unwrap()[0], "[Mast system message: auto-continue] carry on");
    assert_eq!(held_ids(&core), vec!["h1"]);
    assert!(!user_messages(&core).iter().any(|m| m == "held one"));
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// H19
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_system_row_does_not_release_held_rows() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    hold(&core, "h1", "held one").await.unwrap();
    core.doc_host.queue_message(CHAT, "[Mast system message: Worker updates] two finished", Vec::new()).unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 1, "the system row").await;
    assert_eq!(prompts.lock().unwrap()[0], "[Mast system message: Worker updates] two finished");
    assert_eq!(held_ids(&core), vec!["h1"]);
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// H19
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_user_typed_message_releases_held_rows() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    hold(&core, "h1", "held one").await.unwrap();
    hold(&core, "h2", "held two").await.unwrap();
    core.doc_host.queue_message(CHAT, "typed by a person", Vec::new()).unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 1, "the user's turn").await;
    assert_in_order(&prompts.lock().unwrap()[0], &["held one", "held two", "typed by a person"]);
    expect_user_messages(&core, ["held one", "held two", "typed by a person"]).await;
    assert!(held_ids(&core).is_empty());
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// H19: each held entry is a relay and the user's entry is not; the boundary line is prompt-only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_user_message_that_releases_held_rows_keeps_its_authorship() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    let relay = format!("{} mgr (Manager)]\nkeep tests small", mast_proto::RELAYED_MESSAGE_PREFIX);
    hold(&core, "h1", &relay).await.unwrap();
    core.doc_host.queue_message(CHAT, "typed by a person", Vec::new()).unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 1, "the user's turn").await;
    let prompt = prompts.lock().unwrap()[0].clone();
    assert_in_order(&prompt, &[relay.as_str(), "The user's own message follows.", "typed by a person"]);
    expect_user_messages(&core, [relay.clone(), "typed by a person".to_owned()]).await;
    let messages = user_messages(&core);
    assert!(mast_proto::is_relayed_or_system_message(&messages[0]));
    assert!(!mast_proto::is_relayed_or_system_message(&messages[1]));
    assert!(messages.iter().all(|m| !m.contains("The user's own message follows.") && !m.contains("held since")));
    assert_eq!(user_message_id(&core, &relay).as_deref(), Some("h1"));
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// H20
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_user_steer_releases_held_rows_into_the_running_turn() {
    let (core, harness, prompts) = setup(SteeringMode::StepBoundary).await;
    core.doc_host.queue_message(CHAT, "opening", Vec::new()).unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 1, "opening turn").await;
    hold(&core, "h1", "held one").await.unwrap();
    core.doc_host.queue_user_message(CHAT, None, "other", Vec::new(), true, Some("peer".into())).await.unwrap();
    let id = core.doc_host.queue_message_with_id(CHAT, "warm-row", "warm steer", Vec::new(), true).await.unwrap();
    assert!(core.doc_host.steer_queued_now(CHAT, &id).await.unwrap());
    wait_for(|| user_message_id(&core, "warm steer").is_some(), "the steer").await;
    expect_user_messages(&core, ["opening", "held one", "warm steer"]).await;
    assert_eq!(queue_texts(&core), vec!["other"], "other rows stay single deliveries");
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// The raw transcript order, standing in for the UI check: a held relay row, the sender's own
/// queued row and the note read in that order, each under its own id, with the relay still a
/// relay, and nothing is sorted by time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn released_rows_sit_ahead_of_their_note_in_raw_transcript_order() {
    let (core, harness, prompts) = setup(SteeringMode::StepBoundary).await;
    core.doc_host.queue_message(CHAT, "opening", Vec::new()).unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 1, "opening turn").await;
    let relay = format!("{} mgr (Manager)]\nkeep tests small", mast_proto::RELAYED_MESSAGE_PREFIX);
    hold(&core, "h1", &relay).await.unwrap();
    core.doc_host.queue_user_message(CHAT, Some("n1"), "sender note", Vec::new(), true, Some("mgr".into())).await.unwrap();
    tokio::time::sleep(Duration::from_millis(3)).await;
    send_steer(&core, "steer-raw", "now", Some("mgr"));
    wait_for(|| user_message_id(&core, "now").is_some(), "the steer").await;
    expect_user_messages(&core, ["opening".to_owned(), relay.clone(), "sender note".to_owned(), "now".to_owned()]).await;
    let entries = core.doc_host.open(CHAT).unwrap().doc().read_entries().unwrap();
    let ids: Vec<&str> = entries.iter().filter(|e| e.role == MessageRole::User).map(|e| e.id.as_str()).collect();
    assert_eq!(&ids[1..3], ["h1", "n1"]);
    assert!(mast_proto::is_relayed_or_system_message(&user_messages(&core)[1]));
    assert!(!mast_proto::is_relayed_or_system_message(&user_messages(&core)[3]));
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// §4.3 cap overtake: rows past the fold cap stay queued and follow the note.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rows_past_the_fold_cap_stay_queued_and_follow_the_note() {
    let (core, harness, prompts) = setup(SteeringMode::StepBoundary).await;
    core.doc_host.queue_message(CHAT, "opening", Vec::new()).unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 1, "opening turn").await;
    for i in 0..10 {
        core.doc_host.queue_user_message(CHAT, None, &format!("n{i}"), Vec::new(), true, Some("mgr".into())).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(3)).await;
    send_steer(&core, "steer-fold", "now", Some("mgr"));
    wait_for(|| user_message_id(&core, "now").is_some(), "the folded steer").await;
    let mut expected = vec!["opening".to_owned()];
    expected.extend((0..8).map(|i| format!("n{i}")));
    expected.push("now".into());
    expect_user_messages(&core, expected).await;
    assert_eq!(queue_texts(&core), vec!["n8", "n9"]);
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// §4.3 outcomes 1 and 2: a replayed steer folds nothing a second time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replayed_steer_folds_nothing_a_second_time() {
    let (core, harness, prompts) = setup(SteeringMode::StepBoundary).await;
    core.doc_host.queue_message(CHAT, "opening", Vec::new()).unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 1, "opening turn").await;
    core.doc_host.queue_user_message(CHAT, None, "note a", Vec::new(), true, Some("mgr".into())).await.unwrap();
    tokio::time::sleep(Duration::from_millis(3)).await;
    send_steer(&core, "steer-once", "now", Some("mgr"));
    wait_for(|| user_message_id(&core, "now").is_some(), "the steer").await;
    send_steer(&core, "steer-once", "now", Some("mgr"));
    settle(&core).await;
    expect_user_messages(&core, ["opening", "note a", "now"]).await;
    assert!(queue_texts(&core).is_empty());
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// §4.3 outcome 4: a row from an old peer has no sender and is never folded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_row_with_no_source_chat_id_is_never_folded() {
    let (core, harness, prompts) = setup(SteeringMode::StepBoundary).await;
    core.doc_host.queue_message(CHAT, "opening", Vec::new()).unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 1, "opening turn").await;
    core.doc_host.queue_message_with_id(CHAT, "old-row", "from an old peer", Vec::new(), true).await.unwrap();
    send_steer(&core, "steer-now", "now", Some("mgr"));
    wait_for(|| user_message_id(&core, "now").is_some(), "the steer").await;
    assert_eq!(queue_texts(&core), vec!["from an old peer"]);
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// §4.3 outcome 5: a new operation folds only what is still queued.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_steer_folds_only_rows_still_queued() {
    let (core, harness, prompts) = setup(SteeringMode::StepBoundary).await;
    core.doc_host.queue_message(CHAT, "opening", Vec::new()).unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 1, "opening turn").await;
    core.doc_host.queue_user_message(CHAT, None, "n1", Vec::new(), true, Some("mgr".into())).await.unwrap();
    tokio::time::sleep(Duration::from_millis(3)).await;
    send_steer(&core, "steer-a", "first", Some("mgr"));
    wait_for(|| user_message_id(&core, "first").is_some(), "the first steer").await;
    core.doc_host.queue_user_message(CHAT, None, "n2", Vec::new(), true, Some("mgr".into())).await.unwrap();
    tokio::time::sleep(Duration::from_millis(3)).await;
    send_steer(&core, "steer-b", "second", Some("mgr"));
    wait_for(|| user_message_id(&core, "second").is_some(), "the second steer").await;
    expect_user_messages(&core, ["opening", "n1", "first", "n2", "second"]).await;
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// §4.3 outcomes 6 and 7: a cancel and a fold resolve once, and a fold with no rows delivers the note alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_racing_a_fold_resolves_once_and_an_empty_fold_delivers_the_note_alone() {
    let (core, harness, prompts) = setup(SteeringMode::StepBoundary).await;
    core.doc_host.queue_message(CHAT, "opening", Vec::new()).unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 1, "opening turn").await;
    core.doc_host.queue_user_message(CHAT, Some("n1"), "n1", Vec::new(), true, Some("mgr".into())).await.unwrap();
    let (removed, ()) = tokio::join!(core.doc_host.remove_queued_message(CHAT, "n1"), async {
        send_steer(&core, "steer-race", "now", Some("mgr"));
    });
    wait_for(|| user_message_id(&core, "now").is_some(), "the steer").await;
    let removed = matches!(removed, Ok(true));
    settle(&core).await;
    let delivered = user_messages(&core).iter().any(|m| m == "n1");
    assert_ne!(removed, delivered, "removed={removed} delivered={delivered}");
    send_steer(&core, "steer-alone", "alone", Some("mgr"));
    wait_for(|| user_message_id(&core, "alone").is_some(), "the empty fold").await;
    assert!(queue_texts(&core).is_empty());
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// A fresh harness session clears the chat's context usage before the run
/// shows as in flight, so a usage report written once the turn is in flight
/// belongs to the new run and is kept. On the current-thread runtime the
/// spawned driver has not run when `dispatch` returns, so this is
/// deterministic: a clear left in the driver wipes the report every time.
#[tokio::test]
async fn usage_reported_once_a_fresh_turn_is_in_flight_survives_the_driver_start() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    let handle = core.doc_host.open(CHAT).unwrap();
    // Usage left by an earlier harness session.
    handle.doc().update_context_usage(Some(5), Some(100)).unwrap();
    let request: RunRequest = serde_json::from_value(serde_json::json!({
        "prompt": "fresh turn", "model": null, "reasoning": null, "cwd": "/tmp",
        "sandbox": "workspace-write", "resume": null
    })).unwrap();
    core.sessions.dispatch(CHAT, HarnessId::Mock, request, Some("fresh-turn-message".into())).await.unwrap();
    assert!(core.sessions.turn_in_flight(CHAT));
    assert_eq!(handle.doc().context_usage(), None, "the fresh session starts with no usage");
    // No await between the dispatch and this write.
    handle.doc().update_context_usage(Some(92), Some(100)).unwrap();
    wait_for(|| prompts.lock().unwrap().len() == 1, "the fresh turn").await;
    assert_eq!(handle.doc().context_usage().and_then(|usage| usage.tokens), Some(92));
    let _ = harness.finish.send(());
    core.shutdown().await;
}

fn archived(core: &EngineCore) -> bool {
    core.workspace.chat(CHAT).unwrap().unwrap().archived
}

/// Start "opening", queue `rows` behind it, archive the chat and end the
/// turn: the rows were queued before the explicit archive.
async fn archive_with_queued_rows(
    core: &EngineCore,
    harness: &HeldHarness,
    prompts: &Mutex<Vec<String>>,
    rows: &[&str],
) {
    core.doc_host.queue_message(CHAT, "opening", Vec::new()).unwrap();
    harness.wait_for_prompt("opening").await;
    for row in rows {
        core.doc_host.queue_message(CHAT, row, Vec::new()).unwrap();
    }
    core.workspace.set_chat_archived(CHAT, true).unwrap();
    let _ = harness.finish.send(());
    wait_for(|| !core.sessions.turn_in_flight(CHAT), "the opening turn to end").await;
    let handle = core.doc_host.open(CHAT).unwrap();
    core.doc_host.drain_queue(&handle).await;
    settle(core).await;
    assert_eq!(*prompts.lock().unwrap(), ["opening"], "no queued row ran on the archived chat");
    assert_eq!(queue_texts(core), rows, "the rows wait in order");
    assert!(archived(core), "the archive stands");
}

/// Release turns one at a time until the agent has had `expected`, in order.
async fn run_turns(harness: &HeldHarness, prompts: &Mutex<Vec<String>>, expected: &[&str]) {
    for (index, prompt) in expected.iter().enumerate() {
        harness.wait_for_prompt(prompt).await;
        if index + 1 < expected.len() {
            let _ = harness.finish.send(());
            wait_for(|| prompts.lock().unwrap().len() > index + 1, "the next queued turn").await;
        }
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(*prompts.lock().unwrap(), expected, "each row reached the agent once, in order");
}

/// cc0938f5: rows queued before an explicit archive no longer revive the
/// chat at turn end. They wait, and run once each, in order, on un-archive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rows_queued_before_an_explicit_archive_wait_and_drain_once_in_order_on_unarchive() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    archive_with_queued_rows(&core, &harness, &prompts, &["first", "second"]).await;
    core.workspace.set_chat_archived(CHAT, false).unwrap();
    run_turns(&harness, &prompts, &["opening", "first", "second"]).await;
    assert!(queue_texts(&core).is_empty());
    expect_user_messages(&core, ["opening", "first", "second"]).await;
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// A send after the archive revives the chat, and the rows from before the
/// archive go first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_after_the_archive_revives_the_chat_behind_its_earlier_rows() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    archive_with_queued_rows(&core, &harness, &prompts, &["first"]).await;
    core.doc_host.queue_message(CHAT, "later", Vec::new()).unwrap();
    assert!(!archived(&core), "the send revives the chat");
    run_turns(&harness, &prompts, &["opening", "first", "later"]).await;
    expect_user_messages(&core, ["opening", "first", "later"]).await;
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// An archive that lands after the drain found the chat live, before the row
/// is dispatched: the row is refused, goes back to the head of the queue (not
/// delivered, not lost), and the queue is not paused: the un-archive sends it
/// once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_archive_between_the_drain_check_and_dispatch_puts_the_row_back_at_the_head() {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    core.doc_host.queue_message(CHAT, "opening", Vec::new()).unwrap();
    harness.wait_for_prompt("opening").await;
    for row in ["first", "second"] {
        core.doc_host.queue_message(CHAT, row, Vec::new()).unwrap();
    }
    let (reached, hold) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(true)));
    let (seen, held) = (reached.clone(), hold.clone());
    core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, chat| {
        if event != "queue_drain_after_archive_hold" || chat != CHAT { return false; }
        seen.store(true, Relaxed);
        held.load(Relaxed)
    })));
    let _ = harness.finish.send(());
    wait_for(|| !core.sessions.turn_in_flight(CHAT), "the opening turn to end").await;
    let handle = core.doc_host.open(CHAT).unwrap();
    let host = core.doc_host.clone();
    let drain = tokio::spawn({
        let handle = handle.clone();
        async move { host.drain_queue(&handle).await }
    });
    wait_for(|| reached.load(Relaxed), "a drain past its archive check").await;
    core.workspace.set_chat_archived(CHAT, true).unwrap();
    hold.store(false, Relaxed);
    drain.await.unwrap();
    settle(&core).await;
    assert_eq!(*prompts.lock().unwrap(), ["opening"], "the raced row was not delivered");
    assert_eq!(queue_texts(&core), ["first", "second"], "the raced row is back at the head");
    assert_eq!(user_message_id(&core, "first"), None);
    assert!(archived(&core), "the refused dispatch did not un-archive the chat");
    core.sessions.agent_tokens().manager_status().set_test_hook(None);

    core.workspace.set_chat_archived(CHAT, false).unwrap();
    run_turns(&harness, &prompts, &["opening", "first", "second"]).await;
    expect_user_messages(&core, ["opening", "first", "second"]).await;
    let _ = harness.finish.send(());
    core.shutdown().await;
}

/// An un-archive racing a new send: the row from before the archive and the
/// new one each reach the agent once, in queue order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unarchive_racing_a_send_delivers_each_row_once_in_order() {
    let (core, harness, prompts) = setup(SteeringMode::TurnBoundary).await;
    archive_with_queued_rows(&core, &harness, &prompts, &["first"]).await;
    let workspace = core.workspace.clone();
    let restore = tokio::task::spawn_blocking(move || workspace.set_chat_archived(CHAT, false).unwrap());
    let host = core.doc_host.clone();
    let send = tokio::task::spawn_blocking(move || host.queue_message(CHAT, "later", Vec::new()).unwrap());
    let (restored, sent) = tokio::join!(restore, send);
    restored.unwrap();
    sent.unwrap();
    assert!(!archived(&core));
    run_turns(&harness, &prompts, &["opening", "first", "later"]).await;
    assert!(queue_texts(&core).is_empty());
    expect_user_messages(&core, ["opening", "first", "later"]).await;
    let _ = harness.finish.send(());
    core.shutdown().await;
}
