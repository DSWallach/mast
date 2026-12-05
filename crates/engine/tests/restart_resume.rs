//! Restart round-trip + harness resume continuity (the "chats forget everything
//! after an app restart" regression): the EMBED assembly (`EngineCore::assemble`)
//! is run twice over one data dir, asserting
//! - chats + transcripts survive a graceful shutdown → relaunch;
//! - the next run in an existing chat carries the chat's stored harness-native
//!   session id as `RunRequest.resume` (engine-owned, zeron sessions.ts:736);
//! - a kill -9 style crash recovers the session id from the run journal
//!   (zeron recoverDraft, sessions.ts:538-552) and stamps streaming entries
//!   `aborted`;
//! - resume is cwd-scoped (harness session stores are keyed by cwd);
//! - a startup crash retries once with the resume kept, and a helper that is
//!   down hard never tombstones the stored session id;
//! - a steer with no live run after a restart dispatches as a new turn that
//!   still resumes the prior conversation.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;

use mast_doc::{
    MessagePart, MessageRole, MessageStatus, SessionCommandPayload, SessionDoc, SessionMessageEntry,
};
use mast_engine::{EngineCore, HarnessRegistry, RunJournal};
use mast_harness::{AgentToolsInjection, Harness, HarnessError, RunControls};
use mast_proto::{
    AgentEvent, DoneStatus, HarnessId, Model, ReasoningLevel, RunRequest, SandboxLevel,
    SteeringMode,
};
use mast_sync::DocsStore;

const CHAT: &str = "chat-restart";

type RequestLog = Arc<Mutex<Vec<RunRequest>>>;

fn run_request(prompt: &str, cwd: &str) -> RunRequest {
    RunRequest {
        origin: Default::default(),
        scheduled_task: None, scheduled_notion_writes: None, approval_rules: false,
        prompt: prompt.into(),
        harness: None,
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

/// Records every `RunRequest` it receives (the resume-injection probe). A
/// successful run emits `SessionStarted{session_id}` … `Done{session_id}`;
/// while `fail_starts` is positive, a run dies the way a crashed agent child
/// does — an errored Done before any session starts — decrementing the
/// counter (so a transient spawn blip is one failure, a helper that is down
/// hard is `u32::MAX`).
struct RecordingHarness {
    requests: RequestLog,
    session_id: String,
    fail_starts: Arc<Mutex<u32>>,
}

struct ResumeRejectingHarness { requests: RequestLog }

#[async_trait]
impl Harness for ResumeRejectingHarness {
    fn id(&self) -> HarnessId { HarnessId::Mock }
    fn display_name(&self) -> &str { "Resume rejection" }
    fn supports_steering(&self) -> bool { false }
    fn steering_mode(&self) -> SteeringMode { SteeringMode::TurnBoundary }
    fn reasoning_levels(&self) -> &[ReasoningLevel] { &[] }
    async fn models(&self) -> Result<Vec<Model>, HarnessError> { Ok(vec![]) }
    async fn run(&self, request: RunRequest, _: RunControls) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        let call = { let mut requests = self.requests.lock().unwrap(); requests.push(request.clone()); requests.len() };
        let mut events = Vec::new();
        if call != 3 {
            events.push(Ok(AgentEvent::SessionStarted { harness: HarnessId::Mock, model: "mock".into(), tools: vec![], cwd: request.cwd, session_id: "saved-session".into(), assistant_message_id: format!("assistant-{call}"), chat_id: None, space_id: None }));
        }
        if call == 1 || call == 4 {
            events.push(Ok(AgentEvent::TextDelta { text: "done".into() }));
            events.push(Ok(AgentEvent::Done { status: DoneStatus::Completed, result: None, error: None, session_id: Some("saved-session".into()) }));
        } else {
            let message = if call == 3 { "No conversation found with session ID" } else { "service overloaded" };
            events.push(Ok(AgentEvent::Done { status: DoneStatus::Errored, result: None, error: Some(message.into()), session_id: None }));
        }
        Ok(futures::stream::iter(events).boxed())
    }
}

/// Keeps one turn active until engine shutdown cancels it, then emits the
/// same terminal interrupted event a graceful application quit produces.
struct RestartInterruptedHarness;

#[async_trait]
impl Harness for RestartInterruptedHarness {
    fn id(&self) -> HarnessId {
        HarnessId::Mock
    }
    fn display_name(&self) -> &str {
        "Restart interrupted"
    }
    fn supports_steering(&self) -> bool {
        false
    }
    fn steering_mode(&self) -> SteeringMode {
        SteeringMode::TurnBoundary
    }
    fn reasoning_levels(&self) -> &[ReasoningLevel] {
        &[]
    }
    async fn models(&self) -> Result<Vec<Model>, HarnessError> {
        Ok(vec![])
    }
    async fn run(
        &self,
        request: RunRequest,
        controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        tokio::spawn(async move {
            let _ = tx
                .send(Ok(AgentEvent::SessionStarted {
                    harness: HarnessId::Mock,
                    model: "mock-1".into(),
                    tools: vec![],
                    cwd: request.cwd,
                    session_id: "hs-before-graceful-restart".into(),
                    assistant_message_id: "assistant-before-restart".into(),
                    chat_id: None,
                    space_id: None,
                }))
                .await;
            let _ = tx
                .send(Ok(AgentEvent::TextDelta {
                    text: "partial before quit".into(),
                }))
                .await;
            controls.interrupt.cancelled().await;
            let _ = tx
                .send(Ok(AgentEvent::Done {
                    status: DoneStatus::Interrupted,
                    result: None,
                    error: None,
                    session_id: None,
                }))
                .await;
        });
        Ok(futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|event| (event, rx))
        })
        .boxed())
    }
}

#[async_trait]
impl Harness for RecordingHarness {
    fn id(&self) -> HarnessId {
        HarnessId::Mock
    }
    fn display_name(&self) -> &str {
        "Recording"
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
        self.requests
            .lock()
            .expect("request log")
            .push(request.clone());
        let fail = {
            let mut left = self.fail_starts.lock().expect("fail counter");
            if *left > 0 {
                *left -= 1;
                true
            } else {
                false
            }
        };
        let events: Vec<Result<AgentEvent, HarnessError>> = if fail {
            vec![Ok(AgentEvent::Done {
                status: DoneStatus::Errored,
                result: None,
                error: Some("Recording exited unexpectedly (exit code 1): boom".into()),
                session_id: None,
            })]
        } else {
            vec![
                Ok(AgentEvent::SessionStarted {
                    harness: HarnessId::Mock,
                    model: "mock-1".into(),
                    tools: vec![],
                    cwd: request.cwd.clone(),
                    session_id: self.session_id.clone(),
                    assistant_message_id: "a-1".into(),
                    chat_id: None,
                    space_id: None,
                }),
                Ok(AgentEvent::TextDelta {
                    text: format!("ack: {}", request.prompt),
                }),
                Ok(AgentEvent::Done {
                    status: DoneStatus::Completed,
                    result: None,
                    error: None,
                    session_id: Some(self.session_id.clone()),
                }),
            ]
        };
        Ok(futures::stream::iter(events).boxed())
    }
}

fn assemble(dir: &std::path::Path, harness: RecordingHarness) -> EngineCore {
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(harness));
    EngineCore::assemble(dir, Arc::new(registry), HarnessId::Mock, None)
        .expect("engine core assembles")
}

fn queue_run(core: &EngineCore, prompt: &str, cwd: &str, message_id: &str) {
    core.doc_host
        .queue_command(
            CHAT,
            SessionCommandPayload::Run {
                request: run_request(prompt, cwd),
                message_id: message_id.into(),
            },
        )
        .expect("queue run command");
}

