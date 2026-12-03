//! Archive / interrupt vs Claude Code Monitors and background wakes
//! (friction 59b3f78c: an archived chat woke from a leftover Monitor and
//! restarted old build steps).
//!
//! A parked persistent session whose background task finishes streams
//! self-continued output. For an ARCHIVED chat that output must never start a
//! turn, and archive / explicit interrupt must end the child (which owns the
//! Monitors). A normal wake on a live chat still resumes.

use std::sync::{Arc, Once};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use tokio::sync::{Mutex, mpsc};

use mast_doc::{MessagePart, MessageRole, MessageStatus, SegmentWriter, SessionDoc, SessionMessageEntry};
use mast_engine::{EngineCore, HarnessRegistry, RunJournal};
use mast_harness::mock::MockHarness;
use mast_harness::{Harness, HarnessError, RunControls};
use mast_proto::{
    AgentEvent, DoneStatus, HarnessId, Model, ReasoningLevel, RunRequest, SandboxLevel,
    SessionStatus, SteeringMode,
};
use mast_sync::DocsStore;

const CHAT: &str = "chat-archived-wake";

fn init_env() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: before any engine in this process exists.
        unsafe {
            std::env::set_var("MAST_TURN_QUIESCE_MS", "600000");
            std::env::set_var("MAST_SELF_TURN_QUIESCE_MS", "600000");
        }
    });
}

fn run_request(prompt: &str) -> RunRequest {
    RunRequest {
        origin: Default::default(),
        scheduled_task: None, scheduled_notion_writes: None, approval_rules: false,
        prompt: prompt.into(),
        harness: None,
        model: None,
        reasoning: None,
        model_options: Default::default(),
        cwd: "/tmp".into(),
        sandbox: SandboxLevel::WorkspaceWrite,
        auto_approve: true,
        attachments: Vec::new(),
        worktree: None,
        resume: None,
        fork_from: None,
        instructions: None,
    }
}

fn done(status: DoneStatus) -> AgentEvent {
    AgentEvent::Done {
        status,
        result: None,
        error: None,
        session_id: Some("hs-sq".into()),
    }
}

fn session_started() -> AgentEvent {
    AgentEvent::SessionStarted {
        harness: HarnessId::Mock,
        model: "mock-1".into(),
        tools: vec![],
        cwd: "/tmp".into(),
        session_id: "hs-sq".into(),
        assistant_message_id: "a-sq".into(),
        chat_id: None,
        space_id: None,
    }
}

fn text(t: &str) -> AgentEvent {
    AgentEvent::TextDelta { text: t.into() }
}

/// Feed-by-hand harness (see `turn_quiesce.rs`): the test pushes events
/// through a channel; accepted steers confirm with a `Steered` boundary.
struct FeedHarness {
    main_prompt: String,
    feed: Mutex<Option<mpsc::UnboundedReceiver<AgentEvent>>>,
}

#[async_trait]
impl Harness for FeedHarness {
    fn id(&self) -> HarnessId {
        HarnessId::Mock
    }
    fn display_name(&self) -> &str {
        "Feed"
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
        request: RunRequest,
        mut controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        if request.prompt != self.main_prompt {
            let events = vec![Ok(done(DoneStatus::Completed))];
            return Ok(futures::stream::iter(events).boxed());
        }
        let mut feed = self
            .feed
            .lock()
            .await
            .take()
            .expect("FeedHarness serves the main dispatch once per test");
        let (tx, rx) = mpsc::channel::<Result<AgentEvent, HarnessError>>(64);
        tokio::spawn(async move {
            let mut steering_open = true;
            loop {
                tokio::select! {
                    biased;
                    // The fake CLI exits when the engine drops its stream or cancels it.
                    _ = tx.closed() => return,
                    _ = controls.interrupt.cancelled() => return,
                    steer = controls.steering.recv(), if steering_open => match steer {
                        Some(_) => {
                            let boundary = AgentEvent::Steered {
                                assistant_message_id: None,
                                next_assistant_message_id: None,
                            };
                            if tx.send(Ok(boundary)).await.is_err() {
                                return;
                            }
                        }
                        None => steering_open = false,
                    },
                    event = feed.recv() => match event {
                        Some(event) => {
                            if tx.send(Ok(event)).await.is_err() {
                                return;
                            }
                        }
                        None => return,
                    },
                }
            }
        });
        Ok(futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|event| (event, rx))
        })
        .boxed())
    }
}

