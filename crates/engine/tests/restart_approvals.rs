//! Approvals that survive an engine restart (friction cluster C76).
//!
//! A turn waiting on an approval when the engine stops used to lose it: the
//! card closed, the turn was re-sent and asked again, or the chat sat idle
//! with nothing to answer. Now:
//! - a graceful restart or a crash shows the same card again and the chat
//!   waits on it instead of re-sending the turn;
//! - answering it starts the next turn with the answer, and a Yes covers the
//!   same call once, so the agent is not asked twice;
//! - a question too old to show again is closed with a note, and a resumed
//!   turn is told what was cancelled;
//! - a user Stop closes the question for good.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;

use mast_doc::{
    MessagePart, MessageRole, MessageStatus, SessionCommandPayload, SessionDoc, SessionMessageEntry,
};
use mast_engine::run_journal::PendingApprovalRecord;
use mast_engine::{EngineCore, HarnessRegistry, RunJournal};
use mast_harness::{Harness, HarnessError, RunControls};
use mast_proto::{
    AgentEvent, CommandApproval, DoneStatus, HarnessId, Model, ReasoningLevel, RunRequest,
    SandboxLevel, SessionStatus, SteeringMode, UserInputAnswer, UserInputQuestion,
};
use mast_sync::DocsStore;

const CHAT: &str = "chat-restart-approval";
const ASK: &str = "clean the build directory";

type Log = Arc<Mutex<Vec<String>>>;

fn run_request(prompt: &str) -> RunRequest {
    RunRequest {
        origin: Default::default(),
        scheduled_task: None,
        scheduled_notion_writes: None,
        approval_rules: false,
        prompt: prompt.into(),
        harness: None,
        model: None,
        reasoning: None,
        model_options: Default::default(),
        cwd: "/tmp".into(),
        sandbox: SandboxLevel::WorkspaceWrite,
        auto_approve: false,
        attachments: Vec::new(),
        worktree: None,
        resume: None,
        fork_from: None,
        instructions: None,
    }
}

fn approval(command: &str) -> UserInputQuestion {
    UserInputQuestion {
        id: "q1".into(),
        header: "Approve command".into(),
        question: format!("Run `{command}`?"),
        options: vec!["Yes".into(), "No".into()],
        multi_select: false,
        allow_custom: false,
        approval_scope: None,
        command_approval: Some(CommandApproval {
            command: serde_json::json!(command),
            cwd: Some("/tmp".into()),
            reason: None,
            sandbox_permissions: None,
        }),
        permission: None,
    }
}

/// Every turn asks to run `rm -rf build` and waits for the answer, or for an
/// interrupt. It logs each prompt it gets and each answer it receives.
struct ApprovalHarness {
    prompts: Log,
    answers: Log,
}

#[async_trait]
impl Harness for ApprovalHarness {
    fn id(&self) -> HarnessId {
        HarnessId::Mock
    }
    fn display_name(&self) -> &str {
        "Approval"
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
        self.prompts.lock().unwrap().push(request.prompt.clone());
        let answers = self.answers.clone();
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let turn = self.prompts.lock().unwrap().len();
        tokio::spawn(async move {
            let _ = tx
                .send(Ok(AgentEvent::SessionStarted {
                    harness: HarnessId::Mock,
                    model: "mock-1".into(),
                    tools: vec![],
                    cwd: request.cwd,
                    session_id: "hs-approval".into(),
                    assistant_message_id: format!("assistant-{turn}-{}", uuid::Uuid::new_v4()),
                    chat_id: None,
                    space_id: None,
                }))
                .await;
            let asked = (controls.request_input)(vec![approval("rm -rf build")]);
            // An interrupt drops the question's sender too; like a real
            // harness, a dropped answer ends the turn as interrupted.
            let answered = tokio::select! {
                answer = asked => answer.ok().and_then(|answers| answers.first().and_then(|a| a.labels.first().cloned())),
                _ = controls.interrupt.cancelled() => None,
            };
            match answered {
                Some(label) => {
                    answers.lock().unwrap().push(label.clone());
                    let _ = tx.send(Ok(AgentEvent::TextDelta { text: format!("answer {label}") })).await;
                    let _ = tx
                        .send(Ok(AgentEvent::Done { status: DoneStatus::Completed, result: None, error: None, session_id: Some("hs-approval".into()) }))
                        .await;
                }
                None => {
                    controls.interrupt.cancelled().await;
                    let _ = tx
                        .send(Ok(AgentEvent::Done { status: DoneStatus::Interrupted, result: None, error: None, session_id: None }))
                        .await;
                }
            }
        });
        Ok(futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|event| (event, rx)) }).boxed())
    }
}