async fn wait_for<F>(predicate: F, what: &str)
where
    F: FnMut() -> bool,
{
    wait_for_within(predicate, what, Duration::from_secs(10)).await;
}

async fn wait_for_within<F>(mut predicate: F, what: &str, deadline: Duration)
where
    F: FnMut() -> bool,
{
    let deadline = tokio::time::Instant::now() + deadline;
    while !predicate() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

/// Tolerant read for hot-polling predicates (mirrors e2e.rs `entries_now`).
fn entries_now(core: &EngineCore) -> Vec<SessionMessageEntry> {
    core.doc_host
        .open(CHAT)
        .ok()
        .and_then(|h| h.doc().read_entries().ok())
        .unwrap_or_default()
}

fn complete_assistant_count(core: &EngineCore) -> usize {
    entries_now(core)
        .iter()
        .filter(|e| e.role == MessageRole::Assistant && e.status == Some(MessageStatus::Complete))
        .count()
}

fn stored_harness_session(core: &EngineCore) -> Option<(String, Option<String>)> {
    let chat = core
        .workspace
        .chat(CHAT)
        .expect("read chat row")
        .expect("chat row exists");
    chat.harness_session_id
        .map(|id| (id, chat.harness_session_cwd))
}

/// Create + name the chat row up front so the auto-titler (which runs its own
/// harness request after a completed exchange on an UNTITLED chat) stays out
/// of the recorded request log.
fn pre_title(core: &EngineCore) {
    core.workspace
        .create_space("space-restart", &core.device_id, "/tmp", None, false)
        .expect("create space row");
    core.workspace
        .create_chat(CHAT, Some("space-restart"), None, None, None)
        .expect("create chat row");
    core.workspace
        .rename_chat(CHAT, "Pre-titled")
        .expect("rename chat");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // test-only; holding the guard across the await is intended
async fn retry_errored_turn_resends_once_with_attachments() {
    let tmp = tempfile::tempdir().unwrap();
    let requests: RequestLog = Arc::new(Mutex::new(Vec::new()));
    let failures = Arc::new(Mutex::new(1));
    let core = assemble(&tmp.path().join("data"), RecordingHarness {
        requests: requests.clone(), session_id: "retry-session".into(), fail_starts: failures,
    });
    pre_title(&core);
    let prompt = "inspect\n\nAttached images (local files — open them to view):\n- /tmp/picture.png";
    let mut request = run_request(prompt, "/tmp");
    request.attachments = vec!["/tmp/picture.png".into()];
    core.doc_host.queue_command(CHAT, SessionCommandPayload::Run {
        request, message_id: "retry-user".into(),
    }).unwrap();
    wait_for(|| !core.sessions.has_live_run(CHAT) && entries_now(&core).iter().any(|entry|
        entry.parts.iter().any(|part| matches!(part, MessagePart::Error { .. }))), "errored turn").await;
    let error_id = entries_now(&core).iter().find(|entry|
        entry.parts.iter().any(|part| matches!(part, MessagePart::Error { .. }))).unwrap().id.clone();
    assert!(core.sessions.retry_errored_turn(CHAT, &error_id).await.unwrap());
    assert!(!core.sessions.retry_errored_turn(CHAT, &error_id).await.unwrap());
    wait_for(|| requests.lock().unwrap().len() == 2, "retry dispatch").await;
    let log = requests.lock().unwrap();
    assert_eq!(log[1].prompt, prompt);
    assert_eq!(log[1].attachments, ["/tmp/picture.png"]);
    drop(log);
    core.shutdown().await;
}

#[tokio::test]
async fn retry_errored_turn_refuses_live_run() {
    let tmp = tempfile::tempdir().unwrap();
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(RestartInterruptedHarness));
    let core = EngineCore::assemble(&tmp.path().join("data"), Arc::new(registry), HarnessId::Mock, None).unwrap();
    pre_title(&core);
    queue_run(&core, "running", "/tmp", "running-user");
    wait_for(|| core.sessions.has_live_run(CHAT), "live run").await;
    assert!(!core.sessions.retry_errored_turn(CHAT, "old-error").await.unwrap());
    core.shutdown().await;
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // test-only; holding the guard across the await is intended
async fn retry_falls_back_to_fresh_when_saved_session_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let requests: RequestLog = Arc::new(Mutex::new(Vec::new()));
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(ResumeRejectingHarness { requests: requests.clone() }));
    let core = EngineCore::assemble(&tmp.path().join("data"), Arc::new(registry), HarnessId::Mock, None).unwrap();
    pre_title(&core);
    queue_run(&core, "first", "/tmp", "first-user");
    wait_for(|| complete_assistant_count(&core) == 1 && !core.sessions.has_live_run(CHAT), "first turn").await;
    queue_run(&core, "retry this", "/tmp", "second-user");
    wait_for(|| !core.sessions.has_live_run(CHAT) && entries_now(&core).iter().any(|entry|
        entry.parts.iter().any(|part| matches!(part, MessagePart::Error { .. }))), "failed turn").await;
    let error_id = entries_now(&core).iter().rev().find(|entry|
        entry.parts.iter().any(|part| matches!(part, MessagePart::Error { .. }))).unwrap().id.clone();
    assert!(core.sessions.retry_errored_turn(CHAT, &error_id).await.unwrap());
    wait_for(|| requests.lock().unwrap().len() >= 4, "fresh retry").await;
    let log = requests.lock().unwrap();
    assert_eq!(log[2].resume.as_deref(), Some("saved-session"));
    assert_eq!(log[3].resume, None);
    assert_eq!(log[3].prompt, "retry this");
    drop(log);
    core.shutdown().await;
}

/// Cursor as it behaves once its stored agent is gone: the first run answers,
/// a resume of that agent dies at startup with the SDK's `Agent <id> not
/// found`, and a fresh agent answers.
struct CursorAgentGoneHarness {
    requests: RequestLog,
    /// The agent id the refusal names; the resumed id when `None`.
    reported: Option<&'static str>,
    /// The fresh agent also fails to start.
    fresh_fails: bool,
}

#[async_trait]
impl Harness for CursorAgentGoneHarness {
    fn id(&self) -> HarnessId { HarnessId::Cursor }
    fn display_name(&self) -> &str { "Cursor agent gone" }
    fn supports_steering(&self) -> bool { false }
    fn steering_mode(&self) -> SteeringMode { SteeringMode::TurnBoundary }
    fn reasoning_levels(&self) -> &[ReasoningLevel] { &[] }
    async fn models(&self) -> Result<Vec<Model>, HarnessError> { Ok(vec![]) }
    async fn run(&self, request: RunRequest, _: RunControls) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        let call = { let mut requests = self.requests.lock().unwrap(); requests.push(request.clone()); requests.len() };
        let mut events = Vec::new();
        if let Some(resume) = request.resume.as_deref() {
            events.push(Ok(AgentEvent::Done {
                status: DoneStatus::Errored, result: None, session_id: None,
                error: Some(format!("cursor agent failed to start: Agent {} not found", self.reported.unwrap_or(resume))),
            }));
        } else if call > 1 && self.fresh_fails {
            events.push(Ok(AgentEvent::Done { status: DoneStatus::Errored, result: None, session_id: None, error: Some("service overloaded".into()) }));
        } else {
            let session_id = format!("cursor-agent-{call}");
            events.push(Ok(AgentEvent::SessionStarted { harness: HarnessId::Cursor, model: "auto".into(), tools: vec![], cwd: request.cwd, session_id: session_id.clone(), assistant_message_id: format!("assistant-{call}"), chat_id: None, space_id: None }));
            events.push(Ok(AgentEvent::TextDelta { text: "answer".into() }));
            events.push(Ok(AgentEvent::Done { status: DoneStatus::Completed, result: None, error: None, session_id: Some(session_id) }));
        }
        Ok(futures::stream::iter(events).boxed())
    }
}