struct Rig {
    core: EngineCore,
    feed: mpsc::UnboundedSender<AgentEvent>,
    _dir: tempfile::TempDir,
}

fn assemble(main_prompt: &str) -> Rig {
    init_env();
    let (feed, rx) = mpsc::unbounded_channel();
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(FeedHarness {
        main_prompt: main_prompt.into(),
        feed: Mutex::new(Some(rx)),
    }));
    let dir = tempfile::tempdir().unwrap();
    let core = EngineCore::assemble(dir.path(), Arc::new(registry), HarnessId::Mock, None)
        .expect("engine core assembles");
    Rig {
        core,
        feed,
        _dir: dir,
    }
}

fn status(core: &EngineCore) -> Option<SessionStatus> {
    core.sessions.session_status(CHAT).map(|s| s.status)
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
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}


/// Park a chat Idle after one completed turn, with the chat row present.
async fn parked_rig(prompt: &str) -> Rig {
    let rig = assemble(prompt);
    rig.core.workspace.create_chat(CHAT, None, Some(rig.core.device_id.as_str()), None, None).expect("chat row");
    rig.core
        .sessions
        .dispatch(CHAT, HarnessId::Mock, run_request(prompt), None)
        .await
        .expect("dispatch");
    rig.feed.send(session_started()).unwrap();
    rig.feed.send(text("Watching the build.")).unwrap();
    rig.feed.send(done(DoneStatus::Completed)).unwrap();
    wait_for(|| status(&rig.core) == Some(SessionStatus::Idle), "park after Done").await;
    rig
}

/// The wake resumes only past the 1s resume gate.
async fn past_resume_gate() {
    tokio::time::sleep(Duration::from_millis(1200)).await;
}