struct Rig {
    core: EngineCore,
    prompts: Log,
    answers: Log,
}

fn assemble(dir: &std::path::Path) -> Rig {
    let prompts: Log = Arc::default();
    let answers: Log = Arc::default();
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(ApprovalHarness { prompts: prompts.clone(), answers: answers.clone() }));
    let core = EngineCore::assemble(dir, Arc::new(registry), HarnessId::Mock, None).expect("engine core assembles");
    Rig { core, prompts, answers }
}

fn journal(dir: &std::path::Path) -> RunJournal {
    RunJournal::open(dir.join("orgs/dev-org/dev-user/journals")).unwrap()
}

fn pre_title(core: &EngineCore) {
    core.workspace.create_space("space-approval", &core.device_id, "/tmp", None, false).expect("create space row");
    core.workspace.create_chat(CHAT, Some("space-approval"), None, None, None).expect("create chat row");
    core.workspace.rename_chat(CHAT, "Pre-titled").expect("rename chat");
}

fn queue_run(core: &EngineCore, prompt: &str, message_id: &str) {
    core.doc_host
        .queue_command(CHAT, SessionCommandPayload::Run { request: run_request(prompt), message_id: message_id.into() })
        .expect("queue run command");
}

fn answer(core: &EngineCore, request_id: &str, label: &str) -> String {
    core.doc_host
        .queue_command(
            CHAT,
            SessionCommandPayload::RespondInput {
                request_id: request_id.into(),
                answers: vec![UserInputAnswer { question_id: "q1".into(), labels: vec![label.into()] }],
                origin: mast_proto::TurnOrigin::User,
            },
        )
        .expect("queue answer")
}

fn entries_now(core: &EngineCore) -> Vec<SessionMessageEntry> {
    core.doc_host.open(CHAT).ok().and_then(|h| h.doc().read_entries().ok()).unwrap_or_default()
}

/// Input parts in the transcript: `(request id, resolved)`.
fn input_parts(core: &EngineCore) -> Vec<(String, bool)> {
    entries_now(core)
        .iter()
        .flat_map(|entry| entry.parts.iter())
        .filter_map(|part| match part {
            MessagePart::Input { request_id, resolved, .. } => Some((request_id.clone(), *resolved)),
            _ => None,
        })
        .collect()
}

fn open_inputs(core: &EngineCore) -> Vec<String> {
    input_parts(core).into_iter().filter(|(_, resolved)| !resolved).map(|(id, _)| id).collect()
}

fn error_texts(core: &EngineCore) -> Vec<String> {
    entries_now(core)
        .iter()
        .flat_map(|entry| entry.parts.iter())
        .filter_map(|part| match part {
            MessagePart::Error { message, .. } => Some(message.clone()),
            _ => None,
        })
        .collect()
}

fn status(core: &EngineCore) -> Option<SessionStatus> {
    core.sessions.session_status(CHAT).map(|session| session.status)
}

fn command_status(core: &EngineCore, id: &str) -> Option<(mast_doc::SessionCommandStatus, Option<String>)> {
    let handle = core.doc_host.open(CHAT).ok()?;
    handle.doc().read_commands().ok()?.into_iter().find(|c| c.id == id).map(|c| (c.status, c.resolution))
}