/// A message sent to a Cursor chat whose stored agent no longer exists is
/// answered by a fresh agent, with no error and no second click: the user's
/// text and the earlier user messages reach it, and the new id is stored.
#[tokio::test]
async fn cursor_chat_whose_agent_is_gone_continues_in_a_fresh_agent() {
    let tmp = tempfile::tempdir().unwrap();
    let requests: RequestLog = Arc::new(Mutex::new(Vec::new()));
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(CursorAgentGoneHarness { requests: requests.clone(), reported: None, fresh_fails: false }));
    let core = EngineCore::assemble(&tmp.path().join("data"), Arc::new(registry), HarnessId::Cursor, None).unwrap();
    pre_title(&core);
    queue_run(&core, "first", "/tmp", "first-user");
    wait_for(|| complete_assistant_count(&core) == 1 && !core.sessions.has_live_run(CHAT), "first turn").await;
    assert_eq!(stored_harness_session(&core).map(|(id, _)| id).as_deref(), Some("cursor-agent-1"));

    queue_run(&core, "after the agent vanished", "/tmp", "second-user");
    wait_for(|| complete_assistant_count(&core) == 2 && !core.sessions.has_live_run(CHAT), "fresh agent answers").await;
    {
        let log = requests.lock().unwrap();
        assert_eq!(log.len(), 3, "one resume that is refused, one fresh run, no same-id startup retry");
        assert_eq!(log[1].resume.as_deref(), Some("cursor-agent-1"));
        assert_eq!(log[2].resume, None);
        assert!(log[2].prompt.contains("after the agent vanished"), "{}", log[2].prompt);
        assert!(log[2].prompt.contains("first"), "earlier user messages are replayed: {}", log[2].prompt);
        assert!(!log[2].prompt.contains("Mast system message"), "the notice is for the user, not the agent: {}", log[2].prompt);
    }
    assert!(!entries_now(&core).iter().any(|entry| entry.parts.iter().any(|part| matches!(part, MessagePart::Error { .. }))),
        "the refusal is not shown as a failed turn");
    // One notice says the agent was replaced, between the message and the answer.
    let entries = entries_now(&core);
    let notices: Vec<usize> = entries.iter().enumerate()
        .filter(|(_, entry)| entry.role == MessageRole::System).map(|(ix, _)| ix).collect();
    assert_eq!(notices.len(), 1, "{entries:?}");
    let position = |id: &str| entries.iter().position(|entry| entry.id == id).unwrap();
    assert!(position("second-user") < notices[0]);
    assert!(entries[notices[0] + 1..].iter().any(|entry| entry.role == MessageRole::Assistant));
    let notice = entries[notices[0]].parts.iter().find_map(|part| match part {
        MessagePart::Text { text, .. } => Some(text.clone()), _ => None }).unwrap();
    assert!(notice.contains("started a new Cursor agent"), "{notice}");
    assert_eq!(stored_harness_session(&core).map(|(id, _)| id).as_deref(), Some("cursor-agent-3"));
    core.shutdown().await;
}

/// The fresh agent is tried once: if it fails too, the user sees that error
/// and the turn can be retried by hand. Nothing loops.
#[tokio::test]
async fn cursor_agent_gone_then_fresh_agent_failing_is_tried_once_and_shown() {
    let tmp = tempfile::tempdir().unwrap();
    let requests: RequestLog = Arc::new(Mutex::new(Vec::new()));
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(CursorAgentGoneHarness { requests: requests.clone(), reported: None, fresh_fails: true }));
    let core = EngineCore::assemble(&tmp.path().join("data"), Arc::new(registry), HarnessId::Cursor, None).unwrap();
    pre_title(&core);
    queue_run(&core, "first", "/tmp", "first-user");
    wait_for(|| complete_assistant_count(&core) == 1 && !core.sessions.has_live_run(CHAT), "first turn").await;
    queue_run(&core, "second", "/tmp", "second-user");
    wait_for(|| !core.sessions.has_live_run(CHAT) && requests.lock().unwrap().len() >= 3 && entries_now(&core).iter().any(|entry|
        entry.parts.iter().any(|part| matches!(part, MessagePart::Error { message, .. } if message.contains("service overloaded")))), "fresh failure shown").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(requests.lock().unwrap().len(), 3, "the refused resume and one fresh agent, nothing more");
    core.shutdown().await;
}

/// A refusal that names some other agent is not this chat's agent going
/// missing: it is not replaced behind the user's back.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // test-only; holding the guard across the await is intended
async fn cursor_refusal_naming_another_agent_does_not_start_a_fresh_one() {
    let tmp = tempfile::tempdir().unwrap();
    let requests: RequestLog = Arc::new(Mutex::new(Vec::new()));
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(CursorAgentGoneHarness { requests: requests.clone(), reported: Some("some-subagent"), fresh_fails: false }));
    let core = EngineCore::assemble(&tmp.path().join("data"), Arc::new(registry), HarnessId::Cursor, None).unwrap();
    pre_title(&core);
    queue_run(&core, "first", "/tmp", "first-user");
    wait_for(|| complete_assistant_count(&core) == 1 && !core.sessions.has_live_run(CHAT), "first turn").await;
    queue_run(&core, "second", "/tmp", "second-user");
    wait_for(|| !core.sessions.has_live_run(CHAT) && entries_now(&core).iter().any(|entry|
        entry.parts.iter().any(|part| matches!(part, MessagePart::Error { .. }))), "refusal shown").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let log = requests.lock().unwrap();
    assert!(log.iter().skip(1).all(|request| request.resume.as_deref() == Some("cursor-agent-1")),
        "no fresh agent was started: {:?}", log.iter().map(|r| r.resume.clone()).collect::<Vec<_>>());
    drop(log);
    assert!(!entries_now(&core).iter().any(|entry| entry.role == MessageRole::System));
    assert_eq!(stored_harness_session(&core).map(|(id, _)| id).as_deref(), Some("cursor-agent-1"));
    core.shutdown().await;
}

#[tokio::test]
async fn repeated_command_identity_dispatches_only_once() {
    let tmp = tempfile::tempdir().unwrap();
    let requests: RequestLog = Arc::new(Mutex::new(Vec::new()));
    let core = assemble(&tmp.path().join("data"), RecordingHarness {
        requests: requests.clone(), session_id: "command-session".into(), fail_starts: Default::default(),
    });
    pre_title(&core);
    let command = SessionCommandPayload::Run {
        request: run_request("one send", "/tmp"), message_id: "message-id".into(),
    };
    for _ in 0..2 {
        core.doc_host.queue_command_with_transfers_and_id(CHAT, "command-id", command.clone(), Vec::new()).unwrap();
    }
    wait_for(|| complete_assistant_count(&core) == 1, "command completion").await;
    assert_eq!(requests.lock().unwrap().len(), 1);
    core.shutdown().await;
}

#[tokio::test]
async fn repeated_queue_identity_adds_one_message() {
    let tmp = tempfile::tempdir().unwrap();
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(RestartInterruptedHarness));
    let core = EngineCore::assemble(&tmp.path().join("data"), Arc::new(registry), HarnessId::Mock, None).unwrap();
    pre_title(&core);
    queue_run(&core, "running", "/tmp", "running-user");
    wait_for(|| core.sessions.has_live_run(CHAT), "live run").await;
    for _ in 0..2 {
        core.doc_host.queue_message_with_id(CHAT, "queued-id", "queued once", Vec::new(), true).await.unwrap();
    }
    let queue = core.doc_host.open(CHAT).unwrap().doc().read_queue().unwrap();
    assert_eq!(queue.iter().filter(|item| item.id == "queued-id").count(), 1);
    core.shutdown().await;
}