fn transcript_text(core: &EngineCore) -> String {
    let handle = core.doc_host.open(CHAT).unwrap();
    handle
        .doc()
        .read_entries()
        .unwrap()
        .iter()
        .flat_map(|entry| entry.parts.iter())
        .filter_map(|part| match part {
            MessagePart::Text { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn control_wake_on_a_live_parked_chat_still_resumes() {
    let rig = parked_rig("control wake").await;
    past_resume_gate().await;
    rig.feed.send(text("Build finished: green.")).unwrap();
    wait_for(|| status(&rig.core) == Some(SessionStatus::Working), "normal wake resumes Working").await;
    rig.core.sessions.shutdown().await;
}

#[tokio::test]
async fn archived_parked_chat_suppresses_a_late_wake_even_without_the_archive_hook() {
    let rig = parked_rig("archived by flag only").await;
    // Only the flag changes (any archive path): the event loop itself must refuse.
    rig.core.workspace.set_chat_archived(CHAT, true).unwrap();
    past_resume_gate().await;
    let _ = rig.feed.send(text("Monitor fired: restarting old build steps."));
    wait_for(|| !rig.core.sessions.has_live_run(CHAT), "child torn down on the suppressed wake").await;
    assert_ne!(status(&rig.core), Some(SessionStatus::Working));
    assert!(!transcript_text(&rig.core).contains("restarting old build steps"));
    rig.core.sessions.shutdown().await;
}

#[tokio::test]
async fn archive_stops_a_parked_session_and_its_child() {
    let rig = parked_rig("archive parked").await;
    rig.core.workspace.set_chat_archived(CHAT, true).unwrap();
    rig.core.sessions.stop_archived_chat(CHAT);
    wait_for(|| !rig.core.sessions.has_live_run(CHAT), "parked run ended by archive").await;
    // The fake child's stream is gone: its feed has no consumer left.
    wait_for(|| rig.feed.is_closed(), "fake Claude process torn down").await;
    assert!(!transcript_text(&rig.core).contains("Monitor"));
    rig.core.sessions.shutdown().await;
}

#[tokio::test]
async fn explicit_interrupt_of_a_parked_session_ends_the_child() {
    let rig = parked_rig("interrupt parked").await;
    assert!(rig.core.sessions.interrupt(CHAT).await.unwrap());
    wait_for(|| !rig.core.sessions.has_live_run(CHAT), "parked run ended by interrupt").await;
    wait_for(|| rig.feed.is_closed(), "fake Claude process torn down").await;
    // A late wake after the interrupt cannot start a turn.
    let _ = rig.feed.send(text("late monitor output"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_ne!(status(&rig.core), Some(SessionStatus::Working));
    assert!(!transcript_text(&rig.core).contains("late monitor output"));
    rig.core.sessions.shutdown().await;
}

#[tokio::test]
async fn archive_during_a_running_turn_ends_it_and_blocks_later_wakes() {
    let rig = assemble("archive running");
    rig.core.workspace.create_chat(CHAT, None, Some(rig.core.device_id.as_str()), None, None).unwrap();
    rig.core
        .sessions
        .dispatch(CHAT, HarnessId::Mock, run_request("archive running"), None)
        .await
        .unwrap();
    rig.feed.send(session_started()).unwrap();
    rig.feed.send(text("Still working.")).unwrap();
    wait_for(|| status(&rig.core) == Some(SessionStatus::Working), "turn running").await;
    rig.core.workspace.set_chat_archived(CHAT, true).unwrap();
    rig.core.sessions.stop_archived_chat(CHAT);
    wait_for(|| !rig.core.sessions.has_live_run(CHAT), "running turn ended by archive").await;
    // Race: a wake lands after the archive.
    let _ = rig.feed.send(text("racing wake output"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_ne!(status(&rig.core), Some(SessionStatus::Working));
    assert!(!transcript_text(&rig.core).contains("racing wake output"));
    rig.core.sessions.shutdown().await;
}

/// Crash state: journal without a terminal Done, doc entry still streaming.
fn craft_crash(dir: &std::path::Path, device_id: &str) {
    let journal = RunJournal::open(dir.join("orgs/dev-org/dev-user/journals")).unwrap();
    journal.append(CHAT, &AgentEvent::TextDelta { text: "doomed".into() }).unwrap();
    let doc = SessionDoc::init(CHAT).unwrap();
    doc.push_message(&SessionMessageEntry {
        id: "m-user".into(),
        role: MessageRole::User,
        parts: vec![MessagePart::Text { id: "t0".into(), text: "watch the build".into() }],
        created_at: chrono::Utc::now().timestamp_millis(),
        device_id: device_id.into(),
        status: Some(MessageStatus::Complete),
        continuation_of: None,
    })
    .unwrap();
    let mut writer =
        SegmentWriter::begin(&doc, "m-assist", device_id, chrono::Utc::now().timestamp_millis()).unwrap();
    writer.sync(&[MessagePart::Text { id: "t0".into(), text: "doomed".into() }]).unwrap();
    let store = DocsStore::open(dir.join("orgs/dev-org/dev-user")).unwrap();
    store.save_snapshot(CHAT, &doc.export_snapshot().unwrap()).unwrap();
}

async fn restart_with(archived: bool) -> (EngineCore, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let device_id = "dev-host-fixed";
    std::fs::write(dir.path().join("device-id"), device_id).unwrap();
    let mock = || {
        let registry = HarnessRegistry::new();
        registry.register(Arc::new(MockHarness { script: vec![AgentEvent::Done { status: DoneStatus::Completed, result: None, error: None, session_id: None }] }));
        Arc::new(registry)
    };
    {
        let core = EngineCore::assemble(dir.path(), mock(), HarnessId::Mock, None).unwrap();
        core.workspace.create_chat(CHAT, None, Some(device_id), None, None).unwrap();
        core.workspace.set_chat_archived(CHAT, archived).unwrap();
        core.shutdown().await;
    }
    craft_crash(dir.path(), device_id);
    let core = EngineCore::assemble(dir.path(), mock(), HarnessId::Mock, None).unwrap();
    (core, dir)
}

#[tokio::test]
async fn archived_chat_is_not_revived_after_restart() {
    let (core, _dir) = restart_with(true).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!core.sessions.has_live_run(CHAT), "an archived chat must not be revived");
    let ledger = core.sessions.interrupted_runs();
    assert!(
        ledger.iter().all(|run| run.chat_id != CHAT || run.outcome != mast_proto::InterruptedOutcome::Resumed),
        "archived chat recorded as resumed: {ledger:?}"
    );
    // Skipped on purpose, so Stale (not Exhausted: the attempts were not spent).
    let mine: Vec<_> = ledger.iter().filter(|run| run.chat_id == CHAT).collect();
    assert!(!mine.is_empty(), "archived chat missing from the ledger: {ledger:?}");
    assert!(
        mine.iter().all(|run| run.outcome == mast_proto::InterruptedOutcome::Stale),
        "archived chat must be recorded Stale: {ledger:?}"
    );
    core.shutdown().await;
}

#[tokio::test]
async fn control_unarchived_chat_is_still_revived_after_restart() {
    let (core, _dir) = restart_with(false).await;
    let ledger = core.sessions.interrupted_runs();
    assert!(
        ledger.iter().any(|run| run.chat_id == CHAT && run.outcome == mast_proto::InterruptedOutcome::Resumed),
        "live chat should resume: {ledger:?}"
    );
    core.shutdown().await;
}

// ---- race fencing, real call sites, heartbeat ----

fn client(core: &EngineCore) -> mast_rpc::RpcClient {
    mast_rpc::memory_client(core.rpc_service())
}

async fn set_archived_over_rpc(core: &EngineCore, archived: bool) {
    client(core)
        .call(
            mast_rpc::methods::MUTATE,
            serde_json::json!({"op": "setChatArchived", "chatId": CHAT, "archived": archived}),
        )
        .await
        .expect("setChatArchived over RPC");
}

#[tokio::test]
async fn stop_after_a_winning_resume_leaves_the_resumed_session_alone() {
    let rig = parked_rig("resume wins race").await;
    // The archive flag is written, then the user's deliberate resume
    // unarchives before the archive path reaches its stop.
    rig.core.workspace.set_chat_archived(CHAT, true).unwrap();
    rig.core.workspace.set_chat_archived(CHAT, false).unwrap();
    rig.core.sessions.stop_archived_chat(CHAT);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(rig.core.sessions.has_live_run(CHAT), "a resumed chat must not be stopped");
    assert!(!rig.feed.is_closed(), "the child of a resumed chat must survive");
    past_resume_gate().await;
    rig.feed.send(text("Build finished: green.")).unwrap();
    wait_for(|| status(&rig.core) == Some(SessionStatus::Working), "resumed chat still wakes").await;
    rig.core.sessions.shutdown().await;
}

#[tokio::test]
async fn stop_for_a_still_archived_chat_is_not_suppressed() {
    let rig = parked_rig("still archived").await;
    rig.core.workspace.set_chat_archived(CHAT, true).unwrap();
    rig.core.sessions.stop_archived_chat(CHAT);
    wait_for(|| !rig.core.sessions.has_live_run(CHAT), "still-archived session stopped").await;
    rig.core.sessions.shutdown().await;
}

#[tokio::test]
async fn rpc_archive_stops_a_parked_session_and_its_child() {
    let rig = parked_rig("rpc archive").await;
    set_archived_over_rpc(&rig.core, true).await;
    wait_for(|| !rig.core.sessions.has_live_run(CHAT), "RPC archive ended the parked run").await;
    wait_for(|| rig.feed.is_closed(), "fake Claude process torn down by RPC archive").await;
    rig.core.sessions.shutdown().await;
}

#[tokio::test]
async fn rpc_unarchive_control_keeps_the_session() {
    let rig = parked_rig("rpc control").await;
    set_archived_over_rpc(&rig.core, false).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(rig.core.sessions.has_live_run(CHAT));
    assert!(!rig.feed.is_closed());
    rig.core.sessions.shutdown().await;
}

#[tokio::test]
async fn archive_tool_stops_a_parked_child_session() {
    const SPACE: &str = "space-aw";
    const CALLER: &str = "caller-aw";
    let rig = assemble("tool archive");
    let device = rig.core.device_id.clone();
    rig.core.workspace.create_space(SPACE, &device, "/tmp", None, false).unwrap();
    rig.core.workspace.create_chat(CALLER, Some(SPACE), Some(device.as_str()), None, None).unwrap();
    rig.core
        .workspace
        .create_chat_with_parent(CHAT, Some(SPACE), Some(device.as_str()), None, None, Some(CALLER.into()))
        .unwrap();
    rig.core.sessions.dispatch(CHAT, HarnessId::Mock, run_request("tool archive"), None).await.unwrap();
    rig.feed.send(session_started()).unwrap();
    rig.feed.send(text("Watching the build.")).unwrap();
    rig.feed.send(done(DoneStatus::Completed)).unwrap();
    wait_for(|| status(&rig.core) == Some(SessionStatus::Idle), "park after Done").await;
    let lease = rig.core.sessions.agent_tokens().mint(CALLER, "run-caller", SPACE, &device);
    client(&rig.core)
        .call(
            mast_proto::agent_tools::TOOL_CALL_METHOD,
            serde_json::json!({
                "token": lease.token(),
                "tool": mast_proto::agent_tools::tools::CHAT_ARCHIVE,
                "arguments": {"chatId": CHAT, "archived": true},
            }),
        )
        .await
        .expect("chat_archive tool call");
    assert!(rig.core.workspace.chat(CHAT).unwrap().unwrap().archived);
    wait_for(|| !rig.core.sessions.has_live_run(CHAT), "archive tool ended the parked run").await;
    wait_for(|| rig.feed.is_closed(), "fake Claude process torn down by archive tool").await;
    rig.core.sessions.shutdown().await;
}

async fn wait_long<F: FnMut() -> bool>(mut predicate: F, what: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
    while !predicate() {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn heartbeat_ends_a_parked_session_of_a_chat_archived_by_flag_only() {
    let rig = parked_rig("heartbeat archived").await;
    rig.core.workspace.set_chat_archived(CHAT, true).unwrap();
    wait_long(|| !rig.core.sessions.has_live_run(CHAT), "heartbeat ended the archived parked run").await;
    rig.core.sessions.shutdown().await;
}

#[tokio::test]
async fn heartbeat_keeps_a_parked_session_that_was_resumed_before_the_tick() {
    let rig = parked_rig("heartbeat resumed").await;
    rig.core.workspace.set_chat_archived(CHAT, true).unwrap();
    rig.core.workspace.set_chat_archived(CHAT, false).unwrap();
    tokio::time::sleep(Duration::from_secs(17)).await;
    assert!(rig.core.sessions.has_live_run(CHAT), "heartbeat must keep an unarchived session");
    assert!(!rig.feed.is_closed());
    rig.core.sessions.shutdown().await;
}

#[tokio::test]
async fn heartbeat_control_keeps_a_parked_session_of_an_active_chat() {
    let rig = parked_rig("heartbeat active").await;
    tokio::time::sleep(Duration::from_secs(17)).await;
    assert!(rig.core.sessions.has_live_run(CHAT));
    assert_eq!(status(&rig.core), Some(SessionStatus::Idle));
    rig.core.sessions.shutdown().await;
}