async fn wait_for<F: FnMut() -> bool>(mut predicate: F, what: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !predicate() {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

/// Boot, ask, and stop the engine while the question is open.
async fn ask_then_restart(dir: &std::path::Path) -> String {
    let rig = assemble(dir);
    pre_title(&rig.core);
    queue_run(&rig.core, ASK, "msg-user-1");
    wait_for(|| status(&rig.core) == Some(SessionStatus::AwaitingInput), "the approval to be asked").await;
    wait_for(|| !open_inputs(&rig.core).is_empty(), "the approval card").await;
    let request_id = open_inputs(&rig.core).remove(0);
    rig.core.shutdown().await;
    request_id
}

#[tokio::test(flavor = "multi_thread")]
async fn graceful_restart_shows_the_approval_again_and_a_yes_runs_the_call_once() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    let request_id = ask_then_restart(&dir).await;
    let kept = journal(&dir).pending_approvals(CHAT);
    assert_eq!(kept.len(), 1, "shutdown keeps the open question on disk");
    assert_eq!(kept[0].request_id, request_id);

    let rig = assemble(&dir);
    // The same card is open again and the chat waits on it.
    assert_eq!(open_inputs(&rig.core), vec![request_id.clone()]);
    assert_eq!(status(&rig.core), Some(SessionStatus::AwaitingInput));
    let waiting = rig.core.sessions.session_status(CHAT).unwrap().awaiting_input.expect("awaiting input");
    assert_eq!(waiting.request_id, request_id);
    // The turn is not re-sent behind the card, and no Resume is offered.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(rig.prompts.lock().unwrap().is_empty(), "the turn waits for the answer");
    assert!(rig.core.sessions.interrupted_runs().is_empty());

    let command = answer(&rig.core, &request_id, "Yes");
    wait_for(|| !rig.answers.lock().unwrap().is_empty(), "the next turn to ask again").await;
    // The next turn hears what happened and that it may go ahead.
    let prompt = rig.prompts.lock().unwrap()[0].clone();
    assert!(prompt.contains("The engine restarted while you were waiting"), "{prompt}");
    assert!(prompt.contains("Run `rm -rf build`? — Yes"), "{prompt}");
    assert!(prompt.contains("Mast will not ask a second time"), "{prompt}");
    // The same call, asked again, ran on the one-time pass: no second card.
    assert_eq!(rig.answers.lock().unwrap().clone(), vec!["Yes".to_string()]);
    assert_eq!(command_status(&rig.core, &command).map(|(s, _)| s), Some(mast_doc::SessionCommandStatus::Applied));
    wait_for(|| status(&rig.core) == Some(SessionStatus::Idle), "the answered turn to finish").await;
    assert!(open_inputs(&rig.core).is_empty());
    assert!(journal(&dir).pending_approvals(CHAT).is_empty());

    // The pass is used up: the next identical call asks again.
    queue_run(&rig.core, "and once more", "msg-user-2");
    wait_for(|| status(&rig.core) == Some(SessionStatus::AwaitingInput), "the pass to be spent").await;
    assert_eq!(rig.answers.lock().unwrap().len(), 1);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_no_after_a_restart_leaves_no_pass() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    let request_id = ask_then_restart(&dir).await;

    let rig = assemble(&dir);
    assert_eq!(open_inputs(&rig.core), vec![request_id.clone()]);
    answer(&rig.core, &request_id, "No");
    wait_for(|| rig.prompts.lock().unwrap().len() == 1, "the declined answer's turn").await;
    let prompt = rig.prompts.lock().unwrap()[0].clone();
    assert!(prompt.contains("Run `rm -rf build`? — No"), "{prompt}");
    assert!(!prompt.contains("will not ask a second time"), "{prompt}");
    // The call is asked again rather than run.
    wait_for(|| status(&rig.core) == Some(SessionStatus::AwaitingInput), "the new turn to ask").await;
    assert!(rig.answers.lock().unwrap().is_empty());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_question_is_closed_with_a_note_and_the_resumed_turn_is_told() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    let request_id = ask_then_restart(&dir).await;
    // Asked 13 hours ago: too old to show again.
    journal(&dir).update_pending_approvals(CHAT, |records| {
        for record in records.iter_mut() {
            record.asked_at_ms -= 13 * 60 * 60 * 1000;
        }
    });

    let rig = assemble(&dir);
    assert!(input_parts(&rig.core).iter().any(|(id, resolved)| id == &request_id && *resolved));
    assert!(error_texts(&rig.core).iter().any(|text| text.contains("This request expired")), "{:?}", error_texts(&rig.core));
    assert!(journal(&dir).pending_approvals(CHAT).iter().all(|record| record.request_id != request_id));
    // The fresh turn is resumed, with a note ahead of the user's prompt.
    wait_for(|| !rig.prompts.lock().unwrap().is_empty(), "the turn to resume").await;
    let prompt = rig.prompts.lock().unwrap()[0].clone();
    assert!(prompt.starts_with("[Mast] The engine restarted while you were waiting for an answer to: Approve command `rm -rf build`"), "{prompt}");
    assert!(prompt.ends_with(ASK), "{prompt}");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_archived_chat_closes_its_question_and_is_not_resumed() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    let request_id = ask_then_restart(&dir).await;
    {
        // Archive between the runs, as the user would before quitting.
        let rig = assemble(&dir);
        rig.core.workspace.set_chat_archived(CHAT, true).expect("archive chat");
        rig.core.shutdown().await;
    }
    // The first restart showed the card again; archive before the next boot.
    let rig = assemble(&dir);
    assert!(input_parts(&rig.core).iter().any(|(id, resolved)| id == &request_id && *resolved));
    assert!(journal(&dir).pending_approvals(CHAT).is_empty());
    assert_ne!(status(&rig.core), Some(SessionStatus::AwaitingInput));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(rig.prompts.lock().unwrap().is_empty());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_user_stop_closes_the_question_for_good() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    let rig = assemble(&dir);
    pre_title(&rig.core);
    queue_run(&rig.core, ASK, "msg-user-1");
    wait_for(|| status(&rig.core) == Some(SessionStatus::AwaitingInput), "the approval to be asked").await;
    assert_eq!(journal(&dir).pending_approvals(CHAT).len(), 1);
    rig.core.sessions.interrupt(CHAT).await.unwrap();
    wait_for(|| status(&rig.core) == Some(SessionStatus::Idle), "the stop to settle").await;
    assert!(journal(&dir).pending_approvals(CHAT).is_empty());
    rig.core.shutdown().await;
    drop(rig);

    let rig = assemble(&dir);
    assert!(open_inputs(&rig.core).is_empty());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(rig.prompts.lock().unwrap().is_empty());
    rig.core.shutdown().await;
}

/// A crash leaves the run's entry streaming with the card still open and no
/// terminal event in the journal.
fn seed_crash_with_open_approval(dir: &std::path::Path) -> String {
    let request_id = "req-crash".to_string();
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("device-id"), "dev-crash").unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
    let store = DocsStore::open(dir.join("orgs/dev-org/dev-user")).unwrap();
    let doc = SessionDoc::init(CHAT).unwrap();
    doc.push_message(&SessionMessageEntry {
        id: "msg-user-1".into(),
        role: MessageRole::User,
        parts: vec![MessagePart::Text { id: "t0".into(), text: ASK.into() }],
        created_at: now - 60_000,
        device_id: "dev-crash".into(),
        status: Some(MessageStatus::Complete),
        continuation_of: None,
    })
    .unwrap();
    doc.push_message(&SessionMessageEntry {
        id: "msg-assistant-1".into(),
        role: MessageRole::Assistant,
        parts: vec![MessagePart::Input {
            id: request_id.clone(),
            request_id: request_id.clone(),
            questions: vec![approval("rm -rf build")],
            resolved: false,
        }],
        created_at: now - 30_000,
        device_id: "dev-crash".into(),
        status: Some(MessageStatus::Streaming),
        continuation_of: None,
    })
    .unwrap();
    store.save_snapshot(CHAT, &doc.export_snapshot().unwrap()).unwrap();
    let journal = journal(dir);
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
        .append(CHAT, &AgentEvent::InputRequested { request_id: request_id.clone(), questions: vec![approval("rm -rf build")] })
        .unwrap();
    journal.note_pending_approval(
        CHAT,
        PendingApprovalRecord {
            request_id: request_id.clone(),
            asked_at_ms: now - 30_000,
            questions: vec![approval("rm -rf build")],
            answers: None,
            restored: false,
            harness: Some(HarnessId::Mock),
        },
    );
    request_id
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_shows_the_approval_again_instead_of_resending_the_turn() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    let request_id = seed_crash_with_open_approval(&dir);

    let rig = assemble(&dir);
    // The chat's row carries the run settings the answered turn uses.
    pre_title(&rig.core);
    assert_eq!(open_inputs(&rig.core), vec![request_id.clone()]);
    assert_eq!(status(&rig.core), Some(SessionStatus::AwaitingInput));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(rig.prompts.lock().unwrap().is_empty(), "a crash with an open card is not auto-resumed");

    answer(&rig.core, &request_id, "Yes");
    wait_for(|| !rig.answers.lock().unwrap().is_empty(), "the answered turn").await;
    assert_eq!(rig.answers.lock().unwrap().clone(), vec!["Yes".to_string()]);
    wait_for(|| status(&rig.core) == Some(SessionStatus::Idle), "the answered turn to finish").await;
    assert!(journal(&dir).pending_approvals(CHAT).is_empty());
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_restart_before_the_answer_shows_the_card_again() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    let request_id = ask_then_restart(&dir).await;
    {
        let rig = assemble(&dir);
        assert_eq!(open_inputs(&rig.core), vec![request_id.clone()]);
        rig.core.shutdown().await;
    }
    let rig = assemble(&dir);
    assert_eq!(open_inputs(&rig.core), vec![request_id.clone()]);
    assert_eq!(status(&rig.core), Some(SessionStatus::AwaitingInput));
    answer(&rig.core, &request_id, "Yes");
    wait_for(|| !rig.answers.lock().unwrap().is_empty(), "the answered turn").await;
    assert_eq!(rig.prompts.lock().unwrap().len(), 1, "one turn, not a revival plus an answer");
    rig.core.shutdown().await;
}