/// One full turn in a fresh engine over `dir`, then graceful shutdown — the
/// "before restart" phase shared by the tests below.
async fn run_one_turn_and_shutdown(dir: &std::path::Path, requests: &RequestLog, session: &str) {
    let core = assemble(
        dir,
        RecordingHarness {
            requests: requests.clone(),
            session_id: session.into(),
            fail_starts: Default::default(),
        },
    );
    pre_title(&core);
    queue_run(
        &core,
        "remember the codeword PINEAPPLE",
        "/tmp",
        "msg-user-1",
    );
    wait_for(
        || complete_assistant_count(&core) == 1,
        "first turn to complete",
    )
    .await;
    core.shutdown().await;
    drop(core);
}

#[tokio::test]
async fn restart_roundtrip_restores_chats_transcript_and_resume() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    let requests: RequestLog = Arc::new(Mutex::new(Vec::new()));

    run_one_turn_and_shutdown(&dir, &requests, "hs-restart-1").await;
    assert_eq!(
        requests.lock().unwrap()[0].resume,
        None,
        "a chat's first run must start a fresh harness session"
    );

    // Relaunch over the same data dir (the embedded-engine restart path).
    let core = assemble(
        &dir,
        RecordingHarness {
            requests: requests.clone(),
            session_id: "hs-restart-2".into(),
            fail_starts: Default::default(),
        },
    );

    // Sidebar state survived: the chat row is back with its cwd, preview, and
    // the stored harness session (cwd-scoped).
    let chats = core.workspace.read_chats().expect("read chats");
    assert_eq!(chats.len(), 1, "chat row survives restart: {chats:#?}");
    assert_eq!(chats[0].id, CHAT);
    assert_eq!(chats[0].cwd.as_deref(), Some("/tmp"));
    assert!(chats[0].last_message_preview.is_some());
    assert_eq!(
        stored_harness_session(&core),
        Some(("hs-restart-1".into(), Some("/tmp".into())))
    );

    // Transcript survived: user + completed assistant entry, texts intact.
    let entries = entries_now(&core);
    assert_eq!(
        entries.len(),
        2,
        "transcript survives restart: {entries:#?}"
    );
    assert_eq!(entries[0].id, "msg-user-1");
    assert_eq!(entries[0].role, MessageRole::User);
    assert_eq!(entries[1].role, MessageRole::Assistant);
    assert_eq!(entries[1].status, Some(MessageStatus::Complete));
    assert!(matches!(
        &entries[1].parts[0],
        MessagePart::Text { text, .. } if text.contains("PINEAPPLE")
    ));

    // The next run resumes the SAME harness conversation: the engine injects
    // the stored session id even though the caller sent `resume: None`.
    queue_run(&core, "what was the codeword?", "/tmp", "msg-user-2");
    wait_for(
        || complete_assistant_count(&core) == 2,
        "second turn to complete",
    )
    .await;
    {
        let log = requests.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(
            log[1].resume.as_deref(),
            Some("hs-restart-1"),
            "post-restart dispatch must resume the stored harness session"
        );
    }
    // The fresh turn's session id replaces the stored one.
    assert_eq!(
        stored_harness_session(&core),
        Some(("hs-restart-2".into(), Some("/tmp".into())))
    );
    core.shutdown().await;
}

#[tokio::test]
async fn completed_journal_tail_repairs_user_only_transcript_once() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");

    // Persist the exact on-disk shape seen after the regression: the user row
    // made the doc, while the provider's full completed assistant response
    // made only the append-only run journal.
    {
        let core = assemble(
            &dir,
            RecordingHarness {
                requests: Default::default(),
                session_id: "unused".into(),
                fail_starts: Default::default(),
            },
        );
        pre_title(&core);
        core.doc_host
            .open(CHAT)
            .unwrap()
            .write_user_message("lost-tail-user", "answer this", 1)
            .unwrap();
        core.shutdown().await;
    }
    let journal = RunJournal::open(dir.join("orgs/dev-org/dev-user/journals")).unwrap();
    for event in [
        AgentEvent::SessionStarted {
            harness: HarnessId::Mock,
            model: "mock-1".into(),
            tools: vec![],
            cwd: "/tmp".into(),
            session_id: "hs-lost-tail".into(),
            assistant_message_id: "provider-start".into(),
            chat_id: None,
            space_id: None,
        },
        AgentEvent::TextDelta {
            text: "the durable ".into(),
        },
        AgentEvent::TextDelta {
            text: "answer".into(),
        },
        AgentEvent::AssistantMessageCompleted {
            assistant_message_id: "provider-final".into(),
        },
        AgentEvent::Done {
            status: DoneStatus::Completed,
            result: None,
            error: None,
            session_id: Some("hs-lost-tail".into()),
        },
    ] {
        journal.append(CHAT, &event).unwrap();
    }
    drop(journal);

    // A normal boot runs stale-import sync first and then the journal-tail
    // repair. The answer must return without a prompt, resume, or user action.
    let core = assemble(
        &dir,
        RecordingHarness {
            requests: Default::default(),
            session_id: "unused".into(),
            fail_starts: Default::default(),
        },
    );
    wait_for(
        || complete_assistant_count(&core) == 1,
        "completed journal tail recovery",
    )
    .await;
    let entries = entries_now(&core);
    assert_eq!(entries.len(), 2, "one user and one recovered assistant");
    assert_eq!(entries[1].id, "provider-final");
    assert_eq!(entries[1].status, Some(MessageStatus::Complete));
    assert!(matches!(
        &entries[1].parts[..],
        [MessagePart::Text { text, .. }] if text == "the durable answer"
    ));
    assert_eq!(
        core.sessions.recover_completed_tails().unwrap(),
        0,
        "a second sweep must not duplicate the repaired assistant"
    );
    core.shutdown().await;
    drop(core);

    let core = assemble(
        &dir,
        RecordingHarness {
            requests: Default::default(),
            session_id: "unused".into(),
            fail_starts: Default::default(),
        },
    );
    assert_eq!(complete_assistant_count(&core), 1);
    assert_eq!(
        entries_now(&core).len(),
        2,
        "repair survives another restart"
    );
    core.shutdown().await;
}

#[tokio::test]
async fn kill_crash_recovers_resume_from_journal_and_stamps_aborted() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    std::fs::create_dir_all(&dir).unwrap();
    // Pin the device id so the manufactured streaming entry counts as OURS.
    std::fs::write(dir.join("device-id"), "dev-crash").unwrap();

    // Manufacture the on-disk state a kill -9 mid-run leaves behind:
    // - a chat doc snapshot whose assistant entry is still `streaming`;
    // - a journal whose last event is NOT `Done` (run died mid-stream), holding
    //   the only copy of the harness session id (the debounced workspace-row
    //   write never landed).
    {
        let store = DocsStore::open(dir.join("orgs/dev-org/dev-user")).unwrap();
        let doc = SessionDoc::init(CHAT).unwrap();
        doc.push_message(&SessionMessageEntry {
            id: "msg-user-1".into(),
            role: MessageRole::User,
            parts: vec![MessagePart::Text {
                id: "t0".into(),
                text: "long task".into(),
            }],
            created_at: 1,
            device_id: "dev-crash".into(),
            status: Some(MessageStatus::Complete),
            continuation_of: None,
        })
        .unwrap();
        doc.push_message(&SessionMessageEntry {
            id: "msg-assistant-1".into(),
            role: MessageRole::Assistant,
            parts: vec![MessagePart::Text {
                id: "t0".into(),
                text: "partial…".into(),
            }],
            created_at: 2,
            device_id: "dev-crash".into(),
            status: Some(MessageStatus::Streaming),
            continuation_of: None,
        })
        .unwrap();
        store
            .save_snapshot(CHAT, &doc.export_snapshot().unwrap())
            .unwrap();

        let journal = RunJournal::open(dir.join("orgs/dev-org/dev-user/journals")).unwrap();
        journal
            .append(
                CHAT,
                &AgentEvent::SessionStarted {
                    harness: HarnessId::Mock,
                    model: "mock-1".into(),
                    tools: vec![],
                    cwd: "/tmp".into(),
                    session_id: "hs-crash".into(),
                    assistant_message_id: "msg-assistant-1".into(),
                    chat_id: None,
                    space_id: None,
                },
            )
            .unwrap();
        journal
            .append(
                CHAT,
                &AgentEvent::TextDelta {
                    text: "partial…".into(),
                },
            )
            .unwrap();
    }

    let requests: RequestLog = Arc::new(Mutex::new(Vec::new()));
    let core = assemble(
        &dir,
        RecordingHarness {
            requests: requests.clone(),
            session_id: "hs-after-crash".into(),
            fail_starts: Default::default(),
        },
    );
    assert_eq!(core.device_id, "dev-crash");

    // Boot recovery stamped the abandoned streaming entry `aborted` …
    let entries = entries_now(&core);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1].status, Some(MessageStatus::Aborted));
    // … and closed the stale journal with a synthetic Done.
    let journal = RunJournal::open(dir.join("orgs/dev-org/dev-user/journals")).unwrap();
    assert!(matches!(
        journal.last_event(CHAT).unwrap(),
        Some((_, AgentEvent::Done { .. }))
    ));

    // The next run resumes the crashed conversation: the session id was
    // recovered from the journal (its only surviving home).
    pre_title(&core);
    queue_run(&core, "keep going", "/tmp", "msg-user-2");
    wait_for(
        || complete_assistant_count(&core) == 1,
        "post-crash turn to complete",
    )
    .await;
    assert_eq!(
        requests.lock().unwrap()[0].resume.as_deref(),
        Some("hs-crash"),
        "journal-recovered session id must ride the next dispatch"
    );
    core.shutdown().await;
}

/// A harness whose stream stays OPEN after each turn's Done, serving follow-up
/// turns from the steering mailbox — the persistent-session shape (codex; and
/// claude's stream-json stdin). Counts `run()` calls to prove the engine
/// reuses one child across turns instead of respawning.
struct PersistentHarness {
    runs_started: Arc<Mutex<usize>>,
}

#[async_trait]
impl Harness for PersistentHarness {
    fn id(&self) -> HarnessId {
        HarnessId::Mock
    }
    fn display_name(&self) -> &str {
        "Persistent"
    }
    fn supports_steering(&self) -> bool {
        true
    }
    fn steering_mode(&self) -> SteeringMode {
        SteeringMode::StepBoundary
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
        controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        *self.runs_started.lock().unwrap() += 1;
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<AgentEvent, HarnessError>>(32);
        let mut steering = controls.steering;
        tokio::spawn(async move {
            let turn = |n: usize, prompt: &str| {
                vec![
                    AgentEvent::TextDelta {
                        text: format!("turn {n} ack: {prompt}"),
                    },
                    AgentEvent::Done {
                        status: DoneStatus::Completed,
                        result: None,
                        error: None,
                        session_id: Some("hs-persist".into()),
                    },
                ]
            };
            let first = vec![AgentEvent::SessionStarted {
                harness: HarnessId::Mock,
                model: "mock-1".into(),
                tools: vec![],
                cwd: "/tmp".into(),
                session_id: "hs-persist".into(),
                assistant_message_id: "a-1".into(),
                chat_id: None,
                space_id: None,
            }];
            for ev in first.into_iter().chain(turn(1, "first")) {
                if tx.send(Ok(ev)).await.is_err() {
                    return;
                }
            }
            // Parked: serve follow-up turns from the mailbox until the
            // engine hangs up (idle reap / interrupt / shutdown).
            let mut n = 1usize;
            while let Some(steer) = steering.recv().await {
                n += 1;
                let boundary = AgentEvent::Steered {
                    assistant_message_id: None,
                    next_assistant_message_id: steer.message_id.map(|id| format!("a-{id}")),
                };
                if tx.send(Ok(boundary)).await.is_err() {
                    return;
                }
                for ev in turn(n, &steer.prompt) {
                    if tx.send(Ok(ev)).await.is_err() {
                        return;
                    }
                }
            }
        });
        Ok(futures::stream::unfold(
            rx,
            |mut rx| async move { rx.recv().await.map(|ev| (ev, rx)) },
        )
        .boxed())
    }
}

#[tokio::test]
async fn persistent_session_serves_multiple_turns_on_one_child() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    std::fs::create_dir_all(&dir).unwrap();

    let runs_started = Arc::new(Mutex::new(0usize));
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(PersistentHarness {
        runs_started: runs_started.clone(),
    }));
    let core = EngineCore::assemble(&dir, Arc::new(registry), HarnessId::Mock, None)
        .expect("engine core assembles");
    pre_title(&core);

    queue_run(&core, "first", "/tmp", "msg-user-1");
    wait_for(
        || complete_assistant_count(&core) == 1,
        "first turn to complete",
    )
    .await;

    // The session PARKS (zeron runsBySession): the second message routes into
    // the live child instead of spawning a new one.
    queue_run(&core, "second", "/tmp", "msg-user-2");
    wait_for(
        || complete_assistant_count(&core) == 2,
        "second turn to complete on the same child",
    )
    .await;

    assert_eq!(
        *runs_started.lock().unwrap(),
        1,
        "one harness child must serve both turns"
    );
    let entries = entries_now(&core);
    assert_eq!(
        entries
            .iter()
            .filter(|e| e.role == MessageRole::User)
            .count(),
        2
    );
    core.shutdown().await;
}

/// Manufacture a kill -9 mid-turn a minute ago (inside the 12h revival
/// window) under `dir`, with `attempts` revivals already spent.
fn seed_fresh_crash(dir: &std::path::Path, attempts: u32) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("device-id"), "dev-crash").unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    {
        let store = DocsStore::open(dir.join("orgs/dev-org/dev-user")).unwrap();
        let doc = SessionDoc::init(CHAT).unwrap();
        doc.push_message(&SessionMessageEntry {
            id: "msg-user-1".into(),
            role: MessageRole::User,
            parts: vec![MessagePart::Text {
                id: "t0".into(),
                text: "long task".into(),
            }],
            created_at: now - 60_000,
            device_id: "dev-crash".into(),
            status: Some(MessageStatus::Complete),
            continuation_of: None,
        })
        .unwrap();
        doc.push_message(&SessionMessageEntry {
            id: "msg-assistant-1".into(),
            role: MessageRole::Assistant,
            parts: vec![MessagePart::Text {
                id: "t0".into(),
                text: "partial…".into(),
            }],
            created_at: now - 30_000,
            device_id: "dev-crash".into(),
            status: Some(MessageStatus::Streaming),
            continuation_of: None,
        })
        .unwrap();
        store
            .save_snapshot(CHAT, &doc.export_snapshot().unwrap())
            .unwrap();

        let journal = RunJournal::open(dir.join("orgs/dev-org/dev-user/journals")).unwrap();
        journal
            .append(
                CHAT,
                &AgentEvent::SessionStarted {
                    harness: HarnessId::Mock,
                    model: "mock-1".into(),
                    tools: vec![],
                    cwd: "/tmp".into(),
                    session_id: "hs-crash".into(),
                    assistant_message_id: "msg-assistant-1".into(),
                    chat_id: None,
                    space_id: None,
                },
            )
            .unwrap();
        journal
            .append(
                CHAT,
                &AgentEvent::TextDelta {
                    text: "partial…".into(),
                },
            )
            .unwrap();
        for _ in 0..attempts {
            journal.note_resume_attempt(CHAT);
        }
    }
}

#[tokio::test]
async fn exhausted_revivals_are_recorded_and_resumed_on_demand() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    seed_fresh_crash(&dir, 3);
    let requests: RequestLog = Arc::new(Mutex::new(Vec::new()));
    let core = assemble(
        &dir,
        RecordingHarness {
            requests: requests.clone(),
            session_id: "hs-after-crash".into(),
            fail_starts: Default::default(),
        },
    );
    let ledger = core.sessions.interrupted_runs();
    assert_eq!(ledger.len(), 1);
    assert_eq!(ledger[0].chat_id, CHAT);
    assert_eq!(ledger[0].outcome, mast_proto::InterruptedOutcome::Exhausted);
    assert!(
        requests.lock().unwrap().iter().all(|r| r.prompt != "long task"),
        "an exhausted budget is not auto-resumed"
    );

    // One click re-sends the last message and clears the entry once it completes.
    assert!(core.sessions.resume_interrupted(CHAT));
    wait_for(
        || complete_assistant_count(&core) == 1,
        "the manually resumed turn to complete",
    )
    .await;
    assert!(requests.lock().unwrap().iter().any(|r| r.prompt == "long task"));
    wait_for(
        || core.sessions.interrupted_runs().is_empty(),
        "the ledger entry to clear on completion",
    )
    .await;
    core.shutdown().await;
}

#[tokio::test]
async fn dismissing_an_interrupted_run_clears_it_without_resuming() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    seed_fresh_crash(&dir, 3);
    let requests: RequestLog = Arc::new(Mutex::new(Vec::new()));
    let core = assemble(
        &dir,
        RecordingHarness {
            requests: requests.clone(),
            session_id: "hs-after-crash".into(),
            fail_starts: Default::default(),
        },
    );
    assert_eq!(core.sessions.interrupted_runs().len(), 1);
    core.sessions.dismiss_interrupted(CHAT);
    assert!(core.sessions.interrupted_runs().is_empty());
    assert!(!core.sessions.resume_interrupted("no-such-chat"));
    core.shutdown().await;
}

#[tokio::test]
async fn fresh_crash_auto_resumes_and_notes_the_interruption() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("device-id"), "dev-crash").unwrap();

    // Same manufactured kill -9 state as above, but FRESH: the streaming entry
    // crashed moments ago, inside the 12h revival window.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    {
        let store = DocsStore::open(dir.join("orgs/dev-org/dev-user")).unwrap();
        let doc = SessionDoc::init(CHAT).unwrap();
        doc.push_message(&SessionMessageEntry {
            id: "msg-user-1".into(),
            role: MessageRole::User,
            parts: vec![MessagePart::Text {
                id: "t0".into(),
                text: "long task".into(),
            }],
            created_at: now - 60_000,
            device_id: "dev-crash".into(),
            status: Some(MessageStatus::Complete),
            continuation_of: None,
        })
        .unwrap();
        doc.push_message(&SessionMessageEntry {
            id: "msg-assistant-1".into(),
            role: MessageRole::Assistant,
            parts: vec![MessagePart::Text {
                id: "t0".into(),
                text: "partial…".into(),
            }],
            created_at: now - 30_000,
            device_id: "dev-crash".into(),
            status: Some(MessageStatus::Streaming),
            continuation_of: None,
        })
        .unwrap();
        store
            .save_snapshot(CHAT, &doc.export_snapshot().unwrap())
            .unwrap();

        let journal = RunJournal::open(dir.join("orgs/dev-org/dev-user/journals")).unwrap();
        journal
            .append(
                CHAT,
                &AgentEvent::SessionStarted {
                    harness: HarnessId::Mock,
                    model: "mock-1".into(),
                    tools: vec![],
                    cwd: "/tmp".into(),
                    session_id: "hs-crash".into(),
                    assistant_message_id: "msg-assistant-1".into(),
                    chat_id: None,
                    space_id: None,
                },
            )
            .unwrap();
        journal
            .append(
                CHAT,
                &AgentEvent::TextDelta {
                    text: "partial…".into(),
                },
            )
            .unwrap();
    }

    let requests: RequestLog = Arc::new(Mutex::new(Vec::new()));
    let core = assemble(
        &dir,
        RecordingHarness {
            requests: requests.clone(),
            session_id: "hs-after-crash".into(),
            fail_starts: Default::default(),
        },
    );

    // The run is PICKED BACK UP without any user action (zeron: "not just
    // eulogized"): recovery re-dispatches the crashed prompt itself.
    wait_for(
        || complete_assistant_count(&core) == 1,
        "auto-resumed turn to complete",
    )
    .await;

    let entries = entries_now(&core);
    // The aborted entry SAYS why it ended — and that the run is resuming.
    let aborted = entries
        .iter()
        .find(|e| e.status == Some(MessageStatus::Aborted))
        .expect("crashed entry stays, stamped aborted");
    assert!(
        aborted.parts.iter().any(|p| matches!(
            p,
            MessagePart::Error { message, .. }
                if message.contains("engine restart") && message.contains("resuming")
        )),
        "aborted entry carries the visible interruption note"
    );
    // Re-dispatch reuses the original user message id — never a duplicate.
    assert_eq!(
        entries
            .iter()
            .filter(|e| e.role == MessageRole::User)
            .count(),
        1
    );
    // The revived run continues the journal-recovered harness conversation.
    // (An auto-title request may precede it — titling fires at dispatch.)
    let recorded = requests.lock().unwrap().clone();
    let revived = recorded
        .iter()
        .find(|r| r.prompt == "long task")
        .expect("auto-resumed dispatch reached the harness");
    assert_eq!(
        revived.resume.as_deref(),
        Some("hs-crash"),
        "auto-resume must reattach the crashed harness session"
    );
    core.shutdown().await;
}

#[tokio::test]
async fn graceful_shutdown_mid_turn_marks_and_resumes_on_boot() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    let journals = dir.join("orgs/dev-org/dev-user/journals");

    {
        let registry = HarnessRegistry::new();
        registry.register(Arc::new(RestartInterruptedHarness));
        let core = EngineCore::assemble(&dir, Arc::new(registry), HarnessId::Mock, None)
            .expect("engine core assembles");
        pre_title(&core);
        queue_run(
            &core,
            "finish this after the app restarts",
            "/tmp",
            "msg-user-graceful-live",
        );
        wait_for(
            || {
                entries_now(&core).iter().any(|entry| {
                    entry.role == MessageRole::Assistant
                        && entry.status == Some(MessageStatus::Streaming)
                })
            },
            "the turn to be in flight before shutdown",
        )
        .await;
        core.shutdown().await;
    }

    let journal = RunJournal::open(&journals).unwrap();
    assert!(
        journal.graceful_restart_marked(CHAT),
        "shutdown records that its interruption should resume"
    );
    assert!(
        journal.stale_sessions().unwrap().is_empty(),
        "graceful shutdown leaves a terminal interrupted Done"
    );

    let requests: RequestLog = Arc::new(Mutex::new(Vec::new()));
    let core = assemble(
        &dir,
        RecordingHarness {
            requests: requests.clone(),
            session_id: "hs-after-graceful-live".into(),
            fail_starts: Default::default(),
        },
    );
    wait_for(
        || complete_assistant_count(&core) == 1,
        "the gracefully interrupted live turn to resume",
    )
    .await;

    let recorded = requests.lock().unwrap().clone();
    let resumed = recorded
        .iter()
        .find(|request| request.prompt == "finish this after the app restarts")
        .expect("boot recovery re-dispatched the interrupted prompt");
    assert_eq!(
        resumed.resume.as_deref(),
        Some("hs-before-graceful-restart")
    );
    assert!(!journal.graceful_restart_marked(CHAT));
    wait_for(
        || journal.interrupted_runs().is_empty(),
        "the resumed turn's ledger entry to clear",
    )
    .await;
    core.shutdown().await;
}

#[tokio::test]
async fn resume_is_cwd_scoped() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    let requests: RequestLog = Arc::new(Mutex::new(Vec::new()));

    run_one_turn_and_shutdown(&dir, &requests, "hs-cwd-1").await;

    let core = assemble(
        &dir,
        RecordingHarness {
            requests: requests.clone(),
            session_id: "hs-cwd-2".into(),
            fail_starts: Default::default(),
        },
    );
    // Same chat, different launch directory: claude session stores are keyed
    // by cwd, so the stored id must NOT be injected.
    queue_run(
        &core,
        "now from another project",
        "/elsewhere",
        "msg-user-2",
    );
    wait_for(
        || complete_assistant_count(&core) == 2,
        "cross-cwd turn to complete",
    )
    .await;
    assert_eq!(
        requests.lock().unwrap()[1].resume,
        None,
        "a session created under /tmp must not resume from /elsewhere"
    );
    core.shutdown().await;
}

#[tokio::test]
async fn startup_crash_retries_once_with_resume_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    let requests: RequestLog = Arc::new(Mutex::new(Vec::new()));

    run_one_turn_and_shutdown(&dir, &requests, "hs-live").await;

    // Relaunch with a harness whose child dies at startup ONCE (a transient
    // spawn blip). Since the ACP conversion a stale id falls back inside the
    // harness (`session/load` → `session/new`), so a startup death never
    // indicts the stored id: the retry must carry the SAME session id, not
    // start fresh — and never tombstone it.
    let core = assemble(
        &dir,
        RecordingHarness {
            requests: requests.clone(),
            session_id: "hs-next".into(),
            fail_starts: Arc::new(Mutex::new(1)),
        },
    );
    queue_run(&core, "second turn", "/tmp", "msg-user-2");
    wait_for(
        || complete_assistant_count(&core) == 2,
        "retried turn to complete",
    )
    .await;

    // The crashed attempt, then exactly one retry — resume kept both times.
    {
        let log = requests.lock().unwrap();
        assert_eq!(log.len(), 3, "one crashed attempt + one retry");
        assert_eq!(log[1].resume.as_deref(), Some("hs-live"));
        assert_eq!(
            log[2].resume.as_deref(),
            Some("hs-live"),
            "the retry must keep the stored conversation"
        );
        assert_eq!(log[2].prompt, "second turn");
    }
    // The retry reused the same user entry — no duplicates, no error turn.
    let entries = entries_now(&core);
    let users: Vec<_> = entries
        .iter()
        .filter(|e| e.role == MessageRole::User)
        .collect();
    assert_eq!(users.len(), 2, "retry must not duplicate the user entry");
    assert_eq!(entries.len(), 4, "user+assistant per turn: {entries:#?}");
    // The successful turn's session id replaces the stored one as usual.
    assert_eq!(
        stored_harness_session(&core),
        Some(("hs-next".into(), Some("/tmp".into())))
    );
    core.shutdown().await;
}

#[tokio::test]
async fn persistent_startup_crash_keeps_stored_session_id() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    let requests: RequestLog = Arc::new(Mutex::new(Vec::new()));

    run_one_turn_and_shutdown(&dir, &requests, "hs-live").await;

    // A helper that is down hard: every spawn dies at startup. The old guess
    // logic read this as "bad resume id" and tombstoned a perfectly good
    // session — permanently, surviving restarts (user incident 2026-08-13).
    let core = assemble(
        &dir,
        RecordingHarness {
            requests: requests.clone(),
            session_id: "hs-unused".into(),
            fail_starts: Arc::new(Mutex::new(u32::MAX)),
        },
    );
    queue_run(&core, "second turn", "/tmp", "msg-user-2");
    // Crashed attempt + its single retry — then it must STOP (no spawn loop).
    wait_for(
        || requests.lock().unwrap().len() == 3,
        "crashed attempt and retry to be recorded",
    )
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    {
        let log = requests.lock().unwrap();
        assert_eq!(log.len(), 3, "exactly one retry, no revival loop");
        assert_eq!(log[1].resume.as_deref(), Some("hs-live"));
        assert_eq!(log[2].resume.as_deref(), Some("hs-live"));
    }
    // THE fix: the stored id survives the startup failures — the next send
    // (say, after the restart that heals the helper) resumes the same
    // conversation.
    assert_eq!(
        stored_harness_session(&core),
        Some(("hs-live".into(), Some("/tmp".into())))
    );
    core.shutdown().await;
}

/// Real-CLI proof of the whole regression fix: tell claude a codeword, restart
/// the engine (fresh `EngineCore::assemble` over the same data dir), ask for
/// the codeword back — the reply can only contain it if the second run resumed
/// the first run's harness session. Ignored by default: needs an installed,
/// authenticated `claude` CLI and spends real tokens (haiku, two tiny turns).
/// Run with: `cargo test -p mast-engine --test engine restart_resume:: -- --ignored`
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed+authenticated claude CLI; spends tokens"]
async fn real_claude_remembers_codeword_across_engine_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    let cwd = tmp.path().join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    let cwd = cwd.to_string_lossy().to_string();

    let real_request = |prompt: &str| RunRequest {
        origin: Default::default(),
        scheduled_task: None, scheduled_notion_writes: None, approval_rules: false,
        prompt: prompt.into(),
        harness: None,
        model: Some("haiku".into()),
        reasoning: None,
        model_options: Default::default(),
        cwd: cwd.clone(),
        sandbox: SandboxLevel::WorkspaceWrite,
        auto_approve: false,
        attachments: Vec::new(),
        worktree: None,
        resume: None,
        fork_from: None,
        instructions: None,
    };
    let assemble_real = || {
        EngineCore::assemble(
            &dir,
            Arc::new(mast_engine::default_registry()),
            HarnessId::ClaudeCode,
            None,
        )
        .expect("engine core assembles")
    };

    let core = assemble_real();
    pre_title(&core); // keep the auto-titler from spending a second model call
    core.doc_host
        .queue_command(
            CHAT,
            SessionCommandPayload::Run {
                request: real_request(
                    "Remember the codeword: PINEAPPLE. Reply with exactly: stored",
                ),
                message_id: "msg-user-1".into(),
            },
        )
        .expect("queue first real run");
    wait_for_within(
        || complete_assistant_count(&core) == 1,
        "first real claude turn",
        Duration::from_secs(120),
    )
    .await;
    assert!(
        stored_harness_session(&core).is_some(),
        "claude session id must be stored on the chat row"
    );
    core.shutdown().await;
    drop(core);

    // "App restart": a brand-new engine over the same data dir.
    let core = assemble_real();
    core.doc_host
        .queue_command(
            CHAT,
            SessionCommandPayload::Run {
                request: real_request(
                    "What was the codeword I told you earlier? Reply with just the codeword.",
                ),
                message_id: "msg-user-2".into(),
            },
        )
        .expect("queue second real run");
    wait_for_within(
        || complete_assistant_count(&core) == 2,
        "post-restart real claude turn",
        Duration::from_secs(120),
    )
    .await;

    let entries = entries_now(&core);
    let last_assistant_text: String = entries
        .iter()
        .rev()
        .find(|e| e.role == MessageRole::Assistant)
        .into_iter()
        .flat_map(|e| {
            e.parts.iter().filter_map(|p| match p {
                MessagePart::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
        })
        .collect();
    assert!(
        last_assistant_text.to_uppercase().contains("PINEAPPLE"),
        "post-restart reply must recall the codeword (got: {last_assistant_text:?})"
    );
    core.shutdown().await;
}

#[tokio::test]
async fn steer_after_restart_dispatches_new_turn_with_resume() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    let requests: RequestLog = Arc::new(Mutex::new(Vec::new()));

    run_one_turn_and_shutdown(&dir, &requests, "hs-steer").await;

    // Relaunch: no live run, no in-process `last_request`. A steer must fall
    // back to a new turn built from the chat's workspace row, resuming the
    // prior harness conversation.
    let core = assemble(
        &dir,
        RecordingHarness {
            requests: requests.clone(),
            session_id: "hs-steer-2".into(),
            fail_starts: Default::default(),
        },
    );
    core.doc_host
        .queue_command(
            CHAT,
            SessionCommandPayload::Steer {
                prompt: "actually, also add tests".into(),
                message_id: Some("msg-user-2".into()),
            },
        )
        .expect("queue steer command");
    wait_for(
        || complete_assistant_count(&core) == 2,
        "steer-as-new-turn to complete",
    )
    .await;

    {
        let log = requests.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(log[1].prompt, "actually, also add tests");
        assert_eq!(log[1].cwd, "/tmp", "run config rebuilt from the chat row");
        assert_eq!(
            log[1].resume.as_deref(),
            Some("hs-steer"),
            "steer-turned-run must resume the stored harness session"
        );
    }
    core.shutdown().await;
}

/// Each Run's prompt and the agent tools it was launched with (`None`: a
/// plain `run`, i.e. the harness got no `--mcp-config` / MCP server at all).
type ToolsLog = Arc<Mutex<Vec<(String, Option<AgentToolsInjection>)>>>;

/// A harness that takes agent tools (as Claude, Codex and ACP do) and
/// records whether each Run got them.
struct ToolsRecordingHarness {
    runs: ToolsLog,
}

impl ToolsRecordingHarness {
    fn completed(request: &RunRequest) -> BoxStream<'static, Result<AgentEvent, HarnessError>> {
        futures::stream::iter(vec![
            Ok(AgentEvent::SessionStarted {
                harness: HarnessId::Mock,
                model: "mock-1".into(),
                tools: vec![],
                cwd: request.cwd.clone(),
                session_id: "hs-after-restart".into(),
                assistant_message_id: "a-revived".into(),
                chat_id: None,
                space_id: None,
            }),
            Ok(AgentEvent::TextDelta { text: "resumed".into() }),
            Ok(AgentEvent::Done {
                status: DoneStatus::Completed,
                result: None,
                error: None,
                session_id: Some("hs-after-restart".into()),
            }),
        ])
        .boxed()
    }
}

#[async_trait]
impl Harness for ToolsRecordingHarness {
    fn id(&self) -> HarnessId {
        HarnessId::Mock
    }
    fn display_name(&self) -> &str {
        "Tools recording"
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
    fn supports_agent_tools(&self) -> bool {
        true
    }
    async fn run(
        &self,
        request: RunRequest,
        _controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        self.runs.lock().unwrap().push((request.prompt.clone(), None));
        Ok(Self::completed(&request))
    }
    async fn run_with_agent_tools(
        &self,
        request: RunRequest,
        _controls: RunControls,
        tools: AgentToolsInjection,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        self.runs.lock().unwrap().push((request.prompt.clone(), Some(tools)));
        Ok(Self::completed(&request))
    }
}

/// Bug 67202af1: a Space chat whose turn an engine restart interrupted is
/// revived during assembly. The revived Run must relaunch WITH the agent
/// tools (the `mast mcp` server dialing this engine's IPC port), not bare.
///
/// The restart goes through `assemble_and_serve_ipc`, the daemon's own
/// startup sequence (`Engine::run` starts only through it). The assembly step
/// keeps working until the revived Run has launched, as the daemon's
/// `assemble_runtime` does (it awaits well after boot recovery spawns the
/// revival). With the old order (assemble, then bind) the revival launches
/// before any port is bound, gets `run` instead of `run_with_agent_tools`,
/// and the `expect` below fails.
#[tokio::test]
async fn turn_revived_after_restart_keeps_agent_tools() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("device-id"), "dev-crash").unwrap();
    let space_path = tmp.path().join("project");
    std::fs::create_dir_all(&space_path).unwrap();
    let runs: ToolsLog = Arc::default();

    // Before the restart: the chat lives in a Space (agent tools are only
    // injected for Space chats), pre-titled so no title Run is recorded.
    {
        let registry = HarnessRegistry::new();
        registry.register(Arc::new(ToolsRecordingHarness { runs: runs.clone() }));
        let core = EngineCore::assemble(&dir, Arc::new(registry), HarnessId::Mock, None).unwrap();
        core.workspace
            .create_space("space-restart", &core.device_id, &space_path.to_string_lossy(), None, false)
            .unwrap();
        core.workspace
            .create_chat(CHAT, Some("space-restart"), Some(&core.device_id), None, None)
            .unwrap();
        core.workspace.rename_chat(CHAT, "Pre-titled").unwrap();
        core.shutdown().await;
    }
    // The engine dies mid-turn: a streaming entry and an open journal.
    seed_fresh_crash(&dir, 0);

    // Restart through the daemon's startup sequence.
    let served = mast_engine::assemble_and_serve_ipc(
        0,
        || {
            let runs = runs.clone();
            let dir = dir.clone();
            async move {
                let registry = HarnessRegistry::new();
                registry.register(Arc::new(ToolsRecordingHarness { runs: runs.clone() }));
                let core = EngineCore::assemble(&dir, Arc::new(registry), HarnessId::Mock, None)
                    .map_err(anyhow::Error::from)?;
                wait_for(
                    || runs.lock().unwrap().iter().any(|(prompt, _)| prompt == "long task"),
                    "the interrupted turn to be revived during assembly",
                )
                .await;
                Ok::<_, anyhow::Error>(core)
            }
        },
        |core: &EngineCore| -> Arc<dyn mast_rpc::RpcService> { core.rpc_service() },
    )
    .await
    .expect("engine assembles and serves");
    let port = served.port.expect("bound port");
    let revived = runs
        .lock()
        .unwrap()
        .iter()
        .find(|(prompt, _)| prompt == "long task")
        .cloned()
        .unwrap();
    let tools = revived
        .1
        .expect("the revived Run must relaunch with agent tools (--mcp-config), not without");
    assert_eq!(tools.server_name, "mast-agent");
    assert_eq!(tools.args, ["mcp"]);
    assert_eq!(
        tools.env.get(mast_proto::agent_tools::IPC_PORT_ENV).map(String::as_str),
        Some(port.to_string().as_str()),
        "the injected server must dial the port this engine bound"
    );
    assert!(tools.env.contains_key(mast_proto::agent_tools::TOKEN_ENV));
    served.server.abort();
    served.assembled.shutdown().await;
}
