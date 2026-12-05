//! SessionsEngine — per-chat agent runs: dispatch, steering, interrupts, input bridging,
//! journal + broadcast fan-out, and 120ms coalesced doc streaming.
//!
//! Pragmatic port of zeron's `sessions.ts` (spec: feature-inventory §3.2):
//! - every `AgentEvent` is (a) appended to the on-disk run journal, (b) broadcast to
//!   in-process subscribers, (c) folded via `fold_event_into_parts` and diffed into the
//!   chat's `SessionDoc` through `SegmentWriter` on a coalesced `STREAM_COMMIT_MS` timer;
//! - the user message entry is pushed to the doc immediately on dispatch (id = the
//!   command's client-minted message id, so optimistic echoes never flicker);
//! - a `Steered` event splits the assistant entry at the exact boundary;
//! - recovery (interrupt or a stale journal at boot) stamps the streaming entry `aborted`.
//!
//! Scope notes: sessions are keyed by chat id (one live run per chat). Mast's pulse
//! loop is ported as the 15s liveness heartbeat in `drive_run`; its stall watchdog is
//! deliberately NOT ported (rejected in review — agents may legitimately wait on
//! something for far longer than any timeout, and a live child IS the working signal).
//! Every dying path must instead carry its own visible error (child crash with stderr,
//! spawn failure, stream error, engine-restart recovery).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::Utc;
use futures::StreamExt;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use mast_doc::{
    DocError, MessagePart, MessageRole, MessageStatus, STREAM_COMMIT_MS, SegmentWriter, SessionDoc,
    SessionMessageEntry, fold_event_into_parts, sanitize_tool_call,
};
use mast_harness::{
    AgentToolsInjection, CancellationToken, Harness, InstructionReplaceStrategy,
    InstructionSupport, RunControls, SteerMessage,
};
use mast_proto::{
    AgentEvent, DoneStatus, ExecutionSessionReport, HarnessId, InstructionDelivery,
    InstructionRevisionPin, InstructionTransition, InterruptedOutcome, RunRequest, Session,
    SessionStatus, UserInputAnswer, UserInputQuestion,
};

use crate::agent_tools::{AgentTokenLease, AgentTokens, AgentToolsLaunch};
use crate::doc_host::{ChatDocHandle, DocHost};
use crate::quota_admission::{DELIVERY_COMMAND, SubmissionAttempt};

/// Id prefix of the Run command that replays a chat's last user prompt after a
/// restart or a Resume. A revival is never new work from its sender, so it must
/// not release or fold held notes.
pub(crate) const REVIVAL_COMMAND_PREFIX: &str = "revival-";
use crate::quota_probes::{Activity, TurnGate};
use crate::registry::{HarnessDescriptor, HarnessRegistry};
use crate::run_journal::RunJournal;
use crate::{EngineError, new_id, now_ms};

/// One journaled event: the durable seq plus the event, as broadcast to subscribers.
#[derive(Debug, Clone)]
pub struct JournaledEvent {
    pub seq: u64,
    pub event: AgentEvent,
}

/// Outcome of a steer attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteerOutcome {
    /// Delivered into the live run's steering mailbox.
    Accepted,
    /// No live steerable run — the caller should dispatch the prompt as a new turn.
    NotSteerable,
}

type PendingInputs = Arc<Mutex<HashMap<String, (Vec<UserInputQuestion>, oneshot::Sender<Vec<UserInputAnswer>>)>> >;

/// The ledger id of the `index`th approval question of one request. The first
/// is the request id itself, so the usual single-question request needs no suffix.
fn ledger_request_id(request_id: &str, index: usize) -> String {
    if index == 0 { request_id.to_owned() } else { format!("{request_id}#{index}") }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InputResolution {
    Automatic,
    User,
    LiveOnly,
}

/// One Yes/No approval prompt: the only shape Auto mode answers for the user.
fn is_yes_no_approval(questions: &[UserInputQuestion]) -> bool {
    matches!(questions, [question] if question.is_approval() && question.options.starts_with(&["Yes".to_owned(), "No".to_owned()]))
}

/// How long a Yes given to a question shown again after a restart stays good
/// for the one call it covers.
const RESTART_GRANT_TTL_MS: i64 = 30 * 60 * 1000;

/// The note on a card whose question a restart left unanswerable.
const RESTART_EXPIRED_CARD_NOTE: &str =
    "This request expired: the engine restarted before it was answered, so nothing was run.";

/// The note on a card a restart reopened when a newer turn ran before it was
/// answered.
const RESTART_SUPERSEDED_CARD_NOTE: &str =
    "This request was closed unanswered: the chat ran a newer turn, so nothing was run.";

/// A one-time pass for one exact call, from a Yes given after a restart.
#[derive(Debug, Clone)]
struct RestartGrant {
    key: String,
    expires_at_ms: i64,
}

/// What makes two approval prompts "the same call": the provider's structured
/// command and its directory, else the structured permission, else the
/// prompt's header and text. The options are left out because rules mode
/// adds Always allow choices to them.
fn restart_grant_key(question: &UserInputQuestion) -> String {
    if let Some(details) = &question.command_approval {
        return format!("command:{}:{}", details.command, details.cwd.as_deref().unwrap_or(""));
    }
    if let Some(permission) = &question.permission {
        return format!("permission:{}", serde_json::to_string(permission).unwrap_or_default());
    }
    format!("prompt:{}\n{}", question.header, question.question)
}

/// A short name for a question in notes and wakes: the command it asks to run
/// when there is one, else its header.
fn restart_request_label(question: &UserInputQuestion) -> String {
    match friction_approval(question) {
        Some(approval) => {
            let command: String = approval.command.chars().take(120).collect();
            format!("{} `{command}`", question.header)
        }
        None => question.header.clone(),
    }
}

/// The note put ahead of a resumed turn's prompt when the restart closed
/// questions it had asked. `None` when it closed none.
fn restart_expired_note(labels: &[String]) -> Option<String> {
    if labels.is_empty() {
        return None;
    }
    Some(format!(
        "[Mast] The engine restarted while you were waiting for an answer to: {}. That request was cancelled and nothing was run. Ask again if you still need it.",
        labels.join("; "),
    ))
}

/// Sort a chat's open questions at boot: `(shown again, closed)`. A question
/// is shown again only when the chat may go on and it was asked within
/// `fresh_ms`; with any shown, answered ones stay with them.
fn split_open_approvals(
    records: Vec<crate::run_journal::PendingApprovalRecord>,
    now: i64,
    fresh_ms: i64,
    chat_may_continue: bool,
) -> (Vec<crate::run_journal::PendingApprovalRecord>, Vec<crate::run_journal::PendingApprovalRecord>) {
    if !chat_may_continue {
        return (Vec::new(), records);
    }
    let (held, expired): (Vec<_>, Vec<_>) = records
        .into_iter()
        .partition(|record| record.answers.is_some() || now - record.asked_at_ms < fresh_ms);
    if held.iter().all(|record| record.answers.is_some()) {
        let mut all = held;
        all.extend(expired);
        return (Vec::new(), all);
    }
    (held, expired)
}

/// What answering a question shown again after a restart did.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RestoredAnswer {
    /// Recorded; this many restored questions of the chat still wait.
    Waiting(usize),
    /// Every restored question is answered: send these as the next turn.
    /// `granted` says a Yes left a one-time pass for its call.
    Ready { answered: Vec<(Vec<UserInputQuestion>, Vec<UserInputAnswer>)>, granted: bool },
}

pub(crate) fn friction_approval(question: &UserInputQuestion) -> Option<mast_proto::FrictionApproval> {
    let header = question.header.as_str();
    if !(header.starts_with("Approve command") || header.starts_with("Approve file change") || header.starts_with("Approve permissions") || header.starts_with("Approve tool") || header == "MCP server request" || header == "Permission") { return None; }
    let why = question.question.split_once(" Reason: ").map(|(_, why)| why).unwrap_or(&question.question);
    // The prompt text is lossy: an argv list is joined with spaces and a
    // command that contains a backtick is cut at it. Prefer the structured
    // command, rendered so that parsing it again gives the same words.
    if let Some((command, details)) = question.command_approval.as_ref().and_then(|details| exact_command_text(&details.command).map(|command| (command, details))) {
        let why = details.reason.as_deref().filter(|reason| !reason.trim().is_empty()).unwrap_or(why);
        return Some(mast_proto::FrictionApproval { command, why: why.into(), answer: None, exact: true });
    }
    let command = question.question.split('`').nth(1).unwrap_or(&question.question);
    Some(mast_proto::FrictionApproval { command: command.into(), why: why.into(), answer: None, exact: false })
}

/// A provider's command as shell text: a script string as it is, an argv list
/// quoted word by word. Anything else has no exact text.
fn exact_command_text(command: &serde_json::Value) -> Option<String> {
    match command {
        serde_json::Value::String(script) if !script.trim().is_empty() => Some(script.clone()),
        serde_json::Value::Array(words) => {
            let words = words.iter().map(|word| word.as_str().map(str::to_owned)).collect::<Option<Vec<_>>>()?;
            (!words.is_empty()).then(|| shell_words::join(words))
        }
        _ => None,
    }
}

/// A harness-native session id plus the cwd it was created under. Harness
/// session stores are cwd-scoped (claude keys conversations by project
/// directory — zeron sessions.ts:563 "harness session stores are keyed by
/// cwd"), so resume is only injected for runs launched from the same cwd.
#[derive(Debug, Clone)]
struct HarnessSessionRef {
    session_id: String,
    cwd: String,
}

/// Configuration baked into a live harness runtime. The steering mailbox only
/// carries prompt text, so routing a request whose model/effort/sandbox changed
/// would silently run it with the old process configuration. Such requests
/// must replace the runtime and resume its harness-native session instead.
#[derive(Debug, Clone, PartialEq)]
struct RuntimeConfig {
    harness_id: HarnessId,
    model: Option<String>,
    reasoning: Option<mast_proto::ReasoningLevel>,
    model_options: serde_json::Map<String, serde_json::Value>,
    cwd: String,
    sandbox: mast_proto::SandboxLevel,
    auto_approve: bool,
    approval_rules: bool,
    worktree: Option<mast_proto::WorktreeSpec>,
    scheduled_task: Option<String>,
    scheduled_notion_writes: Option<bool>,
    /// The Work Outline revision this Execution Session received. A prompt
    /// for a different revision is never routed into the live mailbox: the
    /// revision changes only by starting a new Execution Session at a Turn
    /// boundary (`m0-contract.md` 5.7).
    instructions: Option<InstructionRevisionPin>,
}

impl RuntimeConfig {
    fn from_request(harness_id: HarnessId, request: &RunRequest) -> Self {
        Self {
            harness_id,
            model: request.model.clone(),
            reasoning: request.reasoning,
            model_options: request.model_options.clone(),
            cwd: request.cwd.clone(),
            sandbox: request.sandbox,
            auto_approve: request.auto_approve,
            approval_rules: request.approval_rules,
            worktree: request.worktree.clone(),
            scheduled_task: request.scheduled_task.clone(),
            scheduled_notion_writes: request.scheduled_notion_writes,
            instructions: request.instructions.as_ref().map(|d| d.envelope.pin()),
        }
    }

    fn can_route(&self, harness_id: HarnessId, request: &RunRequest) -> bool {
        request.attachments.is_empty() && self == &Self::from_request(harness_id, request)
    }
}

struct RunHandle {
    run_id: String,
    quota_account: Option<crate::quota_broker::ProbeAccount>,
    steerable: bool,
    runtime_config: RuntimeConfig,
    /// The chat's current approval mode, read by the input bridge and followed
    /// by harnesses that can change their permission posture mid-run.
    approval_tx: watch::Sender<mast_harness::ApprovalPosture>,
    /// Pending requests that were Yes/No approvals when asked. The parked
    /// question may have lost its approval details by then, so a switch to
    /// Auto answers these by id, never by question text.
    approval_requests: Arc<Mutex<std::collections::HashSet<String>>>,
    steer_tx: mpsc::Sender<SteerMessage>,
    /// Harness-level cancellation (protocol interrupt + child teardown).
    interrupt_token: CancellationToken,
    /// Engine-level cancel: arms the run task's grace deadline so a harness that
    /// ignores its token can never strand the run.
    cancel: watch::Sender<bool>,
    engine_tx: mpsc::UnboundedSender<AgentEvent>,
    pending_inputs: PendingInputs,
    /// Steers accepted into the mailbox but not yet confirmed by a `Steered`
    /// event — the at-least-once ledger. A run can die with accepted steers
    /// still in its mailbox (idle reaper vs. a routed send; a mid-turn error
    /// discarding queued boundary steers). Run retirement transfers queued
    /// entries to the recovery owner before removing the handle.
    routed_steers: std::collections::VecDeque<QueuedSteer>,
}

/// Immutable queue inputs for an accepted steer. Direct sends get the
/// equivalent row at acceptance so they can use the same recovery path.
#[derive(Debug, Clone)]
pub(crate) struct QueuedSteer {
    pub item: mast_doc::QueuedMessage,
    pub pin: Option<InstructionRevisionPin>,
    pub reset_confirmed: bool,
    /// The row's own text, when the provider prompt folds other rows ahead of
    /// it. The transcript note carries this, never the folded prompt, whether
    /// it is written inline or after a quota gate admits the turn.
    pub note: Option<String>,
}

impl QueuedSteer {
    /// The text the transcript note shows for a delivery whose provider
    /// prompt is `prompt`.
    fn note_text<'a>(queued: Option<&'a Self>, prompt: &'a str) -> &'a str {
        queued.and_then(|queued| queued.note.as_deref()).unwrap_or(prompt)
    }
}

#[derive(Clone, Debug)]
pub enum WorkerSignal {
    Input { chat_id: String, input: mast_proto::AwaitingInput },
    ToolFailures { chat_id: String, failures: mast_proto::ToolFailures },
    /// The same tool call failed with the same error several times in a row
    /// (`orchestrator_wakes::autonomy`). Only autonomous workers wake on it.
    RepeatedError { chat_id: String, error: crate::orchestrator_wakes::autonomy::RepeatedError },
    /// Boot recovery closed questions a restart left unanswered and did not
    /// pick the turn back up: the chat stopped, and its parent should know.
    RestartExpired { chat_id: String, headers: Vec<String> },
}

#[cfg(test)]
pub(crate) mod publication_metrics {
    use std::sync::atomic::{AtomicU64, Ordering};
    pub static LOCAL: AtomicU64 = AtomicU64::new(0);
    pub static LOCAL_CPU: AtomicU64 = AtomicU64::new(0);
    pub static MERGES: AtomicU64 = AtomicU64::new(0);
    pub static MERGE_CPU: AtomicU64 = AtomicU64::new(0);
    pub static EMISSIONS: AtomicU64 = AtomicU64::new(0);
    pub fn cpu_ns() -> u64 {
        let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
        assert_eq!(unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, time.as_mut_ptr()) }, 0);
        let time = unsafe { time.assume_init() };
        time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
    }
    pub fn record(counter: &AtomicU64, cpu: &AtomicU64, start: u64) {
        counter.fetch_add(1, Ordering::Relaxed);
        cpu.fetch_add(cpu_ns() - start, Ordering::Relaxed);
    }
}

struct Inner {
    device_id: String,
    journal: Arc<RunJournal>,
    registry: Arc<HarnessRegistry>,
    /// Set-once (first wins), cleared on runtime retirement: sessions and
    /// doc-host reference each other through Arcs, so this back-edge must be
    /// severable for a replaced engine graph to drop.
    doc_host: Mutex<Option<DocHost>>,
    /// chat_id → live run.
    runs: Mutex<HashMap<String, RunHandle>>,
    // Per-chat fence for mailbox acceptance, status transitions and run
    // retirement. The value remembers the most recent run across retirement.
    transitions: Mutex<HashMap<String, Arc<Mutex<Option<String>>>>>,
    status_publication: Mutex<()>,
    // Removed runs hand off under the transition fence; only the queue host
    // retires these entries after a checked flush under its drain lock.
    queued_steer_recovery: Mutex<HashMap<String, Vec<QueuedSteer>>>,
    /// Claimed user-turn attempts whose message was never sent; see
    /// `keep_undelivered_claim`.
    undelivered_claims: Mutex<HashSet<String>>,
    /// Message outcomes currently crossing the fenced publication boundary.
    outcome_finalizing: Mutex<HashSet<(String, String)>>,
    /// chat_id → broadcast hub (retained across runs so subscribers survive turns).
    hubs: Mutex<HashMap<String, broadcast::Sender<JournaledEvent>>>,
    statuses: Mutex<HashMap<String, Session>>,
    /// Cached reset deadlines; a missing key has not yet been read from the journal.
    usage_limits: Mutex<HashMap<String, Option<i64>>>,
    /// The limit code of an errored chat's last turn, by the journal seq of the
    /// `Done` that ended it, so the credit fallback's pass on every session
    /// update does not replay the turn again. An entry is dropped the next time
    /// the chat is looked at after its journal stopped ending in an errored `Done`.
    errored_codes: Mutex<HashMap<String, (u64, Option<String>)>>,
    sessions_tx: watch::Sender<Vec<Session>>,
    worker_signals: broadcast::Sender<WorkerSignal>,
    awaiting_inputs: Mutex<HashMap<String, Vec<mast_proto::AwaitingInput>>>,
    /// One-time passes from a Yes given to an approval boot recovery showed
    /// again, by chat: the exact call, asked again, runs without asking.
    restart_grants: Mutex<HashMap<String, Vec<RestartGrant>>>,
    /// Signals boot recovery raised before anything subscribed to
    /// `worker_signals`; the wake service takes them when it starts.
    recovery_signals: Mutex<Vec<WorkerSignal>>,
    /// Set by [`SessionsEngine::shutdown`]: turns ending now keep their open
    /// questions on disk for the next boot.
    shutting_down: AtomicBool,
    turn_failures: Mutex<HashMap<String, mast_proto::ToolFailures>>,
    auto_capture_friction: AtomicBool,
    friction_approvals: Mutex<HashMap<String, Vec<(String, String)>>>,
    /// Last dispatched request per chat — the steer→new-turn fallback re-derives its
    /// run config from this (chat config rows land with the workspace doc in M4).
    last_requests: Mutex<HashMap<String, RunRequest>>,
    /// Side chats whose fork of the main session failed: their first run
    /// is seeded with the main transcript instead.
    side_fork_failed: Mutex<std::collections::HashSet<String>>,
    /// Error entries already claimed by a retry, including dispatches in flight.
    retry_claims: Mutex<std::collections::HashSet<(String, String)>>,
    dispatch_reservations: Mutex<HashMap<String, usize>>,
    dispatch_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    turn_quota: OnceLock<TurnGate>,
    /// Set by integration tests whose fake harnesses have no provider to read.
    quota_off: std::sync::atomic::AtomicBool,
    /// Harness-native session ids per chat (resume continuity across turns) —
    /// the live-process cache over the durable copy on the workspace chat row
    /// (zeron kept the same pair on `chats.harness_session_id`). An empty
    /// session id is the "do not resume" tombstone after a rejected resume.
    harness_sessions: Mutex<HashMap<String, HarnessSessionRef>>,
    /// Auto-titler for untitled chats (wired at engine assembly; absent in bare tests).
    titles: OnceLock<crate::titles::TitleGenerator>,
    token_usage: OnceLock<crate::token_usage::TokenUsage>,
    /// Context-swap governor, called on every context-usage update (wired at
    /// engine assembly; absent in bare tests).
    context_swap: OnceLock<std::sync::Weak<dyn crate::context_usage::swap::ContextSwapHook>>,
    /// Text for the agent to see before a new chat's first prompt (the
    /// briefing index); wired at engine assembly, absent in bare tests.
    chat_start_notice: Mutex<Option<ChatStartNotice>>,
    /// `~/.mast/settings.json`, consulted only by runs in Rules mode.
    permission_rules: Mutex<Arc<crate::permission_rules::PermissionRules>>,
    /// Per-project accounts; unset in bare test engines (everything runs on Default).
    managed_accounts: OnceLock<crate::managed_accounts::ManagedAccounts>,
    generated_images: OnceLock<(crate::uploads::Uploads, std::path::PathBuf)>,
    /// Fired with `(chat_id, cwd)` when a user prompt starts a turn (fresh
    /// dispatch or accepted steer) — the diff sync snapshots the checkout tree
    /// for the Changes pane's "Latest turn" scope. Absent in bare tests.
    turn_listener: OnceLock<TurnListener>,
    /// Fired with `(chat_id, text)` for every completed assistant segment
    /// (planning artifact marker fallback). Absent in bare tests.
    assistant_text_listener: OnceLock<AssistantTextListener>,
    /// User message ids whose sender confirmed a context reset (a revision
    /// change on a `FreshSession` harness starts a new native session).
    context_reset_confirmed: Mutex<std::collections::HashSet<String>>,
    /// Live per-Run agent-tool tokens (Work Outline Milestone 4); shared
    /// with the engine's agent RPC surface.
    agent_tokens: Arc<AgentTokens>,
    /// Chats whose next user-message write, after a prompt has been accepted
    /// into a run's mailbox, fails. A test seam for that error path.
    fail_next_user_write: Mutex<HashSet<String>>,
    /// How injected `zeron mcp` servers reach this engine; `None` disables
    /// agent tools.
    agent_tools_launch: Mutex<Option<AgentToolsLaunch>>,
}

/// An instruction-bearing dispatch's decision about the native session.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InstructionPlan {
    /// The native session to resume (`None`: a fresh one).
    resume: Option<String>,
    transition: InstructionTransition,
}

/// Why an instruction-bearing prompt cannot reach a working Execution
/// Session that received a different revision.
pub const TURN_BOUNDARY_MESSAGE: &str = "A different Work Outline instruction revision applies \
    from the next Turn; it is never inserted into the Turn that is running";

/// Turn-start hook: called with `(chat_id, cwd)`.
pub type TurnListener = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Completed-assistant-text hook: called with `(chat_id, text)`.
pub type AssistantTextListener = Arc<dyn Fn(&str, &str) + Send + Sync>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Recover the durable attachment references embedded in a user prompt.
fn retry_prompt_attachments(prompt: &str) -> Vec<String> {
    const HEADER: &str = "\n\nAttached images (local files — open them to view):\n";
    let Some((_, trailer)) = prompt.rsplit_once(HEADER) else { return Vec::new(); };
    trailer.lines().map(|line| line.strip_prefix("- "))
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default().into_iter().map(str::to_owned).collect()
}

#[derive(Clone)]
pub struct SessionsEngine {
    inner: Arc<Inner>,
}

/// The command ledger claims the send before the dispatch code acquires its
/// own lock. Keep that claim visible to the worker swap until dispatch returns.
pub(crate) struct DispatchReservation {
    inner: Arc<Inner>,
    chat: String,
}

impl Drop for DispatchReservation {
    fn drop(&mut self) {
        let mut reservations = lock(&self.inner.dispatch_reservations);
        if let std::collections::hash_map::Entry::Occupied(mut entry) = reservations.entry(self.chat.clone()) {
            *entry.get_mut() -= 1;
            if *entry.get() == 0 { entry.remove(); }
        }
    }
}


/// A side chat reads, never writes, and never waits on a person: read-only
/// sandbox with approvals off, on every run whatever its config says.
pub(crate) fn confine_side_chat(harness: HarnessId, request: &mut RunRequest) {
    // Antigravity can't run read-only; the UI warns instead.
    if mast_proto::side_chat::harness_supports_read_only(harness) {
        request.sandbox = mast_proto::SandboxLevel::ReadOnly;
    }
    request.auto_approve = true;
}

/// Where a command in a permission question runs, for the git defaults
/// config probe: the provider's per-command cwd (Codex sends it), relative to
/// the run's directory, else the run's directory. Claude's Bash sends the
/// run's, which holds only while [`run_knows_command_cwd`].
fn command_rules_cwd(run_cwd: &std::path::Path, question: &UserInputQuestion) -> std::path::PathBuf {
    match question.command_approval.as_ref().and_then(|approval| approval.cwd.as_deref()) {
        Some(cwd) if !cwd.trim().is_empty() => run_cwd.join(cwd),
        _ => run_cwd.to_path_buf(),
    }
}

/// Whether a run's commands start where its questions say. Claude's Bash
/// keeps `cd` between calls unless the run was spawned with
/// `CLAUDE_BASH_MAINTAIN_PROJECT_WORKING_DIR` (Rules mode, or the user's own
/// value). A Claude run started without it, such as one switched to Rules
/// mid-run, gets no git defaults until it restarts. `user` is that variable
/// in Mast's environment.
fn run_knows_command_cwd(harness: HarnessId, request: &RunRequest, user: Option<&std::ffi::OsStr>) -> bool {
    harness != HarnessId::ClaudeCode
        || mast_harness::claude::bash_cwd_for_run(request.approval_rules && !request.auto_approve, user).pinned
}

/// Answers for a side chat's questions: "No" where that is an option (an
/// approval), otherwise nothing.
fn side_chat_declines(questions: &[UserInputQuestion]) -> Vec<UserInputAnswer> {
    questions
        .iter()
        .map(|question| UserInputAnswer {
            question_id: question.id.clone(),
            labels: question
                .options
                .iter()
                .find(|option| option.eq_ignore_ascii_case("no"))
                .cloned()
                .into_iter()
                .collect(),
        })
        .collect()
}

/// The model a harness actually reported in `SessionStarted`. Claude Code's
/// `system`/`init` names the model it ran; Codex/ACP/OpenCode just echo the
/// request's model back, which says nothing about what ran, so they are not
/// recorded.
fn reported_model(harness: HarnessId, model: &str) -> Option<&str> {
    let model = model.trim();
    (matches!(harness, HarnessId::ClaudeCode | HarnessId::Mock) && !model.is_empty())
        .then_some(model)
}

fn skill_read_paths(call: &mast_proto::ToolCall, home: &std::path::Path) -> Vec<std::path::PathBuf> {
    let candidates: Vec<String> = match call {
        mast_proto::ToolCall::ReadFile { path } => vec![path.clone()],
        mast_proto::ToolCall::Unknown { name, input } if name.eq_ignore_ascii_case("read") => input.as_ref()
            .and_then(|v| v.get("file_path").or_else(|| v.get("path")))
            .and_then(|v| v.as_str()).map(|s| vec![s.to_owned()]).unwrap_or_default(),
        mast_proto::ToolCall::Exec { command } => {
            if command.contains(['|', ';', '&', '\n', '`', '$', '>', '<']) { return Vec::new(); }
            match shell_words::split(command) {
                Ok(words) if words.first().is_some_and(|s| matches!(s.as_str(), "cat" | "sed" | "head" | "tail")) => words.into_iter().skip(1).collect(),
                _ => Vec::new(),
            }
        }
        _ => Vec::new(),
    };
    candidates.into_iter().filter_map(|candidate| {
        let path = if let Some(relative) = candidate.strip_prefix("~/") { home.join(relative) } else { candidate.into() };
        let relative = path.strip_prefix(home).ok()?;
        let parts: Vec<_> = relative.components().collect();
        if parts.len() != 4 || !matches!(parts[0].as_os_str().to_str(), Some(".agents" | ".claude"))
            || parts[1].as_os_str() != "skills" || parts[3].as_os_str() != "SKILL.md"
            || !matches!(parts[2], std::path::Component::Normal(_)) { return None; }
        Some(path)
    }).collect()
}

/// What a new chat's agent is shown before its first prompt. `enabled` is a
/// cheap check made before anything else; `text` builds the notice for a chat.
/// Neither may hold anything that leads back to the sessions engine.
#[derive(Clone)]
pub struct ChatStartNotice {
    pub enabled: Arc<dyn Fn() -> bool + Send + Sync>,
    #[allow(clippy::type_complexity)] // inline type kept as is; an alias only adds churn
    pub text: Arc<dyn Fn(&str) -> Option<String> + Send + Sync>,
}

fn prepare_skill_notices(journal: &RunJournal, chat_id: &str, prompt: &str) -> (String, Vec<(std::path::PathBuf, u128)>) {
    if prompt.trim_start().starts_with('/') { return (prompt.to_owned(), Vec::new()); }
    let changes = journal.pending_skill_changes(chat_id);
    let notices: std::collections::BTreeSet<_> = changes.iter().filter_map(|(path, _)| path.parent()?.file_name()?.to_str())
        .map(|name| format!("{name} skill changed since you loaded it; re-read it.")).collect();
    let delivered = if notices.is_empty() { prompt.to_owned() } else { format!("{}\n{prompt}", notices.into_iter().collect::<Vec<_>>().join("\n")) };
    (delivered, changes)
}

fn acknowledge_skill_notices(journal: &RunJournal, chat_id: &str, changes: &[(std::path::PathBuf, u128)]) {
    if !changes.is_empty() && let Err(error) = journal.acknowledge_skill_changes(chat_id, changes) {
        tracing::warn!(%error, "could not record delivered skill notice");
    }
}

impl SessionsEngine {
    /// Records (or clears) the background job a chat waits on in its status row.
    pub fn device_id(&self) -> String { self.inner.device_id.clone() }
    pub fn set_job_wait(&self, chat_id: &str, wait: Option<mast_proto::JobWait>) { self.inner.set_job_wait_inner(chat_id, wait); }

    pub fn set_chat_start_notice(&self, notice: ChatStartNotice) { *lock(&self.inner.chat_start_notice) = Some(notice); }

    pub fn set_token_usage(&self, usage: crate::token_usage::TokenUsage) { let _ = self.inner.token_usage.set(usage); }
    /// Held weakly: the hook holds this engine, so the caller keeps the owning `Arc`.
    pub fn set_context_swap(&self, hook: &Arc<dyn crate::context_usage::swap::ContextSwapHook>) { let _ = self.inner.context_swap.set(Arc::downgrade(hook)); }
    pub fn token_usage(&self) -> Option<crate::token_usage::TokenUsage> { self.inner.token_usage.get().cloned() }

    /// Erase this engine's run state for a permanently purged chat: its
    /// journal files and token-usage rows. Idempotent. The caller has already
    /// checked that no turn is running.
    pub(crate) fn purge_chat_data(&self, chat_id: &str) -> Result<(), EngineError> {
        self.inner.journal.purge(chat_id)?;
        if let Some(usage) = self.token_usage() {
            usage.request_delete_chat(chat_id);
        }
        Ok(())
    }

    /// Read-side backfill for chats that ran before `actual_model` existed:
    /// fill it from the `SessionStarted` events the run journal kept. Only
    /// touches chats with no recorded model, and skips ones whose journal has not
    /// grown since a pass found nothing; returns how many were filled.
    pub fn backfill_actual_models(&self) -> usize {
        let Some(ws) = self.inner.workspace() else {
            return 0;
        };
        let Ok(chats) = ws.read_chats() else {
            return 0;
        };
        let mut filled = 0;
        for chat in chats {
            if chat.actual_model.is_some() {
                continue;
            }
            // A journal that already answered "no model" is only reread once
            // it has grown (a new run appended events).
            let len = self.inner.journal.byte_len(&chat.id);
            if self.inner.journal.model_checked_len(&chat.id) == Some(len) {
                continue;
            }
            if let Some(model) = self.inner.journal_actual_model(&chat.id) {
                ws.set_chat_actual_model(&chat.id, &model);
                filled += 1;
            } else {
                self.inner.journal.mark_model_checked(&chat.id, len);
            }
        }
        filled
    }

    pub fn new(
        device_id: String,
        journal: Arc<RunJournal>,
        registry: Arc<HarnessRegistry>,
    ) -> Self {
        let (sessions_tx, _) = watch::channel(Vec::new());
        let (worker_signals, _) = broadcast::channel(256);
        Self {
            inner: Arc::new(Inner {
                device_id,
                journal,
                registry,
                doc_host: Mutex::new(None),
                runs: Mutex::new(HashMap::new()),
                transitions: Mutex::new(HashMap::new()),
                status_publication: Mutex::new(()),
                queued_steer_recovery: Mutex::new(HashMap::new()),
                undelivered_claims: Mutex::new(HashSet::new()),
                outcome_finalizing: Mutex::new(HashSet::new()),
                hubs: Mutex::new(HashMap::new()),
                statuses: Mutex::new(HashMap::new()),
                usage_limits: Mutex::new(HashMap::new()),
                errored_codes: Mutex::new(HashMap::new()),
                sessions_tx,
                worker_signals,
                awaiting_inputs: Mutex::new(HashMap::new()),
                restart_grants: Mutex::new(HashMap::new()),
                recovery_signals: Mutex::new(Vec::new()),
                shutting_down: AtomicBool::new(false),
                turn_failures: Mutex::new(HashMap::new()),
                auto_capture_friction: AtomicBool::new(true),
                friction_approvals: Mutex::new(HashMap::new()),
                last_requests: Mutex::new(HashMap::new()),
                side_fork_failed: Mutex::new(std::collections::HashSet::new()),
                retry_claims: Mutex::new(std::collections::HashSet::new()),
                dispatch_reservations: Mutex::new(HashMap::new()),
                dispatch_locks: Mutex::new(HashMap::new()),
                turn_quota: OnceLock::new(),
                quota_off: std::sync::atomic::AtomicBool::new(false),
                harness_sessions: Mutex::new(HashMap::new()),
                titles: OnceLock::new(),
                token_usage: OnceLock::new(),
                context_swap: OnceLock::new(),
                chat_start_notice: Mutex::new(None),
                permission_rules: Mutex::new(Arc::new(crate::permission_rules::PermissionRules::new(
                    crate::permission_rules::PermissionRules::default_path(),
                ))),
                managed_accounts: OnceLock::new(),
                generated_images: OnceLock::new(),
                turn_listener: OnceLock::new(),
                assistant_text_listener: OnceLock::new(),
                context_reset_confirmed: Mutex::new(std::collections::HashSet::new()),
                agent_tokens: AgentTokens::new(),
                fail_next_user_write: Mutex::new(HashSet::new()),
                agent_tools_launch: Mutex::new(AgentToolsLaunch::from_current_exe()),
            }),
        }
    }

    /// The live per-Run agent-tool tokens (the agent RPC surface
    /// authenticates against these).
    pub fn agent_tokens(&self) -> Arc<AgentTokens> {
        self.inner.agent_tokens.clone()
    }

    /// Make the next user-message write for `chat_id`, after a prompt has been
    /// accepted into a run's mailbox, fail. For tests of that error path.
    #[doc(hidden)]
    pub fn fail_next_user_write(&self, chat_id: &str) {
        lock(&self.inner.fail_next_user_write).insert(chat_id.to_owned());
    }

    /// Override how injected `zeron mcp` servers reach this engine (`None`
    /// turns agent tools off). Default: this executable's `mcp` subcommand
    /// on `MAST_IPC_PORT`.
    pub fn set_agent_tools_launch(&self, launch: Option<AgentToolsLaunch>) {
        *lock(&self.inner.agent_tools_launch) = launch;
    }

    /// The token lease and injection for one Run: only for a Chat in a
    /// Space, on a harness that injects MCP servers, with agent tools on.
    /// Projectless Chats and other harnesses get nothing (no error).
    fn agent_tools_for(
        &self,
        chat_id: &str,
        run_id: &str,
        harness: &dyn Harness,
    ) -> Option<(AgentTokenLease, AgentToolsInjection)> {
        if !harness.supports_agent_tools() {
            return None;
        }
        let launch = lock(&self.inner.agent_tools_launch).clone()?;
        let workspace = self.inner.workspace()?;
        let chat = workspace.chat(chat_id).ok().flatten()?;
        // A chat with no Space gets tools only as this device's Mast Manager;
        // its token carries no Space, and authenticate re-checks the
        // designation on every call.
        let space_id = match chat.space_id.clone().filter(|space| !space.is_empty()) {
            Some(space_id) => space_id,
            None if chat.device_id == self.inner.device_id
                && self
                    .inner
                    .agent_tokens
                    .personal_assistant()
                    .is_assistant(&chat, || workspace.read_chats().unwrap_or_default()) =>
            {
                String::new()
            }
            None => return None,
        };
        let lease = self
            .inner
            .agent_tokens
            .mint(chat_id, run_id, &space_id, &self.inner.device_id);
        let Some(mut injection) = launch.injection_for_harness(
            lease.token(),
            harness.id(),
            chat.parent_chat_id.is_some(),
        ) else {
            // Only when this engine has no bound IPC port: the Run would start
            // with no mast-agent tools, which the agent cannot see or fix.
            tracing::warn!(
                chat = %chat_id,
                harness = ?harness.id(),
                "starting a Run without agent tools: this engine has no bound IPC port"
            );
            return None;
        };
        // The harness scrubs a sandboxed worker's child environment (P12) only
        // on this flag; it cannot see roles itself.
        stamp_worker_flag(&mut injection, self.is_task_worker_chat(&chat, &space_id));
        // The lean tool policy is harness-neutral; each adapter translates it.
        let spec = workspace.chat_task_spec(&chat.id, &space_id);
        if harness.id() == HarnessId::ClaudeCode
            && isolates_claude_settings(
                chat.parent_chat_id.is_some(),
                spec.as_ref(),
                workspace.chat_launch_role(&chat.id).as_deref(),
            )
        {
            let space = workspace.space(&space_id).ok().flatten()
                .filter(|space| space.device_id == self.inner.device_id);
            let root = space.as_ref().map(|space| std::path::Path::new(&space.path));
            injection.claude_worker_setting_sources = Some(claude_worker_setting_sources(root));
        }
        let launch_role = workspace.chat_launch_role(&chat.id);
        if workspace.standing_role_of_chat(&chat.id).is_none() {
            injection.autonomous_leaf = autonomous_launch_role(
                chat.parent_chat_id.is_some(), spec.as_ref(), launch_role.as_deref(),
            ).is_some_and(|role| role != mast_proto::LaunchRole::Coordinator);
        }
        injection.tool_policy = launch_tool_policy_for(
            chat.parent_chat_id.is_some(),
            spec,
        );
        // The user's own `mast mcp` servers duplicate this chat's injected
        // server; they are left out unless the Space keeps them.
        injection.keep_user_mast_servers = !space_id.is_empty()
            && workspace.keep_user_mast_servers(&space_id);
        Some((lease, injection))
    }

    fn launch_context_profile(&self, chat_id: &str) -> Option<mast_proto::context_profile::ContextProfile> {
        use mast_proto::context_profile::ProfileRole;

        let workspace = self.inner.workspace()?;
        let chat = workspace.chat(chat_id).ok().flatten()?;
        let space_id = chat.space_id.as_deref()?;
        let space = workspace.space(space_id).ok().flatten()?;
        // Read the Space profile on the execution host. Project/item layering
        // belongs to the profile compiler, not the launch adapters.
        if space.device_id != self.inner.device_id {
            return None;
        }
        let files = crate::context_profile::load_files(&[std::path::PathBuf::from(space.path)]);
        let (profiles, problems) = crate::context_profile::parse_profiles(files.profiles.as_deref().unwrap_or_default());
        for problem in files.diagnostics.iter().filter(|problem| problem.file == "context.toml").chain(&problems) {
            tracing::warn!(space = space_id, message = %problem.message, "context profile configuration");
        }
        if profiles.is_empty() {
            return None;
        }
        let role = if chat.parent_chat_id.is_none() {
            ProfileRole::Interactive
        } else {
            child_role(&workspace, chat_id, Some(space_id))
        };
        Some(profiles.for_role(role))
    }

    /// Whether `chat` runs as a task worker: a child chat whose assigned task
    /// is an Implementer, TestAuthor or DocWriter with a required report, and
    /// that holds no standing role, admin grant or assistant designation.
    /// Anything undecidable (no workspace, no spec) is not a worker.
    fn is_task_worker_chat(&self, chat: &mast_proto::Chat, space_id: &str) -> bool {
        let Some(workspace) = self.inner.workspace() else {
            return false;
        };
        let spec = workspace.chat_task_spec(&chat.id, space_id);
        is_task_worker(
            chat.parent_chat_id.is_some(),
            workspace.standing_role_of_chat(&chat.id).is_some(),
            self.inner.agent_tokens.admin().live(&chat.id).is_some()
                || self
                    .inner
                    .agent_tokens
                    .personal_assistant()
                    .is_assistant(chat, || workspace.read_chats().unwrap_or_default()),
            crate::agent_tools::assigned_catalog_role(spec.as_ref()),
        )
    }

    /// Wire the doc host (called once at engine assembly; the two services are mutually
    /// referential by design — sessions stream into docs, docs execute commands here).
    pub fn set_doc_host(&self, host: DocHost) {
        // First set wins (the OnceLock contract this slot replaced).
        let mut slot = lock(&self.inner.doc_host);
        if slot.is_none() {
            *slot = Some(host);
        }
    }

    /// Sever the doc-host back-edge (runtime retirement; the doc host's
    /// `shutdown_workers` clears its own sessions edge). Every access site
    /// already treats a missing doc host as "not wired".
    pub fn clear_doc_host(&self) {
        lock(&self.inner.doc_host).take();
    }

    /// Recover a full tool payload from the host's durable run journal.
    ///
    /// Thin transcript docs retain only stats plus a sidecar ref. Older runs
    /// can therefore have a valid ref but no local cache (and a missed edge
    /// upload). The journal is the durable source that still contains the
    /// original `ToolResult`; scan newest-first because tool ids may be reused
    /// by a resumed harness and the sidecar key is latest-write-wins too.
    pub(crate) fn tool_blob_from_journal(
        &self,
        chat_id: &str,
        part_id: &str,
        is_diff: bool,
    ) -> Result<Option<String>, EngineError> {
        let found = self.inner.journal.find_rev(chat_id, |_, mut event| {
            // Subagent traffic is journaled on the parent chat wrapped in one
            // or more routing envelopes. Its thin child doc uses the leaf
            // tool id for the same sidecar contract, so unwrap all envelopes.
            while let AgentEvent::Subagent { event: inner, .. } = event {
                event = *inner;
            }
            let AgentEvent::ToolResult {
                id, output, diff, ..
            } = event
            else {
                return None;
            };
            if id != part_id {
                return None;
            }
            Some(if is_diff {
                diff.map(|diff| serde_json::to_string(&diff))
                    .transpose()
                    .map_err(|err| EngineError::Other(format!("tool diff serialize: {err}")))
            } else {
                Ok(output.filter(|text| !text.trim().is_empty()))
            })
        })?;
        found.unwrap_or(Ok(None))
    }

    /// Bind generated-image intake to the same profile store used by attachment RPCs.
    pub fn set_generated_images(
        &self,
        uploads: crate::uploads::Uploads,
        allowed_root: std::path::PathBuf,
    ) {
        let _ = self.inner.generated_images.set((uploads, allowed_root));
    }

    /// Wire the chat auto-titler (called once at engine assembly). After each
    /// completed exchange the run task fires it for still-untitled chats.
    pub fn set_titles(&self, titles: crate::titles::TitleGenerator) {
        let sessions = Arc::downgrade(&self.inner);
        titles.set_quota(Arc::new(
            move |harness: HarnessId, account_id: Option<String>, model: Option<String>| {
                let sessions = sessions.clone();
                futures::FutureExt::boxed(async move {
                    let Some(inner) = sessions.upgrade() else {
                        return Err("the engine stopped".into());
                    };
                    let usage = inner.token_usage.get().cloned();
                    match inner.turn_gate() {
                        Some(gate) => {
                            gate.admit_optional(
                                harness,
                                model.as_deref(),
                                account_id.as_deref(),
                                usage,
                            )
                            .await
                        }
                        None => Ok(None),
                    }
                })
            },
        ));
        let _ = self.inner.titles.set(titles);
    }

    /// Point Rules mode at a different settings file (tests, other profiles).
    pub fn set_permission_rules_path(&self, path: std::path::PathBuf) {
        *lock(&self.inner.permission_rules) =
            Arc::new(crate::permission_rules::PermissionRules::new(path));
    }

    pub fn permission_rules(&self) -> Arc<crate::permission_rules::PermissionRules> {
        lock(&self.inner.permission_rules).clone()
    }

    /// Wire per-project accounts (called once at engine assembly).
    pub fn set_managed_accounts(&self, accounts: crate::managed_accounts::ManagedAccounts) {
        let _ = self.inner.managed_accounts.set(accounts);
    }

    /// Pin a new chat to a managed account chosen at launch (Start Chat's
    /// account chip). A no-op for a chat that is already pinned.
    pub fn pin_chat_account(
        &self,
        chat_id: &str,
        harness: mast_proto::HarnessId,
        account_id: &str,
    ) -> Result<(), crate::EngineError> {
        match self.inner.managed_accounts.get() {
            Some(accounts) => accounts.pin_chat(chat_id, harness, account_id),
            None => Err(crate::EngineError::Other(
                "per-project accounts are not available here".into(),
            )),
        }
    }

    pub(crate) fn has_managed_account(&self, harness: HarnessId, account: &str) -> bool {
        self.inner.managed_accounts.get().is_some_and(|accounts| accounts.has_account(harness, account))
    }

    pub(crate) async fn reserve_dispatch(&self, chat: &str) -> Option<DispatchReservation> {
        let _dispatch = self.lock_dispatch(chat).await;
        if self.worker_swap_holds_turn(chat) { return None; }
        *lock(&self.inner.dispatch_reservations).entry(chat.to_owned()).or_default() += 1;
        Some(DispatchReservation { inner: self.inner.clone(), chat: chat.to_owned() })
    }

    /// [`Self::reserve_dispatch`] for a queued row. A worker a completed swap
    /// replaced runs none: the swap's queue forward moves its rows to the
    /// successor. A drain that read the chat before the swap ended can reach
    /// here after it, and nothing else stops the old worker then. The swap
    /// cannot finish while the reservation is held, and a finished swap stays
    /// finished, so the check after the lock is sound.
    pub(crate) async fn reserve_queue_dispatch(&self, chat: &str) -> Option<DispatchReservation> {
        let reservation = self.reserve_dispatch(chat).await?;
        let replaced = self.inner.workspace()
            .is_some_and(|workspace| crate::credit_fallback::worker_swap_completed_to(&workspace, chat).is_some());
        (!replaced).then_some(reservation)
    }

    /// Read while holding the source dispatch lock.
    pub(crate) fn dispatch_reserved(&self, chat: &str) -> bool {
        lock(&self.inner.dispatch_reservations).contains_key(chat)
    }

    pub(crate) fn worker_swap_holds_turn(&self, chat: &str) -> bool {
        self.inner.workspace().is_some_and(|workspace| crate::credit_fallback::worker_swap_holds_turn(&workspace, chat))
    }

    pub(crate) fn managed_accounts(&self) -> Option<crate::managed_accounts::ManagedAccounts> {
        self.inner.managed_accounts.get().cloned()
    }

    pub(crate) fn chat_account_pin(&self, chat_id: &str, harness: HarnessId) -> Option<String> {
        self.inner
            .managed_accounts
            .get()?
            .chat_pin(chat_id, harness)
    }

    /// Wire the turn-start listener (called once at engine assembly).
    pub fn set_turn_listener(&self, listener: TurnListener) {
        let _ = self.inner.turn_listener.set(listener);
    }

    /// Wire the completed-assistant-text listener (called once at engine
    /// assembly; the planning artifact marker fallback).
    pub fn set_assistant_text_listener(&self, listener: AssistantTextListener) {
        let _ = self.inner.assistant_text_listener.set(listener);
    }

    /// Resolve a chat cwd exactly as run dispatch does. Non-agent surfaces
    /// (terminal and command discovery) must not accidentally revive the old
    /// behavior where project-less chats ran from the person's HOME.
    pub(crate) fn resolve_cwd(&self, chat_id: &str, cwd: &str) -> Result<String, EngineError> {
        self.inner.resolve_dispatch_cwd(chat_id, cwd)
    }

    /// The bound-Chat resume check of a plain (instruction-free) dispatch,
    /// run BEFORE anything is written: a stored native session from another
    /// folder (`resumeRootMismatch`) or a malformed binding (`configInvalid`)
    /// rejects here instead of after the user message landed. Unbound Chats,
    /// explicit resumes, and instruction-bearing requests (planned by
    /// `preflight_instructions`) pass.
    pub(crate) fn preflight_resume(
        &self,
        chat_id: &str,
        request: &RunRequest,
    ) -> Result<(), EngineError> {
        if request.resume.is_some() || request.instructions.is_some() {
            return Ok(());
        }
        let bound = match self.inner.workspace() {
            Some(ws) => ws.checked_chat_execution_binding(chat_id)?.is_some(),
            None => false,
        };
        if !bound {
            return Ok(());
        }
        self.inner
            .checked_resume_for(chat_id, &request.cwd)
            .map(|_| ())
    }

    fn note_turn_start(&self, chat_id: &str, cwd: &str) {
        if let Some(listener) = self.inner.turn_listener.get() {
            listener(chat_id, cwd);
        }
    }

    /// The context a follow-up chat's first turn starts from: the finished
    /// scheduled run's final result and where to find the run, never its full
    /// transcript. `None` for any other chat or turn, so it holds across
    /// retries of the turn and never leaks into later ones. The seed rides
    /// the first message that is not a slash command, because a command has
    /// to stay first in what the agent receives: a reply that opens with a
    /// command is delivered as typed and the seed waits for the next message.
    fn followup_seed(&self, chat_id: &str, user_id: &str, handle: &ChatDocHandle) -> Option<String> {
        let workspace = self.inner.workspace()?;
        let run_id = workspace.chat(chat_id).ok().flatten()?.followup_of?;
        if handle.doc().first_plain_user_message_id().as_deref() != Some(user_id) {
            return None;
        }
        let run = workspace.chat(&run_id).ok().flatten()?;
        let task = run
            .scheduled_task_info
            .as_ref()
            .map(|task| task.task_name.clone())
            .or(run.scheduled_task.clone())
            .unwrap_or_else(|| "a scheduled task".into());
        let result = self
            .doc_handle(&run_id)
            .ok()
            .and_then(|run_doc| run_doc.doc().read_entries().ok())
            .and_then(|entries| {
                entries.into_iter().rev().find_map(|entry| {
                    if entry.role != MessageRole::Assistant {
                        return None;
                    }
                    let text = entry
                        .parts
                        .iter()
                        .filter_map(|part| match part {
                            MessagePart::Text { text, .. } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    (!text.trim().is_empty()).then_some(text)
                })
            });
        Some(followup_seed_text(&task, &run_id, result.as_deref()))
    }

    fn doc_handle(&self, chat_id: &str) -> Result<Arc<ChatDocHandle>, EngineError> {
        let host = self
            .inner
            .doc_host()
            .ok_or_else(|| EngineError::Other("doc host not wired into sessions engine".into()))?;
        host.open(chat_id)
    }

    /// Status watch: the full session list, re-sent on every transition.
    pub fn watch_sessions(&self) -> watch::Receiver<Vec<Session>> {
        self.inner.sessions_tx.subscribe()
    }

    pub fn watch_worker_signals(&self) -> broadcast::Receiver<WorkerSignal> {
        self.inner.worker_signals.subscribe()
    }

    /// Signals boot recovery raised before the first subscriber. Taken once,
    /// after subscribing, so none is lost and none is seen twice.
    pub fn take_recovery_signals(&self) -> Vec<WorkerSignal> {
        std::mem::take(&mut *lock(&self.inner.recovery_signals))
    }

    /// Record a failed agent-tool dispatch only while its token's run is live.
    pub fn note_agent_tool_failure(&self, chat_id: &str, run_id: &str, tool: &str, error: &str) {
        let runs = lock(&self.inner.runs);
        if !runs.get(chat_id).is_some_and(|run| run.run_id == run_id) { return; }
        let mut failures = lock(&self.inner.turn_failures);
        let failure = failures.entry(chat_id.to_owned()).or_default();
        failure.count += 1;
        if failure.tools.len() < 10 && !failure.tools.iter().any(|name| name == tool) {
            failure.tools.push(tool.to_owned());
        }
        drop(failures);
        drop(runs);
        let code = error.split_once(": ").map(|(code, _)| code.rsplit('/').next().unwrap_or(code)).unwrap_or("failed");
        self.inner.capture_friction(chat_id, mast_proto::FrictionKind::ToolFailure, &format!("{tool} refused: {code}"), error, None);
    }

    pub fn auto_capture_friction(&self) -> bool {
        self.inner.auto_capture_friction.load(Ordering::Relaxed)
    }

    pub fn all_spaces_friction_granted(&self, space_id: &str) -> bool {
        self.inner.registry.friction_settings().all_spaces_read_grants.contains(space_id)
    }

    /// Enable or disable automatic friction capture for this engine.
    pub fn set_auto_capture_friction(&self, enabled: bool) {
        self.inner.auto_capture_friction.store(enabled, Ordering::Relaxed);
    }

    /// Space `ApprovalRule` ids (comma-joined) that allow this command, if any.
    pub(crate) fn match_build_rule(&self, chat_id: &str, argv: &[String], cwd: &str) -> Option<String> {
        self.inner.match_space_rule_for_command(chat_id, &serde_json::Value::String(shell_words::join(argv)), cwd, true)
    }

    /// Space `ApprovalRule` ids (comma-joined) that allow this command in `space_id`, matched with
    /// no chat: the approved-build sweep has none it can rely on. Only a command run under the
    /// Space's own folder matches, for any harness; anything else matches nothing, which sends the
    /// build to an approval card.
    pub(crate) fn match_build_rule_in_space(&self, space_id: &str, argv: &[String], cwd: &str) -> Option<String> {
        use mast_proto::work_outline::ApprovalRuleHarness;
        let ws = self.inner.workspace()?;
        let space = ws.space(space_id).ok()??;
        if space.device_id != self.inner.device_id { return None; }
        let snapshot = mast_doc::materialize_work_outline(space_id, &ws.work_outline_inputs(space_id));
        let space_root = std::path::Path::new(&space.path);
        if !std::path::Path::new(cwd).canonicalize().ok()?.starts_with(space_root.canonicalize().ok()?) {
            return None;
        }
        let command = serde_json::Value::String(shell_words::join(argv));
        let rules = crate::approval_commands::matching_rules(
            &command, ApprovalRuleHarness::Any, std::path::Path::new(cwd), &[space_root], &snapshot.space_settings.approval_rules,
        )?;
        let mut ids = rules.iter().map(|rule| rule.id.as_str()).collect::<Vec<_>>();
        ids.sort_unstable();
        ids.dedup();
        let labels = ids.join(", ");
        (labels.chars().count() <= 118).then_some(labels)
    }

    pub(crate) fn record_build_rule_use(&self, chat_id: &str, rule_ids: &str, command: &str) {
        self.inner.record_build_rule_use(chat_id, rule_ids, command);
    }

    /// Harness for the authenticated live run, when it is still active.
    pub fn run_harness(&self, chat_id: &str, run_id: &str) -> Option<HarnessId> {
        lock(&self.inner.runs).get(chat_id).filter(|run| run.run_id == run_id).map(|run| run.runtime_config.harness_id)
    }

    /// Clamp corrupt or unreasonable reset dates to eight days from observation.
    fn cap_usage_limit_reset(at: i64) -> i64 {
        at.min(chrono::Utc::now().timestamp_millis().saturating_add(8 * 24 * 60 * 60 * 1000))
    }

    /// Reset deadline of the latest usage-limited run, if known.
    pub(crate) fn usage_limit_reset(&self, chat_id: &str) -> Option<i64> {
        if let Some(cached) = lock(&self.inner.usage_limits).get(chat_id).copied() {
            return cached;
        }
        let recovered = self.inner.journal.find_rev(chat_id, |_, event| match event {
            AgentEvent::Error { code: Some(code), resets_at: Some(at), .. }
                if matches!(code.as_str(), "usage_5h" | "usage_weekly" | "usage_weekly_model") => Some(Some(at)),
            AgentEvent::SessionStarted { .. } => Some(None),
            _ => None,
        }).ok().flatten().flatten().map(Self::cap_usage_limit_reset);
        *lock(&self.inner.usage_limits).entry(chat_id.to_owned()).or_insert(recovered)
    }

    pub fn session_status(&self, chat_id: &str) -> Option<Session> {
        lock(&self.inner.statuses).get(chat_id).cloned()
    }

    /// Settle a chat whose work moved on (a successor took it over) so its
    /// `Errored` status stops counting as needing the user. Only the status
    /// changes: the error text stays in the transcript, and a later turn on the
    /// chat starts normally. A chat with a live run, or one that is not errored,
    /// is left alone. The in-memory session wins; after a restart the persisted
    /// row is the only record of the error, so that one is rewritten.
    pub fn settle_continued(&self, chat_id: &str) -> bool {
        let transition = self.inner.transition(chat_id);
        let fence = lock(&transition);
        if lock(&self.inner.runs).contains_key(chat_id) { return false; }
        let live = lock(&self.inner.statuses).get(chat_id).map(|session| session.status);
        match live {
            Some(SessionStatus::Errored) => {
                let closed = self.inner.update_status(chat_id, SessionStatus::Idle, false, None);
                drop(fence);
                self.inner.publish_transition(chat_id, closed);
                true
            }
            Some(_) => false,
            None => {
                let Some(workspace) = self.inner.workspace() else { return false };
                let Some(mut session) = workspace.session(chat_id).filter(|s| s.status == SessionStatus::Errored) else {
                    return false;
                };
                session.status = SessionStatus::Idle;
                session.started_at = None;
                session.updated_at = Utc::now();
                workspace.record_session(&session);
                true
            }
        }
    }

    /// A scheduled turn can finish before shutdown and before the scheduler
    /// observes its live status. Check the recovered journal on the next boot.
    pub(crate) fn last_journaled_turn_outcome(
        &self,
        chat_id: &str,
    ) -> Result<Option<DoneStatus>, EngineError> {
        Ok(self
            .inner
            .journal
            .find_rev(chat_id, |_, event| {
                Some(match event {
                    AgentEvent::Done { status, .. } => Some(status),
                    _ => None,
                })
            })?
            .flatten())
    }

    pub(crate) fn message_turn_outcome(&self, chat_id: &str, message_id: &str) -> Result<Option<DoneStatus>, EngineError> {
        let outcome = self.inner.journal.message_outcome(chat_id, message_id)?;
        if outcome == Some(DoneStatus::Interrupted) && self.inner.journal.graceful_restart_marked(chat_id) {
            return Ok(None);
        }
        Ok(outcome)
    }

    pub(crate) fn message_outcome_finalizing(&self, chat_id: &str, message_id: &str) -> bool {
        lock(&self.inner.outcome_finalizing).contains(&(chat_id.to_owned(), message_id.to_owned()))
    }

    pub(crate) fn message_restart_pending(&self, chat_id: &str) -> bool {
        self.inner.journal.graceful_restart_marked(chat_id)
    }

    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub fn test_message_turn_outcome(&self, chat_id: &str, message_id: &str) -> Result<Option<DoneStatus>, EngineError> {
        self.message_turn_outcome(chat_id, message_id)
    }

    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub fn test_outcome_journal_fault(&self, fault: u8) {
        self.inner.journal.test_outcome_fault(fault);
    }

    #[cfg(test)]
    pub(crate) fn set_test_status(&self, chat_id: &str, status: SessionStatus) {
        self.inner.set_status(chat_id, status, true);
    }

    #[cfg(test)]
    pub(crate) fn set_test_status_time(&self, chat_id: &str, at: chrono::DateTime<Utc>) {
        if let Some(session) = lock(&self.inner.statuses).get_mut(chat_id) { session.updated_at = at; }
    }

    pub(crate) fn harness_installed(&self, harness: HarnessId) -> bool {
        self.inner.registry.installed_for(harness)
    }

    /// The reasoning levels a harness offers when it is installed on this
    /// host, or `None` when it is not listed or its CLI is not installed (a
    /// launch could not run on it). Catalog lookup only — never spawns.
    pub(crate) fn reasoning_levels_of(&self, harness: HarnessId) -> Option<Vec<mast_proto::ReasoningLevel>> {
        self.inner
            .registry
            .descriptors()
            .into_iter()
            .find(|d| d.id == harness && d.installed)
            .map(|d| d.reasoning_levels)
    }

    /// The models a harness lists, for reading the context windows it offers:
    /// the catalog the model editor and picker show (cache, live discovery and
    /// the `models.json` overlay), so a launch applies the window the editor
    /// named. It waits for discovery, bounded, and fails rather than guess; an
    /// unregistered harness lists nothing.
    pub(crate) async fn window_catalog(&self, root: &std::path::Path, harness: HarnessId) -> Result<Vec<mast_proto::Model>, String> {
        let Ok(resolved) = self.inner.registry.resolve(harness) else {
            return Ok(Vec::new());
        };
        crate::model_catalogs::window_models(
            root,
            resolved,
            std::time::Duration::from_secs(60),
            std::time::Duration::from_secs(2),
        )
        .await
    }

    /// Whether this harness takes a prompt *during* a turn, rather than only at
    /// the boundary between turns. The queue drain's central question: a
    /// mid-turn agent gets the message now, everything else holds it until the
    /// turn ends. Catalog lookup only — never spawns.
    pub fn steers_mid_turn(&self, harness: HarnessId) -> bool {
        self.inner
            .registry
            .descriptors()
            .iter()
            .find(|d| d.id == harness)
            .is_some_and(HarnessDescriptor::steers_mid_turn)
    }

    /// Whether this chat has a turn in flight — streaming, or parked on a
    /// question it is still owed an answer to (see [`is_active`]). A persistent
    /// session parked BETWEEN turns is not: it holds a warm child with nothing
    /// outstanding, and takes the next prompt straight through its mailbox.
    pub fn turn_in_flight(&self, chat_id: &str) -> bool {
        lock(&self.inner.statuses)
            .get(chat_id)
            .is_some_and(is_active)
    }

    /// Run a synchronous delivery decision while input status cannot change.
    pub(crate) fn unless_awaiting_input<T>(&self, chat_id: &str, f: impl FnOnce() -> T) -> Option<T> {
        let statuses = lock(&self.inner.statuses);
        if statuses.get(chat_id).is_some_and(|session| session.status == SessionStatus::AwaitingInput) {
            None
        } else {
            Some(f())
        }
    }

    /// Whether this engine holds a live run (in-flight turn OR a warm
    /// persistent child parked between turns) for the chat. Close-out uses
    /// this: tearing down a worktree under a warm child would pull its cwd
    /// out from under it.
    pub fn has_live_run(&self, chat_id: &str) -> bool {
        lock(&self.inner.runs).contains_key(chat_id)
    }

    /// Any run currently working or blocked on input — the auto-updater's
    /// "don't restart from under a session" gate.
    pub fn any_active(&self) -> bool {
        lock(&self.inner.statuses).values().any(is_active)
    }

    /// The last request dispatched for a chat (steer→new-turn fallback).
    ///
    /// Its Work Outline instructions are stripped: every follow-up built from
    /// it takes the revision its own Turn is pinned to (dispatch resolves it
    /// from the live Execution Session or the journal sidecar), never a copy
    /// of whatever the previous request carried.
    pub fn last_request(&self, chat_id: &str) -> Option<RunRequest> {
        lock(&self.inner.last_requests)
            .get(chat_id)
            .cloned()
            .map(|mut request| {
                request.instructions = None;
                // A fork happens once, on a side chat's first run; any re-run
                // resumes (or decides afresh) instead.
                request.fork_from = None;
                // A new turn built from this config says for itself who
                // started it; the last turn's origin never carries over.
                request.origin = mast_proto::TurnOrigin::Agent;
                request
            })
    }

    /// The harness's instruction-delivery declaration (may run a cached CLI
    /// probe on first use).
    pub fn instruction_support(
        &self,
        harness: HarnessId,
    ) -> Result<InstructionSupport, EngineError> {
        Ok(self.inner.registry.resolve(harness)?.instruction_support())
    }

    /// The revision the chat's LIVE Execution Session received: `None` when
    /// no run is live, `Some(None)` for a live session without instructions.
    pub fn live_instruction_pin(&self, chat_id: &str) -> Option<Option<InstructionRevisionPin>> {
        lock(&self.inner.runs)
            .get(chat_id)
            .map(|h| h.runtime_config.instructions.clone())
    }

    /// The sender confirmed that applying a new revision may start a fresh
    /// native session for this user message (`FreshSession` harnesses).
    pub fn confirm_context_reset(&self, message_id: &str) {
        lock(&self.inner.context_reset_confirmed).insert(message_id.to_string());
    }

    /// The revision a Turn (by user message id) was already dispatched with,
    /// from the journal sidecar.
    pub(crate) fn turn_instruction_pin(
        &self,
        chat_id: &str,
        message_id: &str,
    ) -> Option<InstructionRevisionPin> {
        self.inner.journal.instruction_turn(chat_id, message_id)
    }

    /// The revision an engine-built follow-up Turn runs under: the Turn's own
    /// pin (journal sidecar, keyed by user message id), else the live
    /// Execution Session's, else what the chat's last native session
    /// received. Never the newest or selected revision.
    pub(crate) fn followup_instruction_pin(
        &self,
        chat_id: &str,
        message_id: Option<&str>,
    ) -> Option<InstructionRevisionPin> {
        if let Some(pin) =
            message_id.and_then(|mid| self.inner.journal.instruction_turn(chat_id, mid))
        {
            return Some(pin);
        }
        if let Some(live) = self.live_instruction_pin(chat_id) {
            return live;
        }
        self.inner.journal.instruction_sidecar(chat_id)?.applied
    }

    /// What `keepInstructionSession` keeps for a Chat this engine hosts: the
    /// revision the chat's Execution Session received, as a plain `Run`
    /// without a pin would deliver it (the live session's, else what the
    /// last native session received per the journal sidecar). `Some(None)`:
    /// the session has no Work Outline instructions. `None`: this engine has
    /// no record (no live run, no sidecar), so the caller falls back to the
    /// reported Execution Session in the registry.
    pub fn kept_instruction_session(
        &self,
        chat_id: &str,
    ) -> Option<Option<InstructionRevisionPin>> {
        if let Some(live) = self.live_instruction_pin(chat_id) {
            return Some(live);
        }
        self.inner
            .journal
            .instruction_sidecar(chat_id)
            .map(|sidecar| sidecar.applied)
    }

    /// Decide what an instruction-bearing dispatch does with the native
    /// session, failing BEFORE anything is written: capability, the
    /// turn-boundary rule, and the context-reset confirmation of
    /// `FreshSession` harnesses. `Ok(None)` for requests without
    /// instructions.
    fn plan_instructions(
        &self,
        chat_id: &str,
        harness_id: HarnessId,
        request: &RunRequest,
        message_id: Option<&str>,
        context_reset_confirmed: bool,
    ) -> Result<Option<InstructionPlan>, EngineError> {
        let Some(delivery) = &request.instructions else {
            return Ok(None);
        };
        let support = self.instruction_support(harness_id)?;
        let strategy =
            crate::instruction_delivery::check_support(harness_id, &support, &delivery.envelope)
                .map_err(EngineError::Other)?;
        let pin = delivery.envelope.pin();
        if let Some(live) = self.live_instruction_pin(chat_id)
            && live.as_ref() != Some(&pin)
            && self.turn_in_flight(chat_id)
        {
            return Err(EngineError::Other(TURN_BOUNDARY_MESSAGE.into()));
        }
        let resume = match request.resume.clone() {
            Some(resume) => Some(resume),
            None => self.inner.checked_resume_for(chat_id, &request.cwd)?,
        };
        let transition = match &resume {
            None => InstructionTransition::Fresh,
            Some(native) => {
                let applied = self
                    .inner
                    .journal
                    .instruction_sidecar(chat_id)
                    .filter(|s| s.native_session_id.as_deref() == Some(native.as_str()))
                    .and_then(|s| s.applied);
                match applied {
                    Some(previous) if previous == pin => InstructionTransition::Continue,
                    // Unknown or none: the native session may carry anything
                    // (or nothing), so it is a replacement.
                    previous => InstructionTransition::Replace {
                        previous_revision_id: previous.map(|p| p.revision_id).unwrap_or_default(),
                    },
                }
            }
        };
        if let InstructionTransition::Replace {
            previous_revision_id,
        } = &transition
            && strategy == InstructionReplaceStrategy::FreshSession
        {
            if !context_reset_confirmed {
                return Err(EngineError::InstructionDelivery(Box::new(
                    mast_proto::InstructionDeliveryRejection {
                        outcome:
                            mast_proto::InstructionDeliveryOutcome::InstructionContextResetRequired {
                                harness: harness_id,
                                message_id: message_id.map(str::to_string),
                                revision_id: pin.revision_id.clone(),
                                revision_hash: pin.revision_hash.clone(),
                                previous_revision_id: Some(previous_revision_id.clone())
                                    .filter(|id| !id.is_empty()),
                            },
                        message: crate::instruction_delivery::context_reset_message(harness_id),
                    },
                )));
            }
            return Ok(Some(InstructionPlan {
                resume: None,
                transition: InstructionTransition::Fresh,
            }));
        }
        Ok(Some(InstructionPlan { resume, transition }))
    }

    /// The same checks dispatch runs, with no side effects: callers that
    /// write a user message before dispatching (the command executor) run
    /// this first so a rejected run never leaves an orphan prompt.
    pub(crate) fn preflight_instructions(
        &self,
        chat_id: &str,
        harness_id: HarnessId,
        request: &RunRequest,
        message_id: Option<&str>,
        context_reset_confirmed: bool,
    ) -> Result<(), EngineError> {
        self.plan_instructions(
            chat_id,
            harness_id,
            request,
            message_id,
            context_reset_confirmed,
        )
        .map(|_| ())
    }

    /// Subscribe to a chat's live event stream: returns the journal replay after
    /// `after_seq` plus a live receiver. Subscribe-then-replay ordering means overlap
    /// (dedupe by seq) rather than gaps.
    pub fn subscribe(
        &self,
        chat_id: &str,
        after_seq: u64,
    ) -> Result<(Vec<JournaledEvent>, broadcast::Receiver<JournaledEvent>), EngineError> {
        let rx = {
            let mut hubs = lock(&self.inner.hubs);
            hubs.entry(chat_id.to_string())
                .or_insert_with(|| broadcast::channel(1024).0)
                .subscribe()
        };
        let replay = self
            .inner
            .journal
            .replay(chat_id, after_seq)?
            .into_iter()
            .map(|(seq, event)| JournaledEvent { seq, event })
            .collect();
        Ok((replay, rx))
    }

    /// Start (or route) a run for `chat_id`.
    ///
    /// - The user message entry is written to the doc immediately (id = `message_id`).
    /// - A live steerable run receives the prompt as its next turn via the mailbox
    ///   (zeron's persistent-session routing); otherwise any live run is interrupted
    ///   first — never two runtimes driving one chat.
    pub async fn dispatch(
        &self,
        chat_id: &str,
        harness_id: HarnessId,
        request: RunRequest,
        message_id: Option<String>,
    ) -> Result<String, EngineError> {
        self.dispatch_with(chat_id, harness_id, request, message_id, false)
            .await
    }

    /// Serialize an automatic delivery decision with every new dispatch.
    pub(crate) async fn lock_dispatch(&self, chat_id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        // Lets a test learn that a caller is about to queue on the lock.
        self.inner.agent_tokens.manager_status().test_hook("dispatch_lock_wait", chat_id);
        let dispatch_lock = lock(&self.inner.dispatch_locks).entry(chat_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))).clone();
        dispatch_lock.lock_owned().await
    }

    pub(crate) fn set_turn_quota(&self, gate: TurnGate) {
        let _ = self.inner.turn_quota.set(gate);
    }

    pub(crate) fn has_turn_quota(&self) -> bool {
        self.inner.turn_gate().is_some()
    }

    #[cfg(debug_assertions)]
    pub(crate) fn test_disable_quota(&self) {
        self.inner.quota_off.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(debug_assertions)]
    pub(crate) fn test_enable_quota(&self) {
        self.inner.quota_off.store(false, std::sync::atomic::Ordering::SeqCst);
    }

    pub(crate) fn quota_activity(&self, store: Arc<mast_sync::DocsStore>) -> Activity {
        let sessions = Arc::downgrade(&self.inner);
        Arc::new(move || {
            // A hold whose command or chat is gone must not keep polling alive.
            if let Some(host) = sessions.upgrade().and_then(|sessions| sessions.doc_host()) {
                host.discard_stale_quota_holds();
            }
            store.has_held_quota_attempts().unwrap_or(false)
                || sessions.upgrade().is_some_and(|sessions| !lock(&sessions.runs).is_empty())
        })
    }

    /// Skip an automatic archive while a dispatch is in progress; holding
    /// this guard also prevents a new dispatch from starting during it.
    pub(crate) fn try_lock_dispatch(&self, chat_id: &str) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let dispatch_lock = lock(&self.inner.dispatch_locks).entry(chat_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))).clone();
        dispatch_lock.try_lock_owned().ok()
    }

    pub(crate) fn dispatch_with_guard<'a>(
        &'a self, chat_id: &'a str, harness_id: HarnessId, request: RunRequest,
        message_id: Option<String>, _guard: &'a tokio::sync::OwnedMutexGuard<()>,
    ) -> futures::future::BoxFuture<'a, Result<String, EngineError>> {
        Box::pin(self.dispatch_locked(chat_id, harness_id, request, message_id, false, None, false, None, None))
    }

    /// [`Self::dispatch`] with the startup-crash retry marker: the retry
    /// re-dispatches with `startup_retry = true`, which makes that attempt
    /// final (its own startup death surfaces instead of retrying again).
    /// Boxed future: `drive_run` re-enters this for that retry, and the
    /// erasure breaks the opaque-type cycle the recursion would otherwise form.
    fn dispatch_with<'a>(
        &'a self,
        chat_id: &'a str,
        harness_id: HarnessId,
        request: RunRequest,
        message_id: Option<String>,
        startup_retry: bool,
    ) -> futures::future::BoxFuture<'a, Result<String, EngineError>> {
        Box::pin(self.dispatch_inner(chat_id, harness_id, request, message_id, startup_retry, None, false, None, None))
    }

    pub(crate) async fn dispatch_retry(&self, chat_id: &str, harness_id: HarnessId, request: RunRequest, message_id: String, error_entry_id: String) -> Result<String, EngineError> {
        self.dispatch_inner(chat_id, harness_id, request, Some(message_id), false, Some(error_entry_id), false, None, None).await
    }

    /// Dispatch a queued row under a dispatch lock the caller already holds,
    /// so a decision made under that lock (an Interrupt send's "is a turn in
    /// flight?") cannot be overtaken by a revival or another dispatch before
    /// the dispatch itself runs. The lock is released as soon as the dispatch
    /// returns, as it was when this took the lock itself.
    pub(crate) async fn dispatch_with_queue(
        &self,
        chat_id: &str,
        harness_id: HarnessId,
        request: RunRequest,
        queued: QueuedSteer,
        guard: tokio::sync::OwnedMutexGuard<()>,
    ) -> Result<String, EngineError> {
        let run = self.dispatch_locked(
            chat_id, harness_id, request, Some(queued.item.id.clone()),
            false, None, false, Some(queued), None,
        ).await;
        drop(guard);
        let run = run?;
        self.inner.agent_tokens.manager_status().test_hook("queued_dispatch_return", chat_id);
        Ok(run)
    }

    fn retry_after_run<'a>(
        &'a self, chat_id: &'a str, run_id: &'a str, harness_id: HarnessId,
        request: RunRequest, message_id: String, force_fresh: bool,
    ) -> futures::future::BoxFuture<'a, Result<String, EngineError>> {
        Box::pin(async move {
            if self.has_turn_quota() && harness_id != HarnessId::Mock {
                let guard = self.lock_dispatch(chat_id).await;
                if !self.inner.is_retired_run(chat_id, run_id) {
                    return Ok(run_id.to_owned());
                }
                let command_id = mast_proto::derive_id(run_id, "provider-startup-retry");
                self.queue_provider_retry(chat_id, &command_id, request, message_id, None, force_fresh)?;
                self.set_status(chat_id, SessionStatus::Idle, false);
                drop(guard);
                return Ok(command_id);
            }
            self.dispatch_inner(
                chat_id, harness_id, request, Some(message_id), true,
                None, force_fresh, None, Some(run_id),
            ).await
        })
    }

    fn queue_provider_retry(
        &self, chat_id: &str, command_id: &str, request: RunRequest,
        message_id: String, error_entry_id: Option<String>, force_fresh: bool,
    ) -> Result<(), EngineError> {
        let host = self.inner.doc_host()
            .ok_or_else(|| EngineError::Other("Chat store unavailable".into()))?;
        host.queue_command_with_id(chat_id, command_id, mast_doc::SessionCommandPayload::RetryProviderTurn {
            request, message_id, error_entry_id, force_fresh,
        })?;
        host.persist_chat_now(chat_id)
    }

    pub(crate) async fn dispatch_provider_startup_retry(
        &self, chat_id: &str, harness_id: HarnessId, request: RunRequest,
        message_id: String, force_fresh: bool,
    ) -> Result<String, EngineError> {
        let _guard = self.lock_dispatch(chat_id).await;
        if self.has_live_run(chat_id) {
            return Err(EngineError::ProviderTurnBusy);
        }
        if self.last_user_prompt(chat_id).is_none_or(|(id, _)| id != message_id) {
            return Err(EngineError::Other("The interrupted turn is no longer available to retry".into()));
        }
        self.dispatch_locked(chat_id, harness_id, request, Some(message_id), true, None, force_fresh, None, None).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_inner(
        &self,
        chat_id: &str,
        harness_id: HarnessId,
        request: RunRequest,
        message_id: Option<String>,
        startup_retry: bool,
        retry_error: Option<String>,
        force_fresh: bool,
        queued: Option<QueuedSteer>,
        retrying_run: Option<&str>,
    ) -> Result<String, EngineError> {
        let _dispatch_guard = self.lock_dispatch(chat_id).await;
        self.dispatch_locked(chat_id, harness_id, request, message_id, startup_retry, retry_error, force_fresh, queued, retrying_run).await
    }

    #[allow(clippy::too_many_arguments)] // flat parameters; a params struct would reshape every caller
    async fn dispatch_locked(
        &self,
        chat_id: &str,
        harness_id: HarnessId,
        mut request: RunRequest,
        message_id: Option<String>,
        startup_retry: bool,
        retry_error: Option<String>,
        force_fresh: bool,
        queued: Option<QueuedSteer>,
        retrying_run: Option<&str>,
    ) -> Result<String, EngineError> {
        if self.worker_swap_holds_turn(chat_id) {
            return Err(EngineError::WorkerSwapInProgress);
        }
        if let Some(run_id) = retrying_run && !self.inner.is_retired_run(chat_id, run_id) {
            return Ok(run_id.to_owned());
        }
        if let Some(workspace) = self.inner.workspace() {
            // The one guard every run start passes: a chat a hand-off ended
            // never runs again, and is never un-archived to do so.
            if let Some(successor) = workspace.superseded_by(chat_id) {
                return Err(EngineError::Other(format!(
                    "this chat was handed off to chat {successor}; only the successor can act")));
            }
            if let Some(chat) = workspace.chat(chat_id)? && chat.archived {
                // An archived side chat stops for good (`retire_side_chat`):
                // a queued row or resume that raced the archive is refused,
                // never started, and never un-archives it.
                if chat.is_side_chat() {
                    return Err(EngineError::Other("this side chat was archived; it does not run again".into()));
                }
                workspace.set_chat_archived(chat_id, false)?;
            }
        }
        let user_retry = retry_error.is_some();
        if let Some(error_id) = retry_error {
            let entries = self.doc_handle(chat_id)?.doc().read_entries()?;
            let latest_user = entries.iter().rposition(|entry| entry.role == MessageRole::User);
            let latest_error = latest_user.and_then(|ix| entries[ix + 1..].iter().rev().find(|entry|
                entry.parts.iter().any(|part| matches!(part, MessagePart::Error { .. }))));
            let still_errored = matches!(self.inner.journal.last_event(chat_id).ok().flatten(),
                Some((_, AgentEvent::Done { status: DoneStatus::Errored, .. })));
            if self.has_live_run(chat_id) || !still_errored
                || latest_user.is_none_or(|ix| Some(&entries[ix].id) != message_id.as_ref())
                || latest_error.is_none_or(|entry| entry.id != error_id)
            {
                return Err(EngineError::Other("The failed turn is no longer available to retry".into()));
            }
        }
        // Project-less chats store the portable marker `~` (the creating
        // device cannot name a host-local path). Never expand that marker to
        // the person's real HOME: agent startup and broad file tools would
        // then probe Desktop/Documents/Music/Pictures and macOS attributes the
        // privacy prompts to Mast. Existing `~` chats migrate automatically
        // to a stable per-chat Mast-owned directory on their next dispatch.
        // A bound Chat's cwd is its validated execution root (the dispatch
        // chokepoint overwrote it); it is never remapped.
        request.cwd = self.inner.resolve_dispatch_cwd(chat_id, &request.cwd)?;
        // Engine-owned: only a side chat's first run sets it, below.
        request.fork_from = None;
        let side_chat = match self.inner.side_chat_row(chat_id) {
            Some(chat) if chat.archived => {
                return Err(EngineError::Other("this side chat was closed".into()));
            }
            Some(_) => {
                confine_side_chat(harness_id, &mut request);
                true
            }
            None => false,
        };
        // Work Outline instructions (acceptance 9-10): an engine-built
        // follow-up carries none of its own, so it takes the revision its
        // Turn is pinned to (sidecar by message id, else the live Execution
        // Session, else what the native session received) — never dropped,
        // never the newest. Everything here fails before any write.
        if request.instructions.is_none()
            && let Some(pin) = self.followup_instruction_pin(chat_id, message_id.as_deref())
        {
            let host = self
                .inner
                .doc_host()
                .ok_or_else(|| EngineError::Other("doc host not wired".into()))?;
            let envelope = host.resolve_instruction_pin(&pin).await?;
            request.instructions = Some(InstructionDelivery {
                envelope,
                transition: InstructionTransition::Fresh,
            });
        }
        // The confirmation is in memory from the command that carried it,
        // and durable in the sidecar turn entry once a dispatch got that far:
        // a crash or restart before the Turn's session starts keeps it.
        let context_reset_confirmed = message_id.as_ref().is_some_and(|mid| {
            lock(&self.inner.context_reset_confirmed).contains(mid)
                || request.instructions.as_ref().is_some_and(|delivery| {
                    self.inner.journal.instruction_turn_reset_confirmed(
                        chat_id,
                        mid,
                        &delivery.envelope.pin(),
                    )
                })
        });
        let mut instruction_plan = self.plan_instructions(
            chat_id,
            harness_id,
            &request,
            message_id.as_deref(),
            context_reset_confirmed,
        )?;
        if force_fresh && let Some(plan) = instruction_plan.as_mut() {
            plan.resume = None;
            plan.transition = InstructionTransition::Fresh;
        }
        let (delivered_prompt, skill_changes) = prepare_skill_notices(&self.inner.journal, chat_id, &request.prompt);
        let workspace = self.inner.workspace();
        let standing_assistant = workspace.as_ref().and_then(|ws| ws.standing_role_of_chat(chat_id))
            .is_some_and(|role| role.role == mast_proto::StandingRoleKind::Assistant);
        if request.scheduled_task.is_none() && !standing_assistant {
            let scheduled = workspace.and_then(|ws| ws.chat(chat_id).ok().flatten())
                .and_then(|chat| chat.scheduled_task_info);
            request.scheduled_notion_writes = scheduled.as_ref().and_then(|task| task.write_to_notion);
            request.scheduled_task = scheduled.map(|task| task.task_name).filter(|name| !name.is_empty());
        }
        let quota = self.inner.turn_gate().filter(|_| harness_id != HarnessId::Mock);
        let command_id = DELIVERY_COMMAND.try_with(Clone::clone).ok();
        let routed = lock(&self.inner.runs).get(chat_id).map(|h| {
            (h.run_id.clone(), h.steerable && h.runtime_config.can_route(harness_id, &request), h.quota_account)
        });
        // A user turn claimed on the routed path whose live run closed before
        // delivery. The claim stands, so the fresh start below goes out on it
        // instead of claiming again (a second claim reads as a replay and
        // drops the message).
        let mut carried_claim: Option<String> = None;
        if let Some((run_id, can_route, warm_account)) = routed {
            if can_route {
                let user_id = message_id.clone().unwrap_or_else(new_id);
                let active = self.turn_in_flight(chat_id);
                let mid_turn = active && self.steers_mid_turn(harness_id);
                if quota.is_some() && active && !mid_turn {
                    return Err(EngineError::ProviderTurnBusy);
                }
                let undelivered = quota.is_some()
                    && !mid_turn
                    && self.inner.take_undelivered_claim(command_id.as_deref().unwrap_or(&user_id));
                let permit = if undelivered {
                    None
                } else if let Some(quota) = quota.filter(|_| !mid_turn) {
                    quota.claim_scoped(
                        SubmissionAttempt {
                            attempt_id: command_id.as_deref().unwrap_or(&user_id),
                            operation_id: &user_id,
                            chat_id,
                            command_id: command_id.as_deref(),
                            origin: request.origin,
                            job: self.inner.turn_kind(chat_id),
                        },
                        harness_id,
                        request.model.as_deref(),
                        self.chat_account_pin(chat_id, harness_id)
                            .filter(|pin| !pin.is_empty())
                            .as_deref(),
                        warm_account,
                        self.token_usage(),
                        self.inner.quota_overridden(chat_id),
                    ).await?
                } else {
                    None
                };
                let claimed_attempt = (quota.is_some() && !mid_turn)
                    .then(|| command_id.as_deref().unwrap_or(&user_id).to_owned());
                if quota.is_some()
                    && !mid_turn
                    && !undelivered
                    && crate::quota_probes::provider_untracked(harness_id)
                {
                    self.inner.note_provider_untracked(
                        chat_id,
                        command_id.as_deref().unwrap_or(&user_id),
                        harness_id,
                    );
                }
                if quota.is_some()
                    && mid_turn
                    && let Some(command_id) = command_id.as_deref()
                {
                    // A mid-turn steer takes no claim, so nothing else records
                    // it: mark it processed before it is sent, or a crash
                    // replays it into the live turn.
                    match self.inner.doc_host() {
                        Some(host) => host.mark_gated_processed(command_id)?,
                        None => {
                            return Err(EngineError::Other(
                                "The doc host is gone, so the steer was not delivered".into(),
                            ));
                        }
                    }
                }
                self.note_turn_start(chat_id, &request.cwd);
                let routed = self.accept_routed_steer(
                    chat_id, Some(&run_id), &request.prompt, &delivered_prompt, &user_id,
                    queued.clone(),
                    request.instructions.as_ref().map(|delivery| (delivery.envelope.pin(), context_reset_confirmed)), false,
                );
                if !matches!(routed, Ok(true)) && let Some(permit) = permit {
                    permit.release();
                    if let Some(attempt) = &claimed_attempt {
                        self.inner.discard_user_quota_warning(attempt);
                    }
                    return Err(routed.err().unwrap_or_else(|| EngineError::Other("The admitted turn's mailbox closed before delivery".into())));
                }
                let routed = match routed {
                    Ok(routed) => routed,
                    Err(error) => {
                        if let Some(attempt) = &claimed_attempt {
                            self.inner.discard_user_quota_warning(attempt);
                        }
                        return Err(error);
                    }
                };
                if !routed {
                    carried_claim = claimed_attempt.clone();
                }
                if routed {
                    if let Some(attempt) = &claimed_attempt {
                        self.inner.note_user_quota_warning(chat_id, attempt);
                    }
                    if mid_turn
                        && let Some(quota) = quota
                        && !self.inner.quota_overridden(chat_id)
                    {
                        quota.reserve_steer(
                            harness_id,
                            request.model.as_deref(),
                            self.chat_account_pin(chat_id, harness_id).filter(|pin| !pin.is_empty()).as_deref(),
                            warm_account,
                            self.token_usage(),
                        );
                    }
                    if let Some(usage) = self.inner.token_usage.get() {
                        usage.set_trigger(chat_id, crate::token_usage::trigger_label(&request.prompt), true);
                    }
                    acknowledge_skill_notices(&self.inner.journal, chat_id, &skill_changes);
                    self.inner.note_message(chat_id, &request.prompt);
                    return Ok(run_id);
                }
            }
            // Closed mailbox, cancellation or a configuration change: retire
            // the live child before replacing it.
            let interrupted = self.interrupt(chat_id).await;
            if interrupted.is_err() || self.is_live(chat_id, &run_id) {
                if let Some(attempt) = carried_claim.take() {
                    self.inner.keep_undelivered_claim(attempt);
                }
                interrupted?;
                return Err(EngineError::Other("The previous run has not stopped".into()));
            }
        }
        if queued.is_some() && self.has_queued_steer_recovery(chat_id) {
            if let Some(attempt) = carried_claim.take() {
                self.inner.keep_undelivered_claim(attempt);
            }
            return Err(EngineError::Other("Queued messages are still being recovered for review".into()));
        }

        // A plain Turn's resume decision fails BEFORE the user message is
        // written (a bound Chat's `resumeRootMismatch` must leave nothing to
        // retry or duplicate).
        let plain_resume = if force_fresh {
            request.resume = None;
            Some(None)
        } else if instruction_plan.is_none() && request.resume.is_none() {
            Some(self.inner.checked_resume_for(chat_id, &request.cwd)?)
        } else {
            None
        };
        let (harness, quota_account) = self.inner.harness_for_chat_account(chat_id, harness_id)?;
        let handle = self.doc_handle(chat_id)?;
        let user_id = message_id.unwrap_or_else(new_id);
        if queued.is_none() && self.inner.queue_owns_user_message(chat_id, handle.doc(), &user_id) {
            return Err(EngineError::Other("Send this message from the queue".into()));
        }
        if queued.is_none() || quota.is_none() {
            handle.write_user_message(&user_id, QueuedSteer::note_text(queued.as_ref(), &request.prompt), now_ms())?;
        }
        // The briefing index goes with a main chat's first turn only, never
        // ahead of a leading slash command. With the setting off nothing more
        // is read; otherwise the first turn is the one whose message is the
        // first user entry, which holds across retries and fresh restarts of
        // that turn and never for a later turn that merely starts a session.
        let start_notice = if side_chat || request.prompt.trim_start().starts_with('/') {
            None
        } else {
            let notice = lock(&self.inner.chat_start_notice).clone();
            notice
                .filter(|notice| (notice.enabled)())
                .filter(|_| handle.doc().first_user_message_id().as_deref() == Some(user_id.as_str()))
        };

        // Engine-owned resume (zeron sessions.ts:736 — every dispatch read the
        // chat's stored harness session): callers always send `resume: None`;
        // the engine threads the chat's prior harness session back in so a new
        // process (app restart) continues the same harness conversation. The
        // startup-crash retry injects too — a stale id is the harness's
        // problem now (`session/load` falls back to `session/new` internally),
        // and starting the retry fresh silently dropped a good conversation.
        let mut resume_injected = false;
        if let Some(plan) = &instruction_plan {
            // The plan already decided the native session (a confirmed
            // context reset deliberately resumes nothing).
            let explicit_resume = request.resume.is_some();
            request.resume = plan.resume.clone();
            resume_injected = !explicit_resume && request.resume.is_some();
            if let Some(delivery) = request.instructions.as_mut() {
                delivery.transition = plan.transition.clone();
                // Durable before spawn: a crash from here on revives this Turn
                // with exactly this revision, and with its context-reset
                // confirmation until the session starts (cleared on
                // `SessionStarted`, not here).
                self.inner
                    .journal
                    .note_instruction_turn(
                        chat_id,
                        &user_id,
                        &delivery.envelope.pin(),
                        context_reset_confirmed,
                    )
                    .map_err(|e| {
                        EngineError::Other(format!("instruction sidecar write failed: {e}"))
                    })?;
            }
        } else if let Some(resume) = plain_resume {
            request.resume = resume;
            resume_injected = request.resume.is_some();
        }
        let shown_prompt = request.prompt.clone();
        let trigger = crate::token_usage::trigger_label(&shown_prompt);
        if request.resume.is_none() && request.instructions.is_none() {
            self.inner
                .prepare_side_chat_start(chat_id, harness.as_ref(), &mut request);
        }
        lock(&self.inner.last_requests).insert(chat_id.to_string(), request.clone());
        // Skill notices lead the prompt the agent receives, side-chat seed included.
        let notices = delivered_prompt
            .strip_suffix(shown_prompt.as_str())
            .unwrap_or_default();
        let start_notice = start_notice.and_then(|notice| (notice.text)(chat_id));
        let followup_seed = if side_chat || request.prompt.trim_start().starts_with('/') {
            None
        } else {
            self.followup_seed(chat_id, &user_id, &handle)
        };
        request.prompt = format!(
            "{}{}{notices}{}",
            followup_seed.unwrap_or_default(),
            start_notice.unwrap_or_default(),
            request.prompt
        );

        let run_id = new_id();
        let (quota_start, admission_result) = if let Some(quota) = quota {
            let (tx, rx) = oneshot::channel();
            (Some(PendingTurnAdmission {
                gate: quota.clone(), command_id, account_id: quota_account, queued: queued.is_some(),
                claimed_attempt: carried_claim.take(),
                queued_prompt: queued.as_ref().map(|_| QueuedSteer::note_text(queued.as_ref(), &shown_prompt).to_owned()),
                result: tx,
            }), Some(rx))
        } else {
            (None, None)
        };
        let agent_tools = self.agent_tools_for(chat_id, &run_id, harness.as_ref());
        let (steer_tx, steer_rx) = mpsc::channel::<SteerMessage>(32);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (engine_tx, engine_rx) = mpsc::unbounded_channel::<AgentEvent>();
        let pending_inputs: PendingInputs = Arc::new(Mutex::new(HashMap::new()));

        // Input bridge: the harness asks questions; we mint the request id, park the
        // resolver for `respond_input`, and surface the event through the run pipeline.
        let (approval_tx, approval_rx) = watch::channel(mast_harness::ApprovalPosture {
            auto_approve: request.auto_approve,
            rules: request.approval_rules,
        });
        let read_only_run = request.sandbox == mast_proto::SandboxLevel::ReadOnly;
        let approval_requests: Arc<Mutex<std::collections::HashSet<String>>> = Arc::default();
        let request_input = {
            let approval = approval_rx.clone();
            let approval_requests = approval_requests.clone();
            let pending = pending_inputs.clone();
            let engine_tx = engine_tx.clone();
            let inner = self.inner.clone();
            let chat_id = chat_id.to_owned();
            let input_run_id = run_id.clone();
            // The git defaults read the config of the repository a command
            // runs in: the provider's own cwd for it when given (Codex), else
            // the run's directory.
            let rules_cwd = std::path::PathBuf::from(&request.cwd);
            let cwd_known = run_knows_command_cwd(
                harness.id(),
                &request,
                std::env::var_os(mast_harness::claude::BASH_CWD_ENV).as_deref(),
            );
            Box::new(move |mut questions: Vec<UserInputQuestion>| {
                let (tx, rx) = oneshot::channel();
                // Nobody answers a side chat: decline at once, never park.
                if side_chat {
                    let _ = tx.send(side_chat_declines(&questions));
                    return rx;
                }
                // The chat's mode now, not the one the run started with: a chat
                // switched mid-run changes how this question is answered.
                let posture = *approval.borrow();
                let rules_mode = posture.rules && !posture.auto_approve;
                let auto_eligible = is_yes_no_approval(&questions);
                let mut ruled = None;
                let mut ruled_by = String::new();
                let mut ruled_decider = mast_proto::LedgerDecider::UserRule;
                if posture.auto_approve && !read_only_run && auto_eligible {
                    ruled_decider = mast_proto::LedgerDecider::Auto;
                    ruled = Some((true, "Auto-approved: this chat is in Auto mode".to_owned()));
                } else if rules_mode && questions.len() == 1 {
                    if let Some(permission) = questions[0].permission.clone() {
                        let rules = lock(&inner.permission_rules).clone();
                        // A git default runs one `git config` here, on the harness's task.
                        // With no known cwd the git defaults ask.
                        let command_cwd = cwd_known.then(|| command_rules_cwd(&rules_cwd, &questions[0]));
                        match rules.decide_in(&permission, command_cwd.as_deref()) {
                            crate::permission_rules::RuleDecision::Allow(matched) => {
                                ruled_by = matched.join(", ");
                                // Built-in read-only allows aren't the user's rules:
                                // no Permission audit report for every `ls`.
                                if crate::permission_rules::only_default_rules(&matched) {
                                    ruled_decider = mast_proto::LedgerDecider::Auto;
                                    ruled = Some((true, format!("Allowed by Mast's default rule {ruled_by}")));
                                } else {
                                    ruled = Some((true, format!("Allowed by rule {} in {}", ruled_by, rules.path().display())));
                                }
                            }
                            crate::permission_rules::RuleDecision::Deny(rule) => {
                                ruled_by = rule.to_string();
                                ruled = Some((false, format!("Denied by rule {rule} in {}", rules.path().display())));
                            }
                            crate::permission_rules::RuleDecision::Ask => {
                                for rule in crate::permission_rules::suggest_rules(&permission) {
                                    questions[0].options.push(format!("{}{rule}", mast_proto::ALWAYS_ALLOW_PREFIX));
                                }
                            }
                        }
                    } else {
                        // Rules mode never widens to "allow" without a structured request.
                        questions[0].permission = None;
                    }
                } else {
                    for question in &mut questions {
                        question.permission = None;
                    }
                }
                // A Yes given after a restart covers this exact call once. A
                // deny rule above has already answered and wins.
                if ruled.is_none() && auto_eligible && inner.take_restart_grant(&chat_id, &questions[0]) {
                    ruled_decider = mast_proto::LedgerDecider::Auto;
                    ruled = Some((true, "Approved by the user before the engine restarted".to_owned()));
                }
                let request_id = new_id();
                if auto_eligible {
                    lock(&approval_requests).insert(request_id.clone());
                }
                lock(&pending).insert(request_id.clone(), (questions.clone(), tx));
                // A switch to Auto that landed after the read above either sees
                // this parked request (and answers it) or is seen here.
                if ruled.is_none() && auto_eligible && !read_only_run && approval.borrow().auto_approve {
                    ruled_decider = mast_proto::LedgerDecider::Auto;
                    ruled = Some((true, "Auto-approved: this chat is in Auto mode".to_owned()));
                }
                let matched_user_rule = ruled.is_some();
                if let Some((allow, summary)) = ruled {
                    let question = &questions[0];
                    let decided = if allow { mast_proto::LedgerDecision::Allowed } else { mast_proto::LedgerDecision::Denied };
                    let label = if allow { "Yes" } else { "No" };
                    let answer = UserInputAnswer { question_id: question.id.clone(), labels: vec![label.into()] };
                    let engine = SessionsEngine { inner: inner.clone() };
                    if engine.resolve_input(&chat_id, &request_id, vec![answer], InputResolution::Automatic, Some((decided, ruled_decider, ruled_by, summary))).unwrap_or(false) {
                        return rx;
                    }
                }
                // Matching a rule can spawn git and hash files, so it runs off
                // the harness's task; the question is surfaced from there too.
                let (inner, chat_id, engine_tx) = (inner.clone(), chat_id.clone(), engine_tx.clone());
                let pending = pending.clone();
                let input_run_id = input_run_id.clone();
                let finish = move || {
                    if !matched_user_rule && questions.len() == 1 && let Some(rule) = inner.match_space_approval_rule(&chat_id, &questions[0]) {
                        let answer = UserInputAnswer { question_id: questions[0].id.clone(), labels: vec!["Yes".into()] };
                        let engine = SessionsEngine { inner: inner.clone() };
                        let summary = format!("Auto-approved by rule {rule}");
                        if engine.resolve_input(&chat_id, &request_id, vec![answer], InputResolution::Automatic, Some((mast_proto::LedgerDecision::Allowed, mast_proto::LedgerDecider::SpaceRule, rule, summary))).unwrap_or(false) {
                            return;
                        }
                    }
                    let transition = inner.transition(&chat_id);
                    let _fence = lock(&transition);
                    if !lock(&inner.runs).get(&chat_id).is_some_and(|run| run.run_id == input_run_id) {
                        if let Some((_, tx)) = lock(&pending).remove(&request_id) {
                            let _ = tx.send(Vec::new());
                        }
                        return;
                    }
                    let pending = lock(&pending);
                    if !pending.contains_key(&request_id) {
                        return;
                    }
                    for (index, question) in questions.iter().enumerate() {
                        inner.record_pending_approval(&chat_id, &request_id, question, index, harness_id);
                    }
                    drop(pending);
                    let mut captured = Vec::new();
                    for question in &questions {
                        if let Some(approval) = friction_approval(question) {
                            let summary = format!("{} requested", question.header);
                            if let Some(id) = inner.capture_friction(&chat_id, mast_proto::FrictionKind::Permission, &summary, &question.question, Some(approval)) {
                                captured.push((question.id.clone(), id));
                            }
                        }
                    }
                    if !captured.is_empty() { lock(&inner.friction_approvals).insert(request_id.clone(), captured); }
                    // Kept until answered, so a restart can show it again.
                    inner.journal.note_pending_approval(&chat_id, crate::run_journal::PendingApprovalRecord {
                        request_id: request_id.clone(),
                        asked_at_ms: now_ms(),
                        questions: questions.clone(),
                        answers: None,
                        restored: false,
                        harness: Some(harness_id),
                    });
                    let _ = engine_tx.send(AgentEvent::InputRequested {
                        request_id,
                        questions,
                    });
                };
                match tokio::runtime::Handle::try_current() {
                    Ok(handle) => { handle.spawn_blocking(finish); }
                    Err(_) => finish(),
                }
                rx
            })
        };
        let interrupt_token = CancellationToken::new();
        let controls = RunControls {
            request_input,
            steering: steer_rx,
            interrupt: interrupt_token.clone(),
            context_profile: self.launch_context_profile(chat_id),
            approval: Some(approval_rx),
        };

        // A fresh harness session starts a fresh context usage and peak. Cleared
        // before the run is published as active: a usage report written once
        // the chat shows a turn in flight then belongs to this run and is kept.
        if request.resume.is_none() {
            let _ = handle.doc().clear_context_usage();
        }
        {
            let transition = self.inner.transition(chat_id);
            let mut latest = lock(&transition);
            // The driver's startup retry owns this user ID as soon as the run
            // is registered. Transfer ownership before the driver can start.
            if queued.is_some() && quota_start.is_none() {
                self.inner.admit_recovered_steer(chat_id, handle.doc(), &user_id)?;
            }
            *latest = Some(run_id.clone());
            lock(&self.inner.runs).insert(
                chat_id.to_string(),
                RunHandle {
                    run_id: run_id.clone(),
                    quota_account: None,
                    steerable: quota_start.is_none() && harness.supports_steering(),
                    runtime_config: RuntimeConfig::from_request(harness_id, &request),
                    approval_tx,
                    approval_requests,
                    steer_tx,
                    interrupt_token,
                    cancel: cancel_tx,
                    engine_tx,
                    pending_inputs,
                    routed_steers: std::collections::VecDeque::new(),
                },
            );
            // A fresh run delivered the reminder to this turn. Record that
            // before another transition can capture the turn's closure.
            if quota_start.is_none() {
                self.inner.agent_tokens.manager_status().reminder_confirmed(chat_id, &user_id);
                self.inner.update_status(chat_id, SessionStatus::Working, true, None);
            }
        }
        let retirement = RunRetirement {
            inner: self.inner.clone(),
            chat_id: chat_id.to_owned(),
            run_id: run_id.clone(),
        };
        if quota_start.is_none() {
            self.inner.mirror_status(chat_id);
            self.inner.note_message(chat_id, &shown_prompt);
        }

        // Name the chat NOW, off the first prompt — not after the first
        // exchange completes ("called New session for a long time for no
        // reason"; the titler only needs the prompt and skips titled chats;
        // the Done-time call below stays as the retry for a failed
        // generation).
        let run_cwd = request.cwd.clone();
        if quota_start.is_none() {
            self.note_turn_start(chat_id, &run_cwd);
        }

        tokio::spawn(drive_run(
            self.inner.clone(),
            chat_id.to_string(),
            run_id.clone(),
            harness,
            request,
            handle.doc_arc(),
            controls,
            engine_rx,
            cancel_rx,
            RunResumeState {
                user_message_id: user_id,
                trigger,
                resume_injected,
                startup_retry,
                user_retry,
                quota_start,
            },
            agent_tools,
            retirement,
        ));
        if let Some(result) = admission_result {
            result.await.map_err(|_| EngineError::Other("Provider admission ended before a decision".into()))??;
            self.inner.note_message(chat_id, &shown_prompt);
        }
        if let Some(titles) = self.inner.titles.get() {
            titles.maybe_generate(chat_id, harness_id, &shown_prompt, &run_cwd);
        }
        acknowledge_skill_notices(&self.inner.journal, chat_id, &skill_changes);
        Ok(run_id)
    }

    /// Push a steer prompt into the live run's mailbox. `NotSteerable` when no live
    /// steerable run exists — the caller (command executor) dispatches a new turn.
    pub async fn steer(
        &self,
        chat_id: &str,
        prompt: &str,
        message_id: Option<String>,
    ) -> Result<SteerOutcome, EngineError> {
        self.steer_inner(chat_id, prompt, message_id, None, false).await
    }

    pub(crate) async fn steer_automatic(&self, chat_id: &str, prompt: &str, message_id: Option<String>) -> Result<SteerOutcome, EngineError> {
        self.steer_inner(chat_id, prompt, message_id, None, true).await
    }

    pub(crate) async fn steer_with_queue(&self, chat_id: &str, prompt: &str, message_id: Option<String>, queued: Option<QueuedSteer>) -> Result<SteerOutcome, EngineError> {
        self.steer_inner(chat_id, prompt, message_id, queued, false).await
    }

    async fn steer_inner(&self, chat_id: &str, prompt: &str, message_id: Option<String>, queued: Option<QueuedSteer>, forbid_input: bool) -> Result<SteerOutcome, EngineError> {
        if self.has_turn_quota() {
            let harness = lock(&self.inner.runs).get(chat_id).map(|run| run.runtime_config.harness_id);
            if harness.is_some_and(|id| id != HarnessId::Mock)
                && (!self.turn_in_flight(chat_id) || !harness.is_some_and(|id| self.steers_mid_turn(id)))
            {
                // The dispatcher will admit this as a new turn when the
                // active turn ends, or immediately if the child is idle.
                return Ok(SteerOutcome::NotSteerable);
            }
        }
        let (delivered_prompt, skill_changes) = prepare_skill_notices(&self.inner.journal, chat_id, prompt);
        let user_id = message_id.unwrap_or_else(new_id);
        if !self.accept_routed_steer(chat_id, None, prompt, &delivered_prompt, &user_id, queued, None, forbid_input)? {
            return Ok(SteerOutcome::NotSteerable);
        }
        if let Some(request) = self.last_request(chat_id) {
            self.note_turn_start(chat_id, &request.cwd);
        }
        acknowledge_skill_notices(&self.inner.journal, chat_id, &skill_changes);
        self.inner.note_message(chat_id, prompt);
        Ok(SteerOutcome::Accepted)
    }

    #[allow(clippy::too_many_arguments)]
    fn accept_routed_steer(
        &self,
        chat_id: &str,
        expected_run: Option<&str>,
        prompt: &str,
        delivered_prompt: &str,
        user_id: &str,
        queued: Option<QueuedSteer>,
        warm_instruction: Option<(InstructionRevisionPin, bool)>,
        forbid_input: bool,
    ) -> Result<bool, EngineError> {
        let transition = self.inner.transition(chat_id);
        let fence = lock(&transition);
        if forbid_input && lock(&self.inner.statuses).get(chat_id).is_some_and(|session| session.status == SessionStatus::AwaitingInput) {
            return Err(EngineError::Other("chat is waiting for an answer; use respond_to_input".into()));
        }
        let target = lock(&self.inner.runs).get(chat_id)
            .filter(|run| run.steerable && !*run.cancel.borrow()
                && expected_run.is_none_or(|id| id == run.run_id))
            .map(|run| (run.steer_tx.clone(), run.runtime_config.instructions.clone()));
        let Some((steer_tx, live_pin)) = target else {
            return Ok(false);
        };
        // Recovery owns the queue prefix. No second live batch can start
        // until that prefix is durably gated and its owner is retired.
        if self.has_queued_steer_recovery(chat_id) {
            return Err(EngineError::Other("Queued messages are still being recovered for review".into()));
        }
        if let Some(pin) = queued.as_ref().and_then(|row| row.pin.as_ref())
            && live_pin.as_ref() != Some(pin)
        {
            return Err(EngineError::Other(TURN_BOUNDARY_MESSAGE.into()));
        }
        if prompt.trim().is_empty() || user_id.trim().is_empty() {
            return Err(EngineError::Other("A steer requires a message ID and text".into()));
        }
        let Ok(permit) = steer_tx.try_reserve() else {
            return Ok(false);
        };

        // Reservation is reversible. Every fallible transcript write must
        // finish before the mailbox or its retirement ledger owns the prompt.
        let handle = self.doc_handle(chat_id)?;
        if queued.is_none() && self.inner.queue_owns_user_message(chat_id, handle.doc(), user_id) {
            return Err(EngineError::Other("Send this message from the queue".into()));
        }
        self.inner.fail_if_injected(chat_id)?;
        let issued_at = now_ms();
        handle.write_user_message(user_id, QueuedSteer::note_text(queued.as_ref(), prompt), issued_at)?;
        if let Some((pin, reset_confirmed)) = &warm_instruction
            && let Err(err) = self.inner.journal.note_instruction_turn(chat_id, user_id, pin, *reset_confirmed)
        {
            tracing::warn!(chat = %chat_id, error = %err, "instruction sidecar write failed");
        }
        let from_queue = queued.is_some();
        let row = queued.unwrap_or_else(|| {
            // Warm Run requires no attachments in RuntimeConfig::can_route.
            // Explicit Steer is a text-only protocol operation.
            let mut item = mast_doc::QueuedMessage::new(user_id, prompt, &self.inner.device_id);
            item.issued_at = issued_at;
            item.hold_for_turn_end = true;
            let (pin, reset_confirmed) = match warm_instruction {
                Some((pin, confirmed)) => (Some(pin), confirmed),
                None => (live_pin, false),
            };
            QueuedSteer { item, pin, reset_confirmed, note: None }
        });
        if from_queue {
            self.inner.admit_recovered_steer(chat_id, handle.doc(), user_id)?;
        }
        lock(&self.inner.runs)
            .get_mut(chat_id)
            .expect("transition fence keeps the accepting run registered")
            .routed_steers
            .push_back(row);
        self.inner.update_status(chat_id, SessionStatus::Working, false, None);
        permit.send(SteerMessage {
            prompt: delivered_prompt.to_owned(),
            message_id: Some(user_id.to_owned()),
        });
        drop(fence);
        self.inner.agent_tokens.manager_status().test_hook("after_steer_fence", chat_id);
        self.inner.mirror_status(chat_id);
        Ok(true)
    }

    #[cfg(test)]
    pub(crate) fn keep_undelivered_claim(&self, attempt_id: &str) {
        self.inner.keep_undelivered_claim(attempt_id.to_owned());
    }

    #[cfg(test)]
    pub(crate) fn take_undelivered_claim(&self, attempt_id: &str) -> bool {
        self.inner.take_undelivered_claim(attempt_id)
    }

    pub(crate) fn has_queued_steer_recovery(&self, chat_id: &str) -> bool {
        lock(&self.inner.queued_steer_recovery).contains_key(chat_id)
    }

    pub(crate) fn queued_steer_recovery_chats(&self) -> Vec<String> {
        lock(&self.inner.queued_steer_recovery).keys().cloned().collect()
    }

    pub(crate) fn queued_steer_recovery(&self, chat_id: &str) -> Vec<QueuedSteer> {
        lock(&self.inner.queued_steer_recovery).get(chat_id).cloned().unwrap_or_default()
    }

    pub(crate) fn finish_queued_steer_recovery(&self, chat_id: &str) {
        lock(&self.inner.queued_steer_recovery).remove(chat_id);
    }

    /// Serialize legacy synchronous row operations against ownership
    /// transfer. Async callers already hold the queue drain lock.
    pub(crate) fn with_queue_row_available<T>(
        &self, chat_id: &str, id: &str, operation: impl FnOnce() -> Result<T, EngineError>,
    ) -> Result<T, EngineError> {
        let recovery = lock(&self.inner.queued_steer_recovery);
        if recovery.get(chat_id).is_some_and(|rows| rows.iter().any(|row| row.item.id == id)) {
            return Err(EngineError::Other("Queued message is still being recovered for review".into()));
        }
        operation()
    }

    /// Interrupt the live run, if any. The run settles with a synthetic
    /// `Done{interrupted}` and its streaming entry stamped `aborted`; this waits
    /// (bounded) for that settlement so callers observe a consistent doc.
    pub async fn interrupt(&self, chat_id: &str) -> Result<bool, EngineError> {
        // An explicit Stop is terminal. A marker can survive from a prior
        // graceful-restart recovery attempt, so clear it before interrupting
        // to ensure the user's Stop is never auto-resumed on the next boot.
        self.inner.journal.clear_graceful_restart(chat_id);
        self.inner.journal.clear_interrupted(chat_id);
        self.interrupt_preserving_restart(chat_id).await
    }

    async fn interrupt_preserving_restart(&self, chat_id: &str) -> Result<bool, EngineError> {
        let Some(run_id) = self.begin_interrupt(chat_id, false) else {
            return Ok(false);
        };
        // Bounded settle wait (the run task appends Done + stamps `aborted`).
        for _ in 0..500 {
            if !self.is_live(chat_id, &run_id) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Ok(true)
    }

    /// Signal the live run (running or parked) to wind down and return its id,
    /// without waiting for it to settle.
    ///
    /// With `only_if_archived` the archived flag is re-read INSIDE the
    /// transition fence, so a deliberate user resume that unarchived the chat
    /// (and started a new run) after the caller wrote the flag is not stopped.
    fn begin_interrupt(&self, chat_id: &str, only_if_archived: bool) -> Option<String> {
        let transition = self.inner.transition(chat_id);
        let fence = lock(&transition);
        if only_if_archived {
            if !self.inner.chat_is_archived(chat_id) {
                return None;
            }
            // Same fence hold as the stop: a winning resume is untouched.
            self.inner.journal.clear_graceful_restart(chat_id);
            self.inner.journal.clear_interrupted(chat_id);
        }
        let (run_id, token, cancel, pending) = lock(&self.inner.runs).get(chat_id).map(|h| {
            (
                h.run_id.clone(),
                h.interrupt_token.clone(),
                h.cancel.clone(),
                h.pending_inputs.clone(),
            )
        })?;
        // Publish cancellation BEFORE waking the harness. Otherwise a fast
        // EOF after token.cancel() can beat this watch notification and be
        // classified as an error instead of an interrupted turn.
        let _ = cancel.send(true);
        // Unpark questions before harness teardown, which can await them.
        let parked: Vec<_> = lock(&pending).drain().collect();
        for (request_id, (questions, tx)) in parked {
            lock(&self.inner.friction_approvals).remove(&request_id);
            self.inner.cancel_ledger_request(chat_id, &request_id, questions.len());
            let _ = tx.send(Vec::new());
        }
        // Harness-level interrupt (protocol + child teardown) …
        token.cancel();
        drop(fence);
        Some(run_id)
    }

    /// An archived chat must not keep a Claude child alive: its Monitors and
    /// background tasks would otherwise wake the chat later. Stops the live
    /// run (running or parked) without waiting, and clears any restart-resume
    /// marker so the next boot does not revive it. Call after the archive
    /// flag is written; the session loop also re-checks the flag itself.
    pub fn stop_archived_chat(&self, chat_id: &str) {
        self.begin_interrupt(chat_id, true);
    }

    /// Whether this request still belongs to the live run, including requests
    /// from subagents that are not the latest status-row question.
    pub(crate) fn has_pending_input(&self, chat_id: &str, request_id: &str) -> bool {
        let pending = lock(&self.inner.runs).get(chat_id).map(|run| run.pending_inputs.clone());
        pending.is_some_and(|pending| lock(&pending).contains_key(request_id))
    }

    pub(crate) fn has_interrupted_turn(&self, chat_id: &str) -> bool {
        self.inner.journal.has_interrupted_turn(chat_id)
    }

    /// Whether a terminal hand-off ended this chat: it never runs again.
    pub(crate) fn is_superseded(&self, chat_id: &str) -> bool {
        self.inner.workspace().is_some_and(|workspace| workspace.superseded_by(chat_id).is_some())
    }

    /// Apply the chat's current approval mode to its live run. Claude's CLI is
    /// switched in place; any harness's already-pending approvals are answered
    /// Yes when the chat is now Auto. A harness that cannot change posture
    /// mid-run (Codex) keeps its launch policy until the next turn replaces
    /// the process.
    pub fn apply_approval_posture(&self, chat_id: &str) {
        let Some(config) = self.inner.workspace().and_then(|ws| ws.chat_config(chat_id)) else { return };
        let posture = mast_harness::ApprovalPosture { auto_approve: config.auto_approve, rules: config.approval_rules };
        let (pending, approval_requests, read_only) = {
            let mut runs = lock(&self.inner.runs);
            let Some(run) = runs.get_mut(chat_id) else { return };
            if !run.approval_tx.send_if_modified(|current| std::mem::replace(current, posture) != posture) {
                return;
            }
            if run.runtime_config.harness_id == HarnessId::ClaudeCode {
                run.runtime_config.auto_approve = posture.auto_approve;
                run.runtime_config.approval_rules = posture.rules;
            }
            (run.pending_inputs.clone(), run.approval_requests.clone(), run.runtime_config.sandbox == mast_proto::SandboxLevel::ReadOnly)
        };
        if !posture.auto_approve || read_only {
            return;
        }
        let approvals = lock(&approval_requests).clone();
        let requests: Vec<(String, String)> = lock(&pending)
            .iter()
            .filter(|(request_id, (questions, _))| approvals.contains(*request_id) && questions.len() == 1)
            .map(|(request_id, (questions, _))| (request_id.clone(), questions[0].id.clone()))
            .collect();
        for (request_id, question_id) in requests {
            let answer = UserInputAnswer { question_id, labels: vec!["Yes".into()] };
            let summary = "Auto-approved: this chat was switched to Auto mode".to_owned();
            if let Err(error) = self.resolve_input(chat_id, &request_id, vec![answer], InputResolution::Automatic, Some((mast_proto::LedgerDecision::Allowed, mast_proto::LedgerDecider::Auto, String::new(), summary))) {
                tracing::warn!(%error, "could not auto-approve a pending request after the switch to Auto");
            }
        }
    }

    /// Decline a pending approval request of an autonomous worker whose
    /// deadline passed. Only approval questions offering a decline answer are
    /// declined, and never a host-admin prompt (`sudo`, a system package
    /// manager): those wait for the user. The answer is recorded in the
    /// approval history as denied by `auto`, and the prompt is retired from
    /// the UI. Returns `false` when nothing was declined (already answered,
    /// the run moved on, or the request is not declinable).
    pub fn auto_decline_input(&self, chat_id: &str, request_id: &str, summary: &str) -> Result<bool, EngineError> {
        use crate::orchestrator_wakes::autonomy;
        let pending = lock(&self.inner.runs).get(chat_id).map(|run| run.pending_inputs.clone());
        let live = pending.and_then(|pending| lock(&pending).get(request_id).map(|(questions, _)| questions.clone()));
        let Some(questions) = live else {
            return self.auto_decline_restored_input(chat_id, request_id);
        };
        if questions.is_empty()
            || questions.iter().any(|question| !question.is_approval() || autonomy::is_human_only_admin(question))
        {
            return Ok(false);
        }
        let Some(answers) = questions
            .iter()
            .map(|question| {
                autonomy::decline_label(question)
                    .map(|label| UserInputAnswer { question_id: question.id.clone(), labels: vec![label] })
            })
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(false);
        };
        self.resolve_input(
            chat_id,
            request_id,
            answers,
            InputResolution::User,
            Some((mast_proto::LedgerDecision::Denied, mast_proto::LedgerDecider::Auto, String::new(), summary.to_owned())),
        )
    }

    /// Record an answer to a question boot recovery showed again. `None` when
    /// `request_id` is not such a question. A Yes to a plain Yes/No approval
    /// leaves a one-time pass so the same call, asked again by the next turn,
    /// runs without asking; a deny rule still wins over it.
    pub(crate) fn answer_restored_input(
        &self,
        chat_id: &str,
        request_id: &str,
        answers: &[UserInputAnswer],
    ) -> Option<RestoredAnswer> {
        let (record, open, finished) = self.inner.journal.update_pending_approvals(chat_id, |records| {
            let index = records
                .iter()
                .position(|record| record.request_id == request_id && record.restored && record.answers.is_none())?;
            records[index].answers = Some(answers.to_vec());
            let record = records[index].clone();
            let open = records.iter().filter(|record| record.restored && record.answers.is_none()).count();
            let finished = (open == 0).then(|| {
                let (answered, rest): (Vec<_>, Vec<_>) = std::mem::take(records).into_iter().partition(|record| record.restored);
                *records = rest;
                answered
            });
            Some((record, open, finished))
        })?;
        self.record_restored_decision(chat_id, &record, answers);
        let granted = is_yes_no_approval(&record.questions)
            && answers.iter().any(|answer| answer.labels.first().is_some_and(|label| label.eq_ignore_ascii_case("yes")));
        if granted {
            lock(&self.inner.restart_grants).entry(chat_id.to_owned()).or_default().push(RestartGrant {
                key: restart_grant_key(&record.questions[0]),
                expires_at_ms: now_ms() + RESTART_GRANT_TTL_MS,
            });
        }
        let waiting = {
            let mut awaiting = lock(&self.inner.awaiting_inputs);
            let list = awaiting.entry(chat_id.to_owned()).or_default();
            list.retain(|input| input.request_id != request_id);
            let waiting = !list.is_empty();
            if !waiting {
                awaiting.remove(chat_id);
            }
            waiting
        };
        if waiting {
            // Show the next open question as the one the chat waits on.
            self.set_status(chat_id, SessionStatus::AwaitingInput, false);
        }
        match finished {
            None => Some(RestoredAnswer::Waiting(open)),
            Some(answered) => {
                let granted = granted || lock(&self.inner.restart_grants).contains_key(chat_id);
                Some(RestoredAnswer::Ready {
                    answered: answered
                        .into_iter()
                        .map(|record| (record.questions, record.answers.unwrap_or_default()))
                        .collect(),
                    granted,
                })
            }
        }
    }

    /// Forget a restored question answered some other way (a typed reply).
    pub(crate) fn forget_restored_input(&self, chat_id: &str, request_id: &str) {
        self.inner.journal.forget_pending_approval(chat_id, request_id);
        if let Some(list) = lock(&self.inner.awaiting_inputs).get_mut(chat_id) {
            list.retain(|input| input.request_id != request_id);
        }
    }

    fn record_restored_decision(
        &self,
        chat_id: &str,
        record: &crate::run_journal::PendingApprovalRecord,
        answers: &[UserInputAnswer],
    ) {
        use mast_proto::{LedgerDecider, LedgerDecision, LedgerSource};
        let Some(ws) = self.inner.workspace() else { return };
        let harness = record
            .harness
            .and_then(|harness| serde_json::to_value(harness).ok())
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_else(|| "unknown".into());
        let rows: Vec<_> = record
            .questions
            .iter()
            .enumerate()
            .filter_map(|(index, question)| {
                friction_approval(question).map(|approval| (ledger_request_id(&record.request_id, index), question, approval))
            })
            .collect();
        let inputs: Vec<_> = rows
            .iter()
            .map(|(id, question, approval)| {
                let label = answers
                    .iter()
                    .find(|answer| answer.question_id == question.id)
                    .and_then(|answer| answer.labels.first())
                    .map(|label| label.to_lowercase());
                let decision = match label.as_deref() {
                    Some(label) if label.starts_with("yes") => LedgerDecision::Allowed,
                    Some(label) if label.starts_with("no") => LedgerDecision::Denied,
                    _ => LedgerDecision::Cancelled,
                };
                crate::workspace_host::ApprovalLedgerInput {
                    chat_id,
                    request_id: id,
                    command: &approval.command,
                    cwd: question.command_approval.as_ref().and_then(|details| details.cwd.as_deref()),
                    harness: harness.clone(),
                    source: LedgerSource::Prompt,
                    decided: Some((decision, LedgerDecider::User, None)),
                }
            })
            .collect();
        if let Err(error) = ws.record_approval_ledger(&inputs) {
            tracing::warn!(chat = %chat_id, %error, "approval history could not record a restored answer");
        }
    }

    /// The approval deadline of an autonomous worker reached a question boot
    /// recovery showed again: decline it the way the user would, through the
    /// chat's command queue, so the declined call is reported to the agent in
    /// a new turn.
    fn auto_decline_restored_input(&self, chat_id: &str, request_id: &str) -> Result<bool, EngineError> {
        use crate::orchestrator_wakes::autonomy;
        let Some(record) = self
            .inner
            .journal
            .pending_approvals(chat_id)
            .into_iter()
            .find(|record| record.request_id == request_id && record.restored && record.answers.is_none())
        else {
            return Ok(false);
        };
        if record.questions.is_empty()
            || record.questions.iter().any(|question| !question.is_approval() || autonomy::is_human_only_admin(question))
        {
            return Ok(false);
        }
        let Some(answers) = record
            .questions
            .iter()
            .map(|question| {
                autonomy::decline_label(question)
                    .map(|label| UserInputAnswer { question_id: question.id.clone(), labels: vec![label] })
            })
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(false);
        };
        let Some(host) = self.inner.doc_host() else { return Ok(false) };
        let command_id = mast_proto::derive_id(&format!("{chat_id}:{request_id}"), "restart-auto-decline");
        let payload = mast_doc::SessionCommandPayload::RespondInput {
            request_id: request_id.to_owned(),
            answers,
            origin: mast_proto::TurnOrigin::Agent,
        };
        host.queue_command_with_id(chat_id, &command_id, payload)?;
        Ok(true)
    }

    pub(crate) fn has_any_pending_input(&self, chat_id: &str) -> bool {
        let pending = lock(&self.inner.runs).get(chat_id).map(|run| run.pending_inputs.clone());
        pending.is_some_and(|pending| !lock(&pending).is_empty())
    }

    /// Resolve a pending `request_input` question set. Returns `false` when no such
    /// request is pending (unknown id, or the run already settled).
    pub fn respond_input(
        &self,
        chat_id: &str,
        request_id: &str,
        answers: Vec<UserInputAnswer>,
    ) -> Result<bool, EngineError> {
        self.resolve_input(chat_id, request_id, answers, InputResolution::User, None)
    }

    pub(crate) fn respond_live_input(
        &self,
        chat_id: &str,
        request_id: &str,
        answers: Vec<UserInputAnswer>,
    ) -> Result<bool, EngineError> {
        self.resolve_input(chat_id, request_id, answers, InputResolution::LiveOnly, None)
    }

    fn resolve_input(
        &self,
        chat_id: &str,
        request_id: &str,
        mut answers: Vec<UserInputAnswer>,
        resolution: InputResolution,
        rule_decision: Option<(mast_proto::LedgerDecision, mast_proto::LedgerDecider, String, String)>,
    ) -> Result<bool, EngineError> {
        let transition = self.inner.transition(chat_id);
        let _fence = lock(&transition);
        let target = lock(&self.inner.runs)
            .get(chat_id)
            .map(|h| (h.pending_inputs.clone(), h.engine_tx.clone(), h.runtime_config.harness_id));
        let Some((pending, engine_tx, harness_id)) = target else {
            return Ok(false);
        };
        let mut always_allowed = Vec::new();
        let (resolver, applied) = {
            let mut pending = lock(&pending);
            let Some((questions, _)) = pending.get(request_id) else { return Ok(false); };
            if resolution == InputResolution::LiveOnly {
                for answer in &answers {
                    let Some(question) = questions.iter().find(|question| question.id == answer.question_id) else {
                        return Err(EngineError::Other("This answer belongs to a different question".into()));
                    };
                    if question.is_approval() && answer.labels.iter().any(|label| {
                        mast_proto::is_always_allow_label(label)
                            || (question.approval_scope != Some(mast_proto::ApprovalScope::Visible) && !label.eq_ignore_ascii_case("no"))
                    }) {
                        return Err(EngineError::Other("Open the original chat to review this approval".into()));
                    }
                }
            }
            mast_proto::validate_input_answers(questions, &mut answers).map_err(EngineError::Other)?;
            // Save before releasing the tool: a failed write keeps the
            // request pending and returns the error to the user.
            for answer in answers.iter_mut().filter(|_| resolution != InputResolution::LiveOnly) {
                let Some(rule) = answer.labels.first().and_then(|l| l.strip_prefix(mast_proto::ALWAYS_ALLOW_PREFIX)).map(str::to_owned) else { continue };
                let Some(permission) = questions.iter().find(|q| q.id == answer.question_id).and_then(|q| q.permission.as_ref()) else {
                    return Err(EngineError::Other("This request can't be saved as a rule".into()));
                };
                if crate::permission_rules::rule_covers(&rule, permission) != Ok(true) {
                    return Err(EngineError::Other(format!("{rule} doesn't cover this request")));
                }
                lock(&self.inner.permission_rules).clone().add_allow(&rule)?;
                always_allowed.push(answer.question_id.clone());
                answer.labels = vec!["Yes".into()];
            }
            let live_reply = if resolution == InputResolution::LiveOnly {
                // A central reply is applied only if the live bridge accepted it.
                let (questions, resolver) = pending.remove(request_id).expect("pending input exists");
                Some((questions, resolver.send(answers.clone()).is_ok()))
            } else {
                None
            };
            let (questions, applied) = match &live_reply {
                Some((questions, applied)) => (questions, *applied),
                None => (&pending.get(request_id).expect("pending input exists").0, true),
            };
            if !applied {
                self.inner.cancel_ledger_request(chat_id, request_id, questions.len());
            } else if let Some(ws) = self.inner.workspace() {
                use mast_proto::{LedgerDecider, LedgerDecision, LedgerSource};
                let harness = serde_json::to_value(harness_id).ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_else(|| "unknown".into());
                let approvals: Vec<_> = questions.iter().enumerate().filter_map(|(index, question)| {
                    if always_allowed.contains(&question.id) { return None; }
                    friction_approval(question).map(|approval| (ledger_request_id(request_id, index), question, approval))
                }).collect();
                let inputs: Vec<_> = approvals.iter().map(|(id, question, approval)| {
                    let decided = if let Some((decision, decider, rule, _)) = &rule_decision {
                        (*decision, *decider, Some(rule.clone()).filter(|rule| !rule.is_empty()))
                    } else {
                        let label = answers.iter().find(|a| a.question_id == question.id)
                            .and_then(|a| a.labels.first()).map(|label| label.to_lowercase());
                        let decision = match label.as_deref() {
                            Some(label) if label.starts_with("yes") => LedgerDecision::Allowed,
                            Some(label) if label.starts_with("no") => LedgerDecision::Denied,
                            _ => LedgerDecision::Cancelled,
                        };
                        (decision, LedgerDecider::User, None)
                    };
                    crate::workspace_host::ApprovalLedgerInput {
                        chat_id, request_id: id, command: &approval.command,
                        cwd: question.command_approval.as_ref().and_then(|details| details.cwd.as_deref()),
                        harness: harness.clone(), source: LedgerSource::Prompt, decided: Some(decided),
                    }
                }).collect();
                let rule_audit = rule_decision.as_ref().filter(|(_, decider, _, _)| *decider != LedgerDecider::Auto).and_then(|(decision, _, _, summary)| {
                    let question = questions.first()?;
                    let approval = friction_approval(question).map(|mut approval| {
                        approval.answer = Some(*decision == LedgerDecision::Allowed);
                        approval
                    });
                    self.inner.friction_report(chat_id, mast_proto::FrictionKind::Permission, summary, &question.question, approval, Some(harness_id))
                });
                let space_rule = rule_decision.as_ref().is_some_and(|(_, decider, _, _)| *decider == LedgerDecider::SpaceRule);
                if space_rule && rule_audit.is_none() {
                    return Err(EngineError::Other("Could not record the Space approval rule's audit".into()));
                }
                let audit = if live_reply.is_some() {
                    ws.record_delivered_approval_ledger(&inputs)
                } else {
                    ws.record_approval_ledger(&inputs)
                };
                let local_audit = match audit {
                    Ok(written) => written,
                    Err(error) if live_reply.is_some() || !always_allowed.is_empty() => {
                        tracing::warn!(%error, "approval history could not record the answer");
                        false
                    }
                    Err(error) => return Err(error),
                };
                if let Some(report) = rule_audit && let Err(error) = ws.record_friction_durable(report) {
                    if space_rule && !local_audit { return Err(error); }
                    tracing::warn!(%error, "automatic friction capture failed");
                }
            }
            match live_reply {
                Some((_, applied)) => (None, applied),
                None => (Some(pending.remove(request_id).expect("pending input exists").1), true),
            }
        };
        let approval_rows = lock(&self.inner.friction_approvals).remove(request_id);
        if applied
            && let Some(rows) = approval_rows
            && let Some(ws) = self.inner.workspace() {
                for (question_id, row_id) in rows {
                    if let Some(answer) = answers.iter().find(|a| a.question_id == question_id).and_then(|a| a.labels.first()).and_then(|label| {
                        if label.eq_ignore_ascii_case("yes") { Some(true) } else if label.eq_ignore_ascii_case("no") { Some(false) } else { None }
                    })
                        && let Err(err) = ws.answer_friction_approval(&row_id, answer) { tracing::warn!(error = %err, "friction approval update failed"); }
                }
            }
        if let Some(resolver) = resolver {
            let _ = resolver.send(answers);
        }
        if resolution != InputResolution::Automatic {
            // Retire a closed request from presence and transcript as well.
            // An expired approval is cancelled without recording the answer.
            let _ = engine_tx.send(AgentEvent::InputResolved {
                request_id: request_id.to_string(),
            });
        }
        self.inner.journal.forget_pending_approval(chat_id, request_id);
        Ok(applied)
    }

    /// Boot recovery: process journals whose last event is not `Done` (a run
    /// died mid-stream), plus terminal interrupted journals carrying a fresh
    /// graceful-restart marker. Stamp this device's abandoned `streaming` doc
    /// entries `aborted` with a VISIBLE "Run interrupted by engine restart"
    /// error part, close the journal with a synthetic `Done{interrupted}` — and
    /// then PICK THE RUN BACK UP: a fresh interrupted turn with revival budget
    /// left is re-dispatched against the remembered harness session (zeron:
    /// "not just eulogized"; `MAX_AUTO_RESUME` = 3 consecutive revivals,
    /// fresh = interrupted < 12h ago).
    pub fn recover_stale(&self) -> Result<usize, EngineError> {
        const MAX_AUTO_RESUME: u32 = 3;
        const RESUME_FRESH_MS: i64 = 12 * 60 * 60 * 1000;

        let stale = self.inner.journal.stale_sessions()?;
        let mut interrupted_chats: std::collections::BTreeSet<String> = stale.into_iter().collect();
        interrupted_chats.extend(self.inner.journal.graceful_restart_sessions()?);
        // A chat still showing a restored question after an earlier boot has
        // nothing else left on disk to bring it here.
        let mut recoverable = interrupted_chats.clone();
        recoverable.extend(self.inner.journal.pending_approval_sessions()?);
        let mut recovered = 0usize;
        // The scheduler database opens on the first chat that needs it and
        // serves the rest of the pass.
        let mut standing_pass: Option<crate::scheduled_tasks::StandingRecovery<'_>> = None;
        for chat_id in recoverable {
            if lock(&self.inner.runs).contains_key(&chat_id) {
                continue; // a live run owns this journal
            }
            let graceful_restart = self.inner.journal.graceful_restart_marked(&chat_id);
            let graceful_restart_is_fresh = self
                .inner
                .journal
                .graceful_restart_marked_at(&chat_id)
                .is_some_and(|marked_at| {
                    restart_marker_is_fresh(marked_at, now_ms(), RESUME_FRESH_MS)
                });
            let handle = self.doc_handle(&chat_id)?;
            // Harness continuity first: the crashed run's session id may only
            // exist in the journal (the debounced workspace-row write may
            // never have landed) — remember it so the revived run resumes the
            // same harness conversation (zeron recoverDraft, sessions.ts:538).
            if let Some((session_id, cwd)) = self.inner.journal_harness_session(&chat_id) {
                self.inner
                    .remember_harness_session(&chat_id, &session_id, &cwd);
            }
            // The revival prompt: the last user message (idempotent re-dispatch
            // under the SAME id — `write_user_message` dedupes by id, so the
            // transcript never shows a duplicate).
            let prompt = handle.doc().read_entries().ok().and_then(|entries| {
                entries
                    .iter()
                    .rev()
                    .find(|e| e.role == MessageRole::User)
                    .and_then(|e| {
                        e.parts.iter().find_map(|p| match p {
                            MessagePart::Text { text, .. } => Some((e.id.clone(), text.clone())),
                            _ => None,
                        })
                    })
            });
            let last_user_id = prompt.as_ref().map(|(id, _)| id.clone());
            let prompt = match prompt {
                Some((id, text)) if !self.inner.queue_owns_user_message(&chat_id, handle.doc(), &id) => Some((id, text)),
                _ => None,
            };
            let mut standing_scheduled = false;
            if let Some(root) = self.inner.journal.store_root() {
                let host = self.inner.doc_host().ok_or_else(|| EngineError::Other("document host unavailable during recovery".into()))?;
                let standing = standing_pass.get_or_insert_with(|| crate::scheduled_tasks::StandingRecovery::new(root));
                let lookup = (|| -> Result<bool, EngineError> {
                    for message in standing.messages(&chat_id, last_user_id.as_deref())? {
                        let (command, landed) = host.message_command_state(&chat_id, &message)?;
                        let accepted = landed || command.is_some_and(|c| c.status == mast_doc::SessionCommandStatus::Applied);
                        if accepted && self.inner.journal.message_outcome(&chat_id, &message)?.is_none() {
                            return Ok(true);
                        }
                    }
                    Ok(false)
                })();
                // An unreadable lookup is uncertain: leave this chat alone
                // without abandoning recovery for the other stale chats.
                standing_scheduled = lookup.unwrap_or_else(|error| {
                    tracing::warn!(chat = %chat_id, %error, "could not check standing scheduled recovery");
                    true
                });
            }
            let attempts = self.inner.journal.resume_attempts(&chat_id);
            let crashed_stream_is_fresh = handle
                .doc()
                .read_entries()
                .ok()
                .and_then(|entries| {
                    entries
                        .iter()
                        .rev()
                        .find(|e| e.status == Some(MessageStatus::Streaming))
                        .map(|e| now_ms() - e.created_at < RESUME_FRESH_MS)
                })
                .unwrap_or(false);
            // Graceful shutdown has already finalized the streaming entry as
            // aborted and appended a terminal Done, so neither of the normal
            // crash signals survives. The marker is the durable evidence that
            // this was an app restart rather than the user's Stop.
            let fresh = crashed_stream_is_fresh || graceful_restart_is_fresh;
            // A chat a hand-off ended is settled like any stale run but never
            // resumed, and nothing is left that could resume it later.
            let superseded = self.is_superseded(&chat_id);
            if superseded {
                self.inner.journal.clear_interrupted(&chat_id);
            }
            let archived = self.inner.chat_is_archived(&chat_id);
            // Questions the run was waiting on when the engine stopped. A
            // fresh one in a chat that may go on is shown again and the turn
            // waits for its answer instead of resuming, which would only ask
            // again; every other one is closed with a note.
            let (held, mut expired) = split_open_approvals(
                self.inner.journal.pending_approvals(&chat_id),
                now_ms(),
                RESUME_FRESH_MS,
                !superseded && !archived && !standing_scheduled,
            );
            let hold = !held.is_empty();
            let will_resume = !hold
                && !superseded
                && !archived
                && should_resume_stale(fresh, prompt.is_some(), attempts, MAX_AUTO_RESUME, standing_scheduled);
            let interrupted = interrupted_chats.contains(&chat_id);
            if !interrupted {
                // Only the question record brought this chat here: its turn
                // was settled by an earlier boot.
                if hold {
                    expired.extend(self.restore_open_approvals(&chat_id, &handle, held));
                }
                let headers = self.settle_open_approvals(&chat_id, &handle, expired);
                if !headers.is_empty() {
                    self.inner.emit_recovery_signal(WorkerSignal::RestartExpired { chat_id: chat_id.clone(), headers });
                }
                recovered += 1;
                continue;
            }

            if graceful_restart && !will_resume {
                // Do not make every later boot reconsider an unrecoverable or
                // exhausted restart forever. A held question keeps its own
                // record, which brings the chat back here on the next boot.
                self.inner.journal.clear_graceful_restart(&chat_id);
            }

            let note = if standing_scheduled {
                "Scheduled turn outcome unknown after engine restart; not automatically retried"
            } else if hold {
                "Run interrupted by engine restart — waiting for your answer"
            } else if will_resume {
                "Run interrupted by engine restart — resuming"
            } else {
                "Run interrupted by engine restart"
            };
            let done = AgentEvent::Done {
                status: DoneStatus::Interrupted,
                result: None,
                error: Some(note.into()),
                session_id: None,
            };
            if !will_resume && !standing_scheduled {
                if let Some((message_id, _)) = &prompt {
                    self.inner.publish_for_messages(&chat_id, &done, std::slice::from_ref(message_id));
                } else {
                    self.inner.publish(&chat_id, &done);
                }
            } else {
                self.inner.publish(&chat_id, &done);
            }
            let stamped = handle.mark_abandoned_streams(note)?.len();
            self.set_status(&chat_id, SessionStatus::Idle, false);
            if hold {
                expired.extend(self.restore_open_approvals(&chat_id, &handle, held));
            }
            let expired_headers = self.settle_open_approvals(&chat_id, &handle, expired);
            if !expired_headers.is_empty() && !will_resume {
                self.inner.emit_recovery_signal(WorkerSignal::RestartExpired {
                    chat_id: chat_id.clone(),
                    headers: expired_headers.clone(),
                });
            }
            let outcome = if will_resume {
                InterruptedOutcome::Resumed
            } else if archived {
                // Skipped on purpose, not out of attempts.
                InterruptedOutcome::Stale
            } else if fresh && prompt.is_some() {
                InterruptedOutcome::Exhausted
            } else {
                InterruptedOutcome::Stale
            };
            if hold && self.inner.awaiting_input_count(&chat_id) > 0 {
                // The question card is the way on; a Resume offer would
                // re-send the turn behind it and ask again.
                self.inner.journal.clear_interrupted(&chat_id);
            } else {
                self.inner
                    .journal
                    .note_interrupted(&chat_id, outcome, now_ms());
            }
            tracing::info!(chat = %chat_id, stamped, will_resume, hold, attempts, "recovered stale session journal");
            recovered += 1;

            if !will_resume {
                continue;
            }
            let attempt = self.inner.journal.note_resume_attempt(&chat_id);
            let (user_id, prompt_text) = prompt.expect("gated by will_resume");
            self.spawn_revival_with_note(chat_id, user_id, prompt_text, attempt, restart_expired_note(&expired_headers));
        }
        Ok(recovered)
    }

    /// Show `held` questions again after a restart: reopen their cards, put
    /// the chat back to waiting on them and tell its parent. Returns the
    /// questions that could not be shown (no card left in the doc), for the
    /// caller to close.
    fn restore_open_approvals(
        &self,
        chat_id: &str,
        handle: &ChatDocHandle,
        held: Vec<crate::run_journal::PendingApprovalRecord>,
    ) -> Vec<crate::run_journal::PendingApprovalRecord> {
        let mut lost = Vec::new();
        let mut shown = Vec::new();
        for record in held {
            // An answer given after an earlier restart is already recorded:
            // its card stays closed while the others wait.
            if record.answers.is_some() {
                shown.push(record);
                continue;
            }
            match handle.reopen_input(&record.request_id) {
                Ok(true) => shown.push(record),
                Ok(false) => lost.push(record),
                Err(error) => {
                    tracing::warn!(chat = %chat_id, request = %record.request_id, %error, "could not show a question again after restart");
                    lost.push(record);
                }
            }
        }
        if shown.iter().all(|record| record.answers.is_some()) {
            // Nothing left to answer: close the rest too.
            lost.extend(shown);
            return lost;
        }
        let ids: HashSet<String> = shown.iter().map(|record| record.request_id.clone()).collect();
        self.inner.journal.update_pending_approvals(chat_id, |records| {
            for record in records.iter_mut().filter(|record| ids.contains(&record.request_id)) {
                record.restored = true;
            }
        });
        let waiting: Vec<mast_proto::AwaitingInput> = shown
            .into_iter()
            .filter(|record| record.answers.is_none())
            .map(|record| mast_proto::AwaitingInput { request_id: record.request_id, questions: record.questions })
            .collect();
        lock(&self.inner.awaiting_inputs).insert(chat_id.to_owned(), waiting.clone());
        self.set_status(chat_id, SessionStatus::AwaitingInput, false);
        for input in waiting {
            self.inner.emit_recovery_signal(WorkerSignal::Input { chat_id: chat_id.to_owned(), input });
        }
        lost
    }

    /// Close questions a restart left that can no longer be answered: forget
    /// them, cancel their approval history rows and say on each card that
    /// nothing was run. Returns a short label per closed question.
    fn settle_open_approvals(
        &self,
        chat_id: &str,
        handle: &ChatDocHandle,
        records: Vec<crate::run_journal::PendingApprovalRecord>,
    ) -> Vec<String> {
        let mut labels = Vec::new();
        for record in records {
            self.inner.journal.forget_pending_approval(chat_id, &record.request_id);
            if record.answers.is_some() {
                continue;
            }
            self.inner.cancel_ledger_request(chat_id, &record.request_id, record.questions.len());
            if let Err(error) = handle.close_input(&record.request_id, RESTART_EXPIRED_CARD_NOTE) {
                tracing::warn!(chat = %chat_id, request = %record.request_id, %error, "could not close a question after restart");
            }
            labels.extend(record.questions.iter().map(restart_request_label));
        }
        labels
    }

    fn revival_request(&self, host: &DocHost, chat_id: &str, prompt: &str) -> Option<RunRequest> {
        let mut request = self.last_request(chat_id).filter(|request| request.prompt == prompt)
            .or_else(|| host.request_from_chat_row(chat_id, prompt))
            .or_else(|| {
                let (_, cwd) = self.inner.journal_harness_session(chat_id)?;
                Some(RunRequest {
                    origin: Default::default(),
                    scheduled_task: None, scheduled_notion_writes: None, approval_rules: false,
                    prompt: String::new(), harness: None, model: None, reasoning: None,
                    model_options: Default::default(), cwd,
                    sandbox: mast_proto::SandboxLevel::WorkspaceWrite, auto_approve: false,
                    attachments: Vec::new(), resume: None, fork_from: None, worktree: None, instructions: None,
                })
            })?;
        request.prompt = prompt.to_owned();
        request.resume = None;
        request.worktree = None;
        if request.attachments.is_empty() {
            request.attachments = retry_prompt_attachments(prompt);
        }
        host.apply_chat_approval(chat_id, &mut request);
        host.follow_manager_setting(chat_id, &mut request);
        // After a credit fallback the chat's stored model wins over the model
        // of the failed request, so the step down sticks for every retry,
        // manual or not. Only the fallback changes a chat's stored model
        // behind the user's back; any other chat's last turn ran on the model
        // the user chose for it (perhaps just for that send), and a retry or a
        // crash revival must repeat that turn, not a later default. Keeping
        // this to chats with a fallback record is intended.
        if let Some(workspace) = self.inner.workspace()
            && crate::credit_fallback::has_record(&workspace, chat_id)
            && let Some(model) = workspace.chat_config(chat_id)
                .and_then(|config| config.model).filter(|model| !model.trim().is_empty())
        {
            request.model = Some(model);
        }
        Some(request)
    }

    /// Re-dispatch `prompt_text` (the chat's last user message, under its own
    /// id so the transcript never shows a duplicate) on the remembered harness
    /// session. Shared by boot auto-resume and the user's one-click Resume.
    pub(crate) fn spawn_revival(&self, chat_id: String, user_id: String, prompt_text: String, attempt: u32) {
        self.spawn_revival_with_note(chat_id, user_id, prompt_text, attempt, None);
    }

    /// [`Self::spawn_revival`], telling the agent first what the restart
    /// cancelled. The transcript keeps the user's message as it was: only the
    /// prompt the agent reads carries the note.
    fn spawn_revival_with_note(&self, chat_id: String, user_id: String, prompt_text: String, attempt: u32, note: Option<String>) {
        let sessions = self.clone();
        tokio::spawn(async move {
            let Some(host) = sessions.inner.doc_host() else {
                return;
            };
            let Some(mut request) = sessions.revival_request(&host, &chat_id, &prompt_text) else {
                tracing::warn!(chat = %chat_id, "auto-resume skipped: no run config");
                return;
            };
            if let Some(note) = note {
                request.prompt = format!("{note}\n\n{}", request.prompt);
            }
            let harness_id = host.harness_for_request(&chat_id, &request);
            if sessions.has_turn_quota() && harness_id != HarnessId::Mock {
                let command_id = format!(
                    "{REVIVAL_COMMAND_PREFIX}{}",
                    mast_proto::derive_id(&format!("{chat_id}:{user_id}:{attempt}"), "provider-revival"),
                );
                let payload = mast_doc::SessionCommandPayload::Run { request, message_id: user_id };
                if let Err(error) = host.queue_command_with_id(&chat_id, &command_id, payload)
                    .and_then(|_| host.persist_chat_now(&chat_id))
                {
                    tracing::warn!(chat = %chat_id, %error, "could not queue revival");
                }
                return;
            }
            match host
                .dispatch_with_source_context(
                    &sessions,
                    &chat_id,
                    harness_id,
                    request,
                    Some(user_id),
                )
                .await
            {
                Ok(_) => {
                    tracing::info!(chat = %chat_id, attempt, "auto-resumed crashed run")
                }
                Err(err) => {
                    tracing::warn!(chat = %chat_id, error = %err, "auto-resume dispatch failed")
                }
            }
        });
    }

    /// The last user text message of a hosted chat: `(entry id, text)`.
    fn last_user_prompt(&self, chat_id: &str) -> Option<(String, String)> {
        let handle = self.doc_handle(chat_id).ok()?;
        let entries = handle.doc().read_entries().ok()?;
        let user = entries.iter().rev().find(|entry| entry.role == MessageRole::User)?;
        if self.inner.queue_owns_user_message(chat_id, handle.doc(), &user.id) {
            return None;
        }
        user.parts.iter().find_map(|part| match part {
            MessagePart::Text { text, .. } => Some((user.id.clone(), text.clone())),
            _ => None,
        })
    }

    /// The interrupted-runs ledger (oldest first).
    pub fn interrupted_runs(&self) -> Vec<mast_proto::InterruptedRun> {
        self.inner.journal.interrupted_runs()
    }

    /// Forget a ledger entry without acting on it.
    pub fn dismiss_interrupted(&self, chat_id: &str) {
        self.inner.journal.clear_interrupted(chat_id);
    }

    /// Harnesses this device can run: installed and not turned off.
    pub(crate) fn enabled_harnesses(&self) -> Vec<HarnessId> {
        self.inner.registry.enabled_set()
    }

    /// [`Self::errored_limit`] for integration tests.
    #[doc(hidden)]
    pub fn errored_limit_for_test(&self, chat_id: &str) -> Option<(String, String)> {
        self.errored_limit(chat_id)
    }

    /// The error entry and limit code of a chat's latest turn when that turn
    /// ended errored on a usage or credits limit; `None` otherwise.
    pub(crate) fn errored_limit(&self, chat_id: &str) -> Option<(String, String)> {
        let code = self.errored_limit_code(chat_id)?;
        let entries = self.doc_handle(chat_id).ok()?.doc().read_entries().ok()?;
        let user_index = entries.iter().rposition(|entry| entry.role == MessageRole::User)?;
        let entry = entries[user_index + 1..].iter().rev().find(|entry|
            entry.parts.iter().any(|part| matches!(part, MessagePart::Error { .. })))?;
        Some((entry.id.clone(), code))
    }

    /// The limit code of the error that ended the chat's latest turn, when the
    /// journal ends in an errored `Done`. A journal only grows, so the same
    /// final seq is the same turn and its code is replayed once; a journal that
    /// is discarded and rewritten (no production caller) would need this entry
    /// dropped too. (The caller reads the transcript every time: it can change
    /// without a journal event.)
    fn errored_limit_code(&self, chat_id: &str) -> Option<String> {
        let Some((seq, AgentEvent::Done { status: DoneStatus::Errored, .. })) =
            self.inner.journal.last_event(chat_id).ok().flatten() else {
                lock(&self.inner.errored_codes).remove(chat_id);
                return None;
            };
        if let Some((_, code)) = lock(&self.inner.errored_codes).get(chat_id).filter(|(at, _)| *at == seq) {
            return code.clone();
        }
        let code = self.inner.journal.replay_last_turn(chat_id).ok()?.into_iter().rev().find_map(|(_, event)| match event {
            AgentEvent::Error { code: Some(code), .. } => Some(code),
            _ => None,
        });
        lock(&self.inner.errored_codes).insert(chat_id.to_owned(), (seq, code.clone()));
        code
    }

    /// Whether the chat has positively moved past error entry `entry_id`: a
    /// run is live, its last journal event is no longer an errored end, or its
    /// latest error entry is another one. A journal or transcript that cannot
    /// be read is not evidence, so it counts as not moved.
    pub(crate) fn moved_past_error(&self, chat_id: &str, entry_id: &str) -> bool {
        if self.has_live_run(chat_id) { return true; }
        match self.inner.journal.last_event(chat_id) {
            Ok(Some((_, AgentEvent::Done { status: DoneStatus::Errored, .. }))) => {}
            Ok(Some(_)) => return true,
            _ => return false,
        }
        let Ok(handle) = self.doc_handle(chat_id) else { return false };
        let Ok(entries) = handle.doc().read_entries() else { return false };
        let Some(user_index) = entries.iter().rposition(|entry| entry.role == MessageRole::User) else { return false };
        entries[user_index + 1..].iter().rev()
            .find(|entry| entry.parts.iter().any(|part| matches!(part, MessagePart::Error { .. })))
            .is_some_and(|entry| entry.id != entry_id)
    }

    /// Retry a particular error entry once. The entry id makes a delayed second
    /// click harmless even if the first retry has already finished.
    pub async fn retry_errored_turn(&self, chat_id: &str, error_entry_id: &str) -> Result<bool, EngineError> {
        let claim = (chat_id.to_owned(), error_entry_id.to_owned());
        {
            let mut claims = lock(&self.inner.retry_claims);
            if claims.contains(&claim) || self.has_live_run(chat_id) {
                return Ok(false);
            }
            claims.insert(claim.clone());
        }
        let result = self.retry_errored_turn_inner(chat_id, error_entry_id).await;
        if !matches!(result, Ok(true)) {
            lock(&self.inner.retry_claims).remove(&claim);
        }
        result
    }

    async fn retry_errored_turn_inner(&self, chat_id: &str, error_entry_id: &str) -> Result<bool, EngineError> {
        if self.has_live_run(chat_id) {
            return Ok(false);
        }
        // A Manager already handed off keeps its role-less, archived chat as
        // history: a late Retry must not bring it back to life.
        if let Some(workspace) = self.inner.workspace()
            && workspace.chat(chat_id)?.is_some_and(|chat| chat.archived && chat.is_standing_role_predecessor())
        {
            return Ok(false);
        }
        let Some((_, AgentEvent::Done { status: DoneStatus::Errored, .. })) =
            self.inner.journal.last_event(chat_id).ok().flatten() else {
                return Ok(false);
            };
        let handle = self.doc_handle(chat_id)?;
        let entries = handle.doc().read_entries()?;
        let Some(user_index) = entries.iter().rposition(|entry| entry.role == MessageRole::User) else {
            return Ok(false);
        };
        if entries[user_index + 1..].iter().rev().find(|entry|
            entry.parts.iter().any(|part| matches!(part, MessagePart::Error { .. })))
            .is_none_or(|entry| entry.id != error_entry_id) {
            return Ok(false);
        }
        let user = &entries[user_index];
        let Some(prompt) = user.parts.iter().find_map(|part| match part {
            MessagePart::Text { text, .. } => Some(text.clone()),
            _ => None,
        }) else { return Ok(false); };
        let Some(host) = self.inner.doc_host() else { return Ok(false); };
        let Some(request) = self.revival_request(&host, chat_id, &prompt) else { return Ok(false); };
        let harness = host.harness_for_request(chat_id, &request);
        if self.has_turn_quota() && harness != HarnessId::Mock {
            let id = mast_proto::derive_id(&format!("{chat_id}:{error_entry_id}"), "provider-manual-retry");
            self.queue_provider_retry(chat_id, &id, request, user.id.clone(), Some(error_entry_id.to_owned()), false)?;
        } else {
            host.dispatch_retry_with_source_context(self, chat_id, harness, request, user.id.clone(), error_entry_id.to_owned()).await?;
        }
        Ok(true)
    }

    /// One-click Resume / Resend for an interrupted turn: clear the entry and
    /// re-dispatch the last user message on the saved harness session. `false`
    /// when a run is live or there is nothing to re-send.
    pub fn resume_interrupted(&self, chat_id: &str) -> bool {
        if lock(&self.inner.runs).contains_key(chat_id) || self.is_superseded(chat_id) {
            return false;
        }
        let Some((user_id, prompt)) = self.last_user_prompt(chat_id) else {
            return false;
        };
        self.inner.journal.clear_interrupted(chat_id);
        let attempt = self.inner.journal.note_resume_attempt(chat_id);
        self.spawn_revival(chat_id.to_owned(), user_id, prompt, attempt);
        true
    }

    /// Repair a completed journal turn whose durable transcript stops at its
    /// user message. A crash used to be able to append terminal `Done` before
    /// `finish_segment` committed the assistant entry; imported native chats
    /// can have the same shape when their EOF assistant tail lags the cursor.
    ///
    /// This deliberately handles only the unambiguous shape: a hosted chat,
    /// terminal completed journal, last doc entry is a user message older than
    /// that journal, and the journal's final assistant id is absent. Replaying
    /// it is idempotent by that provider id.
    pub fn recover_completed_tails(&self) -> Result<usize, EngineError> {
        let Some(workspace) = self.inner.workspace() else {
            return Ok(0);
        };
        let mut recovered = 0usize;
        for chat in workspace.read_chats()? {
            if chat.device_id != self.inner.device_id {
                continue;
            }
            // Only the final turn matters; don't parse the whole journal.
            let events = self.inner.journal.replay_last_turn(&chat.id)?;
            let Some(tail) = completed_journal_tail(&events) else {
                continue;
            };
            let handle = self.doc_handle(&chat.id)?;
            let entries = handle.doc().read_entries()?;
            let Some(last) = entries
                .last()
                .filter(|entry| entry.role == MessageRole::User)
            else {
                continue;
            };
            // A later user entry can legitimately sit after the journal's last
            // completed turn (for example, a paused queue). Never attach the
            // older response beneath that newer prompt.
            if self
                .inner
                .journal
                .modified_at_ms(&chat.id)
                .is_some_and(|modified| last.created_at > modified)
            {
                continue;
            }
            if entries
                .iter()
                .any(|entry| entry.id == tail.assistant_message_id)
            {
                continue;
            }
            // Apply the same doc-boundary redaction/capping as the live writer;
            // full tool output remains journal-only by policy.
            let parts = render_parts(&tail.parts);
            let text = folded_text(&parts);
            handle.doc().push_message(&SessionMessageEntry {
                id: tail.assistant_message_id.clone(),
                role: MessageRole::Assistant,
                parts,
                created_at: last.created_at.saturating_add(1),
                device_id: self.inner.device_id.clone(),
                status: Some(MessageStatus::Complete),
                continuation_of: None,
            })?;
            self.inner.note_assistant_message(&chat.id, &text);
            recovered += 1;
            tracing::info!(chat = %chat.id, "recovered completed assistant tail from run journal");
        }
        Ok(recovered)
    }

    /// Graceful shutdown: interrupt every live run so streaming entries settle.
    pub async fn shutdown(&self) {
        self.inner.shutting_down.store(true, Ordering::SeqCst);
        let chats: Vec<String> = lock(&self.inner.runs).keys().cloned().collect();
        for chat_id in chats {
            if self.turn_in_flight(&chat_id) {
                self.inner.journal.mark_graceful_restart(&chat_id);
            } else {
                // A parked warm child has no turn to recover.
                self.inner.journal.clear_graceful_restart(&chat_id);
            }
            if let Err(err) = self.interrupt_preserving_restart(&chat_id).await {
                tracing::warn!(chat = %chat_id, error = %err, "shutdown interrupt failed");
            }
        }
    }

    fn is_live(&self, chat_id: &str, run_id: &str) -> bool {
        lock(&self.inner.runs)
            .get(chat_id)
            .is_some_and(|h| h.run_id == run_id)
    }

    fn set_status(&self, chat_id: &str, status: SessionStatus, fresh_start: bool) {
        self.inner.set_status(chat_id, status, fresh_start);
    }
}

impl Inner {
    fn turn_gate(&self) -> Option<&TurnGate> {
        if self.quota_off.load(std::sync::atomic::Ordering::SeqCst) {
            return None;
        }
        self.turn_quota.get()
    }

    /// A non-blocking notice for a turn the user typed that went out past a
    /// quota cap. The turn is already on its way; nothing waits on this.
    fn note_user_quota_warning(&self, chat_id: &str, attempt_id: &str) {
        let Some(text) = self.turn_gate().and_then(|gate| gate.take_user_warning(attempt_id)) else {
            return;
        };
        let Some(handle) = self.doc_host().and_then(|host| host.open(chat_id).ok()) else {
            return;
        };
        if let Err(error) =
            handle.write_system_notice(&format!("provider-quota-warning:{attempt_id}"), &text, now_ms())
        {
            tracing::warn!(chat = %chat_id, %error, "could not record the quota warning");
        }
    }

    /// Drop the pending warning of a user turn that was admitted but never
    /// went out, so the map does not keep it.
    /// Keep a claim whose message went out on none of the send paths (the
    /// live run would not stop, or queued messages were being recovered).
    /// The attempt stays claimed in the store, so the retry must go out on it
    /// instead of claiming again, which reads as a replay and drops it. Its
    /// "sent anyway" warning stays for the retry to show.
    fn keep_undelivered_claim(&self, attempt_id: String) {
        lock(&self.undelivered_claims).insert(attempt_id);
    }

    /// Whether `attempt_id` is a kept claim, consuming it.
    fn take_undelivered_claim(&self, attempt_id: &str) -> bool {
        lock(&self.undelivered_claims).remove(attempt_id)
    }

    fn discard_user_quota_warning(&self, attempt_id: &str) {
        if let Some(gate) = self.turn_gate() {
            let _ = gate.take_user_warning(attempt_id);
        }
    }

    /// The visible label for a turn that started without a quota check
    /// because its harness has no quota provider.
    fn note_provider_untracked(&self, chat_id: &str, attempt_id: &str, harness_id: HarnessId) {
        let Some(handle) = self.doc_host().and_then(|host| host.open(chat_id).ok()) else {
            return;
        };
        let name = self
            .registry
            .resolve(harness_id)
            .map(|harness| harness.display_name().to_owned())
            .unwrap_or_else(|_| format!("{harness_id:?}"));
        let text = format!(
            "Quota is not tracked for {name}; this turn will start without a quota check."
        );
        if let Err(error) =
            handle.write_system_notice(&format!("provider-untracked:{attempt_id}"), &text, now_ms())
        {
            tracing::warn!(chat = %chat_id, %error, "could not record the untracked quota notice");
        }
    }

    /// Journal + broadcast one event (the two unconditional legs of the pipeline).
    /// Sanitize before ANY journal/publish path, including nested subagent events.
    async fn prepare_generated_image(
        &self,
        chat_id: &str,
        event: AgentEvent,
        seen: &mut std::collections::HashSet<String>,
    ) -> Vec<AgentEvent> {
        let mut parents = Vec::new();
        let mut leaf = event;
        while let AgentEvent::Subagent {
            parent_tool_use_id,
            event,
        } = leaf
        {
            parents.push(parent_tool_use_id);
            leaf = *event;
        }
        let events = if let AgentEvent::GeneratedImage { id, path, .. } = leaf {
            let key = std::iter::once(chat_id)
                .chain(parents.iter().map(String::as_str))
                .chain(std::iter::once(id.as_str()))
                .collect::<Vec<_>>()
                .join("\0");
            if seen.contains(&key) {
                return vec![];
            }
            let result = if let Some((uploads, allowed_root)) = self.generated_images.get() {
                let uploads = uploads.clone();
                let root = allowed_root.clone();
                let stable_key = key.clone();
                tokio::task::spawn_blocking(move || {
                    uploads.import_generated_image(std::path::Path::new(&path), &root, &stable_key)
                })
                .await
                .unwrap_or_else(|err| Err(EngineError::Other(err.to_string())))
            } else {
                Err(EngineError::Other(
                    "Generated image intake is not configured".into(),
                ))
            };
            match result {
                Ok(image) => {
                    seen.insert(key);
                    vec![AgentEvent::GeneratedImage {
                        id,
                        path: image.path,
                        name: image.name,
                        mime_type: image.mime_type,
                    }]
                }
                Err(err) => {
                    tracing::warn!(chat = %chat_id, error = %err, "generated image import failed");
                    vec![
                        AgentEvent::ToolResult {
                            id: id.strip_suffix(":image").unwrap_or(&id).into(),
                            is_error: true,
                            output: None,
                            exit_code: None,
                            diff: None,
                        },
                        AgentEvent::Error {
                            code: None, resets_at: None, message: "Generated image unavailable".into(),
                        },
                    ]
                }
            }
        } else {
            vec![leaf]
        };
        events
            .into_iter()
            .map(|mut event| {
                for parent in parents.iter().rev() {
                    event = AgentEvent::Subagent {
                        parent_tool_use_id: parent.clone(),
                        event: Box::new(event),
                    };
                }
                event
            })
            .collect()
    }

    fn publish(&self, chat_id: &str, event: &AgentEvent) -> u64 {
        self.publish_for_messages(chat_id, event, &[])
    }

    fn publish_for_messages(&self, chat_id: &str, event: &AgentEvent, message_ids: &[String]) -> u64 {
        self.publish_record(chat_id, event, message_ids, None)
    }

    fn publish_observation(&self, chat_id: &str, event: &AgentEvent, message_ids: &[String], observation_id: &str) -> u64 {
        self.publish_record(chat_id, event, message_ids, Some(observation_id))
    }

    fn publish_record(&self, chat_id: &str, event: &AgentEvent, message_ids: &[String], observation_id: Option<&str>) -> u64 {
        if let Some(usage) = self.token_usage.get() { usage.observe(chat_id, event); }
        let mut leaf=event;
        while let AgentEvent::Subagent {event,..}=leaf {leaf=event;}
        // Private telemetry has its own durable ledger. Do not send new event
        // variants to older UI clients or include them in transcript replay.
        if matches!(leaf,AgentEvent::UsageMeasurement{..}|AgentEvent::UsageDiagnostic{..}) {return 0;}
        let mut journal_event = event.clone();
        if let AgentEvent::SessionStarted { chat_id: event_chat, space_id, .. } = &mut journal_event {
            *event_chat = Some(chat_id.to_owned());
            *space_id = self.workspace().and_then(|ws| ws.chat(chat_id).ok().flatten())
                .and_then(|chat| chat.space_id);
        }
        let appended = match observation_id {
            Some(id) => self.journal.append_observation(chat_id, &journal_event, message_ids, id, false),
            None => self.journal.append_for_messages(chat_id, &journal_event, message_ids),
        };
        let seq = match appended {
            Ok(seq) => seq,
            Err(err) => {
                tracing::error!(chat = %chat_id, error = %err, "journal append failed");
                0
            }
        };
        if seq != 0 {
            match event {
                AgentEvent::SessionStarted { .. } => {
                    lock(&self.usage_limits).insert(chat_id.to_owned(), None);
                }
                AgentEvent::Error { code: Some(code), resets_at: Some(at), .. }
                    if matches!(code.as_str(), "usage_5h" | "usage_weekly" | "usage_weekly_model") => {
                        lock(&self.usage_limits).insert(chat_id.to_owned(), Some(SessionsEngine::cap_usage_limit_reset(*at)));
                    }
                _ => {}
            }
        }
        if let Some(hub) = lock(&self.hubs).get(chat_id) {
            let _ = hub.send(JournaledEvent {
                seq,
                event: event.clone(),
            });
        }
        seq
    }

    /// Bump the session's freshness on stream activity WITHOUT a status
    /// transition. Long silent-LOOKING stretches (thinking heartbeats, a big
    /// tool input being generated) still carry events — the UI's 45s
    /// staleness gate must not flip "Working" off mid-run. Throttled: a
    /// workspace-doc mirror per delta would be far too chatty.
    fn touch_session(&self, chat_id: &str) {
        const TOUCH_THROTTLE_MS: i64 = 10_000;
        let now = Utc::now();
        {
            let mut statuses = lock(&self.statuses);
            let Some(entry) = statuses.get_mut(chat_id) else {
                return;
            };
            let age = now
                .signed_duration_since(entry.updated_at)
                .num_milliseconds();
            if age < TOUCH_THROTTLE_MS {
                return;
            }
            entry.updated_at = now;
            #[cfg(test)]
            let publication_start = publication_metrics::cpu_ns();
            let mut list: Vec<Session> = statuses.values().cloned().collect();
            list.sort_by(|a, b| a.chat_id.cmp(&b.chat_id));
            #[cfg(test)]
            publication_metrics::record(&publication_metrics::LOCAL, &publication_metrics::LOCAL_CPU, publication_start);
            self.sessions_tx.send_replace(list);
        }
        self.mirror_status(chat_id);
    }

    fn transition(&self, chat_id: &str) -> Arc<Mutex<Option<String>>> {
        lock(&self.transitions).entry(chat_id.to_owned()).or_default().clone()
    }

    fn set_status(&self, chat_id: &str, status: SessionStatus, fresh_start: bool) {
        let transition = self.transition(chat_id);
        let closed = {
            let _fence = lock(&transition);
            self.update_status(chat_id, status, fresh_start, None)
        };
        self.publish_transition(chat_id, closed);
    }

    fn mirror_status(&self, chat_id: &str) {
        let _publication = lock(&self.status_publication);
        let session = lock(&self.statuses).get(chat_id).cloned();
        if let (Some(ws), Some(session)) = (self.workspace(), session) {
            ws.record_session(&session);
        }
    }

    fn publish_transition(&self, chat_id: &str, closed: Option<Option<String>>) {
        self.mirror_status(chat_id);
        self.close_reminder(chat_id, closed);
    }

    /// Records (or clears) the background job the chat waits on, in its
    /// status row, so views can show "waiting on build" apart from idle.
    fn set_job_wait_inner(&self, chat_id: &str, wait: Option<mast_proto::JobWait>) {
        let live = lock(&self.statuses).contains_key(chat_id);
        // After a restart there is no live row: read the persisted one, so a clear reaches
        // it and a new wait keeps what it recorded (todo progress, last completed turn).
        let persisted = if live { None } else { self.workspace().and_then(|workspace| workspace.session(chat_id)) };
        if !live && wait.is_none() {
            if let (Some(workspace), Some(mut row)) = (self.workspace(), persisted)
                && row.job_wait.is_some() {
                row.job_wait = None;
                row.updated_at = Utc::now();
                workspace.record_session(&row);
            }
            return;
        }
        {
            let mut statuses = lock(&self.statuses);
            let now = Utc::now();
            let entry = statuses.entry(chat_id.to_string()).or_insert_with(|| Session {
                last_completed_turn: persisted.as_ref().and_then(|row| row.last_completed_turn.clone()),
                awaiting_input: None,
                last_turn_tool_failures: None,
                todo_progress: persisted.as_ref().and_then(|row| row.todo_progress),
                job_wait: None,
                chat_id: chat_id.to_string(),
                device_id: self.device_id.clone(),
                status: SessionStatus::Idle,
                started_at: None,
                updated_at: now,
            });
            if entry.job_wait == wait { return; }
            entry.job_wait = wait;
            entry.updated_at = now;
            let mut list: Vec<Session> = statuses.values().cloned().collect();
            list.sort_by(|a, b| a.chat_id.cmp(&b.chat_id));
            self.sessions_tx.send_replace(list);
        }
        self.mirror_status(chat_id);
    }

    fn set_todo_progress(&self, chat_id: &str, progress: mast_proto::TodoProgress) {
        let session = {
            let mut statuses = lock(&self.statuses);
            let Some(entry) = statuses.get_mut(chat_id) else { return; };
            if entry.todo_progress == Some(progress) { return; }
            entry.todo_progress = Some(progress);
            let session = entry.clone();
            #[cfg(test)]
            let publication_start = publication_metrics::cpu_ns();
            let mut list: Vec<Session> = statuses.values().cloned().collect();
            list.sort_by(|a, b| a.chat_id.cmp(&b.chat_id));
            #[cfg(test)]
            publication_metrics::record(&publication_metrics::LOCAL, &publication_metrics::LOCAL_CPU, publication_start);
            self.sessions_tx.send_replace(list);
            session
        };
        let _ = session;
        self.mirror_status(chat_id);
    }

    fn close_reminder(&self, chat_id: &str, closed: Option<Option<String>>) {
        if let Some(delivered) = closed {
            self.agent_tokens.manager_status().test_hook("close", chat_id);
            self.agent_tokens.manager_status().turn_closed(chat_id, delivered.as_deref());
            self.agent_tokens.manager_status().test_hook("closed", chat_id);
        }
    }

    fn update_status(
        &self,
        chat_id: &str,
        status: SessionStatus,
        fresh_start: bool,
        completed_turn: Option<String>,
    ) -> Option<Option<String>> {
        self.update_status_at_boundary(chat_id, status, fresh_start, completed_turn, false)
    }

    /// Change local status and capture the exact reminder this turn received.
    /// The caller holds the transition fence. Workspace mirroring and the
    /// delayed reminder callback run after releasing it.
    fn update_status_at_boundary(
        &self,
        chat_id: &str,
        status: SessionStatus,
        fresh_start: bool,
        completed_turn: Option<String>,
        continuing_steer: bool,
    ) -> Option<Option<String>> {
        if status == SessionStatus::Working && let Some(usage) = self.token_usage.get() {
            usage.activate(chat_id);
        }
        let now = Utc::now();
        let delivered_reminder;
        let (previous_todo, previous_job_wait) = if lock(&self.statuses).contains_key(chat_id) { (None, None) } else {
            let previous = self.workspace().and_then(|workspace| workspace.session(chat_id));
            (previous.as_ref().and_then(|session| session.todo_progress), previous.and_then(|session| session.job_wait))
        };
        {
            let mut statuses = lock(&self.statuses);
            let existed = statuses.contains_key(chat_id);
            let entry = statuses
                .entry(chat_id.to_string())
                .or_insert_with(|| Session {
                    last_completed_turn: None,
                    awaiting_input: None,
                    last_turn_tool_failures: None, todo_progress: previous_todo, job_wait: previous_job_wait,
                    chat_id: chat_id.to_string(),
                    device_id: self.device_id.clone(),
                    status,
                    started_at: None,
                    updated_at: now,
                });
            // Repeated Working notifications carry no new state. Refresh the
            // heartbeat at the same cadence as stream activity instead of
            // publishing a new timestamp for every notification.
            if existed && entry.status == SessionStatus::Working
                && status == SessionStatus::Working
                && !fresh_start
                && !continuing_steer
                && completed_turn.is_none()
                && now.signed_duration_since(entry.updated_at).num_milliseconds() < 10_000
            {
                return None;
            }
            // `started_at` is the elapsed-timer base and must only ever mean
            // "this turn". Entering Working from a settled state always
            // restamps (a steer into a parked session is a NEW turn — reusing
            // the old base showed the previous turn's 30min on send), and a
            // settled session drops its base entirely so no later reader can
            // resurrect a stale elapsed.
            let was_active = matches!(
                entry.status,
                SessionStatus::Working | SessionStatus::AwaitingInput
            );
            // A turn ends when an active session settles: the same boundary
            // `started_at` and the tool-failure ledger use. Only an in-memory
            // snapshot is captured under the status lock, before a new turn can start.
            let settled = matches!(status, SessionStatus::Idle | SessionStatus::Errored);
            let turn_closed = was_active && (settled || continuing_steer);
            delivered_reminder = if existed && turn_closed {
                Some(self.agent_tokens.manager_status().delivered_reminder(chat_id))
            } else {
                None
            };
            if let Some(turn) = completed_turn {
                entry.last_completed_turn = Some(turn);
            }
            if !was_active && matches!(status, SessionStatus::Working | SessionStatus::AwaitingInput) {
                lock(&self.turn_failures).remove(chat_id);
            }
            if turn_closed {
                let failures = lock(&self.turn_failures).remove(chat_id);
                entry.last_turn_tool_failures = failures.clone();
                if let Some(failures) = failures {
                    let _ = self.worker_signals.send(WorkerSignal::ToolFailures { chat_id: chat_id.to_owned(), failures });
                }
            }
            if settled || continuing_steer {
                lock(&self.awaiting_inputs).remove(chat_id);
            }
            entry.awaiting_input = if status == SessionStatus::AwaitingInput {
                lock(&self.awaiting_inputs).get(chat_id).and_then(|inputs| inputs.first().cloned())
            } else { None };
            entry.status = status;
            entry.updated_at = now;
            match status {
                SessionStatus::Working if fresh_start || !was_active => {
                    entry.started_at = Some(now);
                }
                SessionStatus::Working | SessionStatus::AwaitingInput => {}
                SessionStatus::Idle | SessionStatus::Errored => {
                    entry.started_at = None;
                }
            }
            #[cfg(test)]
            let publication_start = publication_metrics::cpu_ns();
            let mut list: Vec<Session> = statuses.values().cloned().collect();
            list.sort_by(|a, b| a.chat_id.cmp(&b.chat_id));
            #[cfg(test)]
            publication_metrics::record(&publication_metrics::LOCAL, &publication_metrics::LOCAL_CPU, publication_start);
            self.sessions_tx.send_replace(list);
        }
        delivered_reminder
    }

    fn capture_friction(&self, chat_id: &str, kind: mast_proto::FrictionKind, summary: &str, detail: &str, approval: Option<mast_proto::FrictionApproval>) -> Option<String> {
        if !self.auto_capture_friction.load(Ordering::Relaxed) { return None; }
        let report = self.friction_report(chat_id, kind, summary, detail, approval, None)?;
        let ws = self.workspace()?;
        match ws.record_friction(report) { Ok(row) => Some(row.id), Err(err) => { tracing::warn!(error = %err, "automatic friction capture failed"); None } }
    }

    fn friction_report(&self, chat_id: &str, kind: mast_proto::FrictionKind, summary: &str, detail: &str, approval: Option<mast_proto::FrictionApproval>, harness: Option<HarnessId>) -> Option<mast_proto::FrictionReport> {
        let ws = self.workspace()?;
        let chat = ws.chat(chat_id).ok()??;
        let space_id = chat.space_id.clone().filter(|s| !s.is_empty())?;
        let clean = |text: &str, limit: usize| mast_harness::redact::redact_secrets(text).chars().take(limit).collect::<String>();
        let harness = harness.or_else(|| lock(&self.runs).get(chat_id).map(|run| run.runtime_config.harness_id))
            .or_else(|| chat.config.as_ref().map(|c| c.harness));
        let harness = harness.and_then(|h| serde_json::to_value(h).ok()).and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_else(|| "unknown".into());
        let now = now_ms();
        Some(mast_proto::FrictionReport {
            id: String::new(), space_name: None, kind, summary: clean(summary, 140), what_happened: clean(detail, 4096),
            workaround: None, suggestion: None, approval: approval.map(|a| { let command = clean(&a.command, 1024); mast_proto::FrictionApproval { exact: a.exact && command == a.command, command, why: clean(&a.why, 2048), answer: a.answer } }), severity: None, links: vec![],
            provenance: mast_proto::FrictionProvenance { chat_id: chat_id.to_owned(), harness: clean(&harness, 128), model: chat.actual_model.or_else(|| chat.config.and_then(|c| c.model)).map(|s| clean(&s, 256)), space_id: space_id.clone(), work_item_id: ws.chat_assigned_work_item(chat_id, &space_id), branch: chat.branch.map(|s| clean(&s, 256)), created_at: now, source: mast_proto::FrictionSource::Auto, file_name: None },
            fingerprint: String::new(), occurrences: 0, occurrence_history: Vec::new(), last_seen: now, status: mast_proto::FrictionStatus::Open, promoted_item_id: None, promoted_at: None,
        })
    }

    fn match_space_approval_rule(&self, chat_id: &str, question: &UserInputQuestion) -> Option<String> {
        if !matches!(question.header.as_str(), "Approve command" | "Approve command (subagent)") || !question.options.starts_with(&["Yes".to_owned(), "No".to_owned()]) { return None; }
        let details = question.command_approval.as_ref()?;
        self.match_space_rule_for_command(chat_id, &details.command, details.cwd.as_deref()?, false)
    }

    /// Match a command against the Space's enabled `ApprovalRule`s; returns the matched rule ids.
    pub(crate) fn match_space_rule_for_command(&self, chat_id: &str, command: &serde_json::Value, cwd: &str, any_harness: bool) -> Option<String> {
        use mast_proto::work_outline::ApprovalRuleHarness;
        let ws = self.workspace()?;
        let chat = ws.chat(chat_id).ok()??;
        let space_id = chat.space_id.clone()?;
        let space = ws.space(&space_id).ok()??;
        if space.device_id != self.device_id { return None; }
        let harness_id = lock(&self.runs).get(chat_id).map(|run| run.runtime_config.harness_id)
            .or_else(|| chat.config.as_ref().map(|c| c.harness));
        let rule_harness = match harness_id {
            Some(HarnessId::Codex) => ApprovalRuleHarness::Codex,
            Some(HarnessId::ClaudeCode) => ApprovalRuleHarness::ClaudeCode,
            _ if any_harness => ApprovalRuleHarness::Any,
            _ => return None,
        };
        let inputs = ws.work_outline_inputs(&space_id);
        let snapshot = mast_doc::materialize_work_outline(&space_id, &inputs);
        let space_root = std::path::Path::new(&space.path);
        let canonical_cwd = std::path::Path::new(cwd).canonicalize().ok()?;
        let canonical_space = space_root.canonicalize().ok()?;
        let mut eligible = snapshot.space_settings.approval_rules;
        let alternate_root;
        let root = if canonical_cwd.starts_with(&canonical_space) {
            space_root
        } else {
            alternate_root = match crate::diff_targets::selected_approval_checkout(&ws, &chat, &self.device_id) {
                Some(path) if canonical_cwd.starts_with(&path) => path,
                _ => return None,
            };
            // Existing unscoped Space rules must not acquire new permissions
            // merely because a chat selected another checkout.
            eligible.retain(|rule| rule.cwd_scope.as_deref().and_then(|scope| std::path::Path::new(scope).canonicalize().ok()).as_ref() == Some(&alternate_root));
            alternate_root.as_path()
        };
        let rules = crate::approval_commands::matching_rules(command, rule_harness, std::path::Path::new(cwd), &[root], &eligible)?;
        let mut ids = rules.iter().map(|rule| rule.id.as_str()).collect::<Vec<_>>();
        ids.sort_unstable();
        ids.dedup();
        let labels = ids.join(", ");
        // The audit summary must retain every rule id without truncation.
        if labels.chars().count() > 118 { return None; }
        Some(labels)
    }

    /// Record one use of Space approval rules by a build job, so each rule's
    /// `hitCount` and `lastUsedAt` (derived from these reports) advance.
    pub(crate) fn record_build_rule_use(&self, chat_id: &str, rule_ids: &str, command: &str) {
        let approval = mast_proto::FrictionApproval { command: command.to_owned(), why: "Queued build job".into(), answer: Some(true), exact: true };
        let summary = format!("Auto-approved by rule {rule_ids}");
        let Some(report) = self.friction_report(chat_id, mast_proto::FrictionKind::Permission, &summary, "build_enqueue matched a Space approval rule", Some(approval), None) else { return };
        if let Some(ws) = self.workspace() && let Err(error) = ws.record_friction(report) {
            tracing::warn!(%error, "build rule use could not be recorded");
        }
    }

    /// Defer history for prompts offering Always Allow until the user chooses
    /// an ordinary answer. Saving a reusable rule uses the existing settings path.
    fn record_pending_approval(&self, chat_id: &str, request_id: &str, question: &UserInputQuestion, index: usize, harness: HarnessId) {
        if question.options.iter().any(|label| mast_proto::is_always_allow_label(label)) { return; }
        let Some(approval) = friction_approval(question) else { return };
        let Some(ws) = self.workspace() else { return };
        let harness = serde_json::to_value(harness).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_else(|| "unknown".into());
        let id = ledger_request_id(request_id, index);
        let cwd = question.command_approval.as_ref().and_then(|details| details.cwd.as_deref());
        if let Err(error) = ws.record_approval_ledger(&[crate::workspace_host::ApprovalLedgerInput {
            chat_id, request_id: &id, command: &approval.command, cwd, harness,
            source: mast_proto::LedgerSource::Prompt, decided: None,
        }]) {
            tracing::warn!(%error, "approval history could not record a pending request");
        }
    }

    /// Send a boot-recovery signal now if the wake service listens, or keep
    /// it for [`SessionsEngine::take_recovery_signals`].
    fn emit_recovery_signal(&self, signal: WorkerSignal) {
        let mut kept = lock(&self.recovery_signals);
        if self.worker_signals.receiver_count() == 0 {
            kept.push(signal);
        } else {
            let _ = self.worker_signals.send(signal);
        }
    }

    fn awaiting_input_count(&self, chat_id: &str) -> usize {
        lock(&self.awaiting_inputs).get(chat_id).map_or(0, Vec::len)
    }

    /// A turn ended normally: no question it or a restart left open can be
    /// answered any more. Close the cards boot recovery reopened.
    fn close_open_approvals_after_turn(&self, chat_id: &str) {
        let records = self.journal.update_pending_approvals(chat_id, std::mem::take);
        let restored: Vec<_> = records.into_iter().filter(|record| record.restored && record.answers.is_none()).collect();
        if restored.is_empty() {
            return;
        }
        let Some(handle) = self.doc_host().and_then(|host| host.open(chat_id).ok()) else { return };
        for record in restored {
            if let Err(error) = handle.close_input(&record.request_id, RESTART_SUPERSEDED_CARD_NOTE) {
                tracing::warn!(chat = %chat_id, request = %record.request_id, %error, "could not close a restored question");
            }
        }
    }

    /// Use the one-time pass for `question`, if a Yes after a restart left one.
    fn take_restart_grant(&self, chat_id: &str, question: &UserInputQuestion) -> bool {
        let key = restart_grant_key(question);
        let now = now_ms();
        let mut grants = lock(&self.restart_grants);
        let Some(list) = grants.get_mut(chat_id) else { return false };
        list.retain(|grant| grant.expires_at_ms > now);
        let found = list.iter().position(|grant| grant.key == key).map(|index| list.remove(index));
        if list.is_empty() {
            grants.remove(chat_id);
        }
        found.is_some()
    }

    /// Settle the ledger records of a request that ended without an answer.
    fn cancel_ledger_request(&self, chat_id: &str, request_id: &str, questions: usize) {
        let Some(ws) = self.workspace() else { return };
        for index in 0..questions.max(1) {
            ws.cancel_approval_ledger(chat_id, &ledger_request_id(request_id, index));
        }
    }

    /// The doc host, once wired. `None` before assembly or after retirement.
    fn doc_host(&self) -> Option<DocHost> {
        lock(&self.doc_host).clone()
    }

    fn workspace(&self) -> Option<crate::workspace_host::WorkspaceHost> {
        self.doc_host().and_then(|host| host.workspace().cloned())
    }

    /// The kind of job a chat's agent-led turns do, for sizing their quota
    /// reservation. A top-level chat counts as a Manager when it holds that
    /// standing role and as a user conversation otherwise.
    fn turn_kind(&self, chat_id: &str) -> crate::quota_costs::TurnKind {
        use crate::quota_costs::TurnKind;
        use mast_proto::{StandingRoleKind, context_profile::ProfileRole};

        let Some(workspace) = self.workspace() else {
            return TurnKind::Worker;
        };
        let Some(chat) = workspace.chat(chat_id).ok().flatten() else {
            return TurnKind::Worker;
        };
        let role = if chat.parent_chat_id.is_none() {
            match workspace.standing_role_of_chat(chat_id).map(|standing| standing.role) {
                Some(StandingRoleKind::Manager) => ProfileRole::Manager,
                Some(StandingRoleKind::Lead) => ProfileRole::Lead,
                _ => ProfileRole::Interactive,
            }
        } else {
            child_role(&workspace, chat_id, chat.space_id.as_deref())
        };
        match role {
            ProfileRole::Worker => TurnKind::Worker,
            ProfileRole::Verifier => TurnKind::Verifier,
            ProfileRole::Reviewer => TurnKind::Reviewer,
            ProfileRole::Coordinator => TurnKind::Coordinator,
            ProfileRole::Lead => TurnKind::Lead,
            ProfileRole::Manager => TurnKind::Manager,
            ProfileRole::Title => TurnKind::Optional,
            ProfileRole::Interactive => TurnKind::UserMessage,
        }
    }

    /// Whether an "ignore quota limits" override covers `chat_id`: its Space,
    /// or its work item or an ancestor. Nothing is read unless an override is
    /// saved, and the work outline only when one names a work item.
    fn quota_overridden(&self, chat_id: &str) -> bool {
        let Some(gate) = self.turn_gate() else {
            return false;
        };
        let settings = crate::quota_settings::load(gate.store_root());
        if settings.overrides.is_empty() {
            return false;
        }
        let Some(workspace) = self.workspace() else {
            return false;
        };
        let Some(space_id) = workspace
            .chat(chat_id)
            .ok()
            .flatten()
            .and_then(|chat| chat.space_id)
            .filter(|space| !space.is_empty())
        else {
            return false;
        };
        crate::quota_override::for_chat(
            &settings,
            &space_id,
            chat_id,
            || mast_doc::materialize_work_outline(&space_id, &workspace.work_outline_inputs(&space_id)),
            chrono::Utc::now(),
        )
        .is_some()
    }

    /// Whether the chat's row is archived. Unreadable state counts as live:
    /// a transient read error must not kill a working session.
    fn chat_is_archived(&self, chat_id: &str) -> bool {
        self.workspace()
            .and_then(|ws| ws.chat(chat_id).ok().flatten())
            .is_some_and(|chat| chat.archived)
    }

    /// End a parked session's child: archived chats must not keep background
    /// work (Monitors, background tasks) alive.
    /// Returns whether the child was ended: the archived flag is re-read INSIDE
    /// the transition fence so a resume that won the race is not torn down.
    fn cancel_run_token(&self, chat_id: &str, run_id: &str) -> bool {
        let transition = self.transition(chat_id);
        let _fence = lock(&transition);
        if !self.chat_is_archived(chat_id) {
            return false;
        }
        let token = lock(&self.runs)
            .get(chat_id)
            .filter(|h| h.run_id == run_id)
            .map(|h| h.interrupt_token.clone());
        if let Some(token) = token {
            token.cancel();
        }
        true
    }

    /// Sidebar freshness: push a message-persist preview into the chat's workspace row.
    /// Also the mining tap's choke point for user/assistant MESSAGE text
    /// (ticket 0xx design item 4): every call site already hands this the
    /// full, just-arrived text for a user prompt (dispatch) or a completed
    /// assistant segment (Steered/Done/quiesce boundaries) — exactly "new
    /// text", so the regex scans here stay cheap with no re-scanning.
    fn note_message(&self, chat_id: &str, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(ws) = self.workspace() {
            ws.note_message(chat_id, text);
            crate::chat_links::mine_ticket_mention(&ws, chat_id, text);
            crate::chat_links::mine_pr_mention(&ws, chat_id, text);
        }
    }

    /// [`Self::note_message`] for a completed assistant segment, plus the
    /// assistant-text listener.
    fn note_assistant_message(&self, chat_id: &str, text: &str) {
        self.note_message(chat_id, text);
        if !text.is_empty()
            && let Some(listener) = self.assistant_text_listener.get()
        {
            listener(chat_id, text);
        }
    }

    /// Record the chat's harness-native session id (and its cwd): live-process
    /// cache plus the durable workspace chat row — the row is what survives an
    /// engine restart (zeron sessions.ts:1039).
    fn remember_harness_session(&self, chat_id: &str, session_id: &str, cwd: &str) {
        if session_id.is_empty() {
            return;
        }
        lock(&self.harness_sessions).insert(
            chat_id.to_string(),
            HarnessSessionRef {
                session_id: session_id.to_string(),
                cwd: cwd.to_string(),
            },
        );
        if let Some(ws) = self.workspace() {
            ws.set_chat_harness_session(chat_id, session_id, cwd);
        }
    }

    /// Stamp the model the harness reported on the chat row, so the UI and MCP
    /// can show what actually ran (not what the picker defaulted to).
    fn remember_actual_model(&self, chat_id: &str, model: &str) {
        if let Some(ws) = self.workspace() {
            ws.set_chat_actual_model(chat_id, model);
        }
    }

    /// The model of the newest `SessionStarted` in the chat's journal that
    /// reported one.
    fn journal_actual_model(&self, chat_id: &str) -> Option<String> {
        self.journal
            .find_rev(chat_id, |_, event| match event {
                AgentEvent::SessionStarted { harness, model, .. } => {
                    reported_model(harness, &model).map(str::to_owned)
                }
                _ => None,
            })
            .ok()
            .flatten()
    }

    // NB: there is deliberately no `forget_harness_session` anymore. The old
    // tombstone fired on "run died before SessionStarted", which — since the
    // ACP conversion made stale ids a harness-internal fallback — only ever
    // meant a child STARTUP failure, and permanently severed good
    // conversations (user incident 2026-08-13). A truly stale id simply
    // yields a fresh session whose SessionStarted overwrites the row.

    /// The session id to resume for a run in `chat_id` launching from `cwd`
    /// (zeron sessions.ts:736, looked up on every dispatch):
    /// live-process cache → workspace chat row → journal scan (the crash path
    /// where the debounced row write never landed — SessionStarted/Done events
    /// are journaled per event, flushed immediately). Cwd-gated throughout:
    /// harness session stores are keyed by cwd, so a session created elsewhere
    /// never rides `--resume`. An empty stored id is the explicit tombstone —
    /// no resume, no falling through to staler sources.
    fn resume_for(&self, chat_id: &str, cwd: &str) -> Option<String> {
        let cwd_ok = |session_cwd: &str| session_cwd.is_empty() || session_cwd == cwd;
        if let Some(known) = lock(&self.harness_sessions).get(chat_id).cloned() {
            return (!known.session_id.is_empty() && cwd_ok(&known.cwd))
                .then_some(known.session_id);
        }
        if let Some(ws) = self.workspace()
            && let Some((session_id, session_cwd)) = ws.chat_harness_session(chat_id)
        {
            return (!session_id.is_empty() && cwd_ok(session_cwd.as_deref().unwrap_or("")))
                .then_some(session_id);
        }
        let (session_id, session_cwd) = self.journal_harness_session(chat_id)?;
        // Cache the journal hit (memory + row) so later dispatches skip the scan.
        self.remember_harness_session(chat_id, &session_id, &session_cwd);
        cwd_ok(&session_cwd).then_some(session_id)
    }

    /// The cwd a dispatch runs in: the projectless remap of `~` / HOME for
    /// unbound Chats, and the cwd unchanged for a bound Chat (Work Outline
    /// contract 6.3: a bound Chat runs in its validated execution root or
    /// not at all; validation rejects HOME as a root, so remapping it to the
    /// projectless directory would silently run elsewhere).
    fn resolve_dispatch_cwd(&self, chat_id: &str, cwd: &str) -> Result<String, EngineError> {
        let bound = self
            .workspace()
            .is_some_and(|ws| ws.chat_execution_binding_state(chat_id).is_bound());
        if bound {
            return Ok(cwd.to_owned());
        }
        resolve_run_cwd(&self.journal, chat_id, cwd)
    }

    /// [`Self::resume_for`] with the Work Outline execution-scope rule
    /// (contract 6.3, fallback F6): for a BOUND Chat a stored native session
    /// whose cwd differs from the (validated) launch cwd, or is unknown, is
    /// an `execution-scope:resumeRootMismatch` error, never a silent fresh
    /// session. No stored session (or the explicit empty-id tombstone) starts
    /// fresh. Unbound Chats keep today's cwd-gated behavior.
    /// The harness a chat runs on: its pinned managed account's scoped
    /// instance, or the shared Default one. The pin is decided on the chat's
    /// first run (see [`crate::managed_accounts::ManagedAccounts::resolve_for_chat`]).
    pub(crate) fn harness_for_chat_account(
        &self,
        chat_id: &str,
        harness_id: HarnessId,
    ) -> Result<(Arc<dyn Harness>, Option<String>), EngineError> {
        let Some(accounts) = self.managed_accounts.get() else {
            return Ok((self.registry.resolve(harness_id)?, None));
        };
        let chat = self.workspace().and_then(|ws| ws.chat(chat_id).ok().flatten());
        // A follow-up chat starts on the account of the run it follows up on,
        // like a side chat. The pin is taken here, on the host that runs the
        // chat (the run's own host), not where `createChat` was handled: the
        // account store is per device, and only the host holds the run's pin.
        // A pin the chat already has is never replaced.
        if let Some(run_id) = chat.as_ref().and_then(|chat| chat.followup_of.as_deref())
            && accounts.chat_pin(chat_id, harness_id).is_none()
            && let Some(pin) = accounts.chat_pin(run_id, harness_id)
            && let Err(err) = accounts.pin_chat(chat_id, harness_id, &pin)
        {
            tracing::warn!(chat = %chat_id, run = %run_id, error = %err,
                "follow-up chat account pin failed");
        }
        let space_id = chat.and_then(|chat| chat.space_id);
        let has_prior_session = self.stored_harness_session(chat_id).is_some();
        let account = accounts.resolve_for_chat(
            chat_id,
            space_id.as_deref(),
            harness_id,
            has_prior_session,
        )?;
        let harness = self
            .registry
            .resolve_for_home(harness_id, account.as_ref().map(|a| a.home.as_path()))?;
        Ok((harness, account.map(|account| account.id)))
    }

    fn checked_resume_for(&self, chat_id: &str, cwd: &str) -> Result<Option<String>, EngineError> {
        // A malformed binding row is bound-and-invalid (configInvalid).
        let bound = match self.workspace() {
            Some(ws) => ws.checked_chat_execution_binding(chat_id)?.is_some(),
            None => false,
        };
        if !bound {
            return Ok(self.resume_for(chat_id, cwd));
        }
        let Some((session_id, session_cwd)) = self.stored_harness_session(chat_id) else {
            return Ok(None);
        };
        if session_id.is_empty() {
            return Ok(None);
        }
        let same = !session_cwd.is_empty()
            && crate::execution_scope::canonical_lenient(std::path::Path::new(&session_cwd))
                == crate::execution_scope::canonical_lenient(std::path::Path::new(cwd));
        if same {
            return Ok(Some(session_id));
        }
        Err(EngineError::Other(
            crate::execution_scope::rejection_message(&[
                mast_proto::ExecutionValidationError::ResumeRootMismatch {
                    expected_path: cwd.to_owned(),
                    found_path: session_cwd,
                },
            ]),
        ))
    }

    fn side_chat_row(&self, chat_id: &str) -> Option<mast_proto::Chat> {
        self.workspace()
            .and_then(|ws| ws.chat(chat_id).ok().flatten())
            .filter(|chat| chat.is_side_chat())
    }

    /// A side chat's first run, which has no session of its own yet: fork
    /// the main chat's native session when the harness can, else prepend the
    /// main chat's recent transcript to the prompt (the doc keeps the
    /// question alone).
    fn prepare_side_chat_start(&self, chat_id: &str, harness: &dyn Harness, request: &mut RunRequest) {
        request.fork_from = None;
        let Some(main_id) = self
            .workspace()
            .and_then(|ws| ws.chat(chat_id).ok().flatten())
            .and_then(|chat| chat.side_of)
        else {
            return;
        };
        if self.stored_harness_session(chat_id).is_some_and(|(id, _)| !id.is_empty()) {
            return;
        }
        let same_harness = self
            .workspace()
            .and_then(|ws| ws.chat(&main_id).ok().flatten())
            .and_then(|main| main.config)
            .is_none_or(|config| config.harness == harness.id());
        // A main chat mid-turn (or waiting on a question) can end its native
        // session on a tool call with no result yet; seed instead.
        let main_busy = lock(&self.statuses).get(&main_id).is_some_and(is_active);
        let fork_failed = lock(&self.side_fork_failed).contains(chat_id);
        if harness.supports_session_fork()
            && same_harness
            && !main_busy
            && !fork_failed
            && let Some((session_id, cwd)) = self.stored_harness_session(&main_id)
            && !session_id.is_empty()
            && (cwd.is_empty() || cwd == request.cwd)
        {
            request.fork_from = Some(session_id);
            return;
        }
        let entries = self
            .doc_host()
            .and_then(|host| host.open(&main_id).ok())
            .and_then(|handle| handle.doc().read_entries().ok())
            .unwrap_or_default();
        let transcript = mast_doc::side_chat::transcript_tail(&entries);
        request.prompt = mast_proto::side_chat::context_seed(&transcript, &request.prompt);
    }

    /// The chat's stored native session `(id, cwd)` from the same sources
    /// as [`Self::resume_for`] (memory, chat row, journal), without the cwd
    /// gate.
    fn stored_harness_session(&self, chat_id: &str) -> Option<(String, String)> {
        if let Some(known) = lock(&self.harness_sessions).get(chat_id).cloned() {
            return Some((known.session_id, known.cwd));
        }
        if let Some(ws) = self.workspace()
            && let Some((session_id, session_cwd)) = ws.chat_harness_session(chat_id)
        {
            return Some((session_id, session_cwd.unwrap_or_default()));
        }
        let (session_id, session_cwd) = self.journal_harness_session(chat_id)?;
        self.remember_harness_session(chat_id, &session_id, &session_cwd);
        Some((session_id, session_cwd))
    }

    /// The last harness session id named anywhere in the chat's journal, with
    /// the cwd of the `SessionStarted` that governs it. `Done.session_id`
    /// inherits the cwd of the most recent `SessionStarted` (same run).
    fn journal_harness_session(&self, chat_id: &str) -> Option<(String, String)> {
        match harness_session_in_journal(&self.journal, chat_id) {
            Ok(found) => found,
            Err(err) => {
                tracing::warn!(chat = %chat_id, error = %err, "journal scan for harness session failed");
                None
            }
        }
    }

    /// An Execution Session started: record what its native session received
    /// (journal sidecar) and report it to the registry (`m0-contract.md` 5.6).
    /// Chats that never had Work Outline instructions are left alone.
    fn note_execution_session(
        &self,
        chat_id: &str,
        run_id: &str,
        harness: HarnessId,
        native_session_id: &str,
        cwd: &str,
        pin: Option<&InstructionRevisionPin>,
    ) {
        let registry = self.doc_host().and_then(|host| host.instruction_registry());
        let relevant = pin.is_some()
            || self.journal.instruction_sidecar(chat_id).is_some()
            || registry
                .as_ref()
                .is_some_and(|r| r.selected_instruction_revision(chat_id).is_some());
        if !relevant {
            return;
        }
        if let Err(err) =
            self.journal
                .note_instruction_session(chat_id, native_session_id, cwd, pin)
        {
            tracing::warn!(chat = %chat_id, error = %err, "instruction sidecar write failed");
        }
        if let Some(registry) = registry {
            registry.report_execution_session(
                chat_id,
                ExecutionSessionReport {
                    id: run_id.to_string(),
                    native_resume_id: Some(native_session_id.to_string()),
                    harness,
                    execution_root: cwd.to_string(),
                    revision_id: pin.map(|p| p.revision_id.clone()),
                    revision_hash: pin.map(|p| p.revision_hash.clone()),
                },
            );
        }
    }

    /// Drop a Turn's context-reset confirmation (memory and sidecar) once
    /// its session started.
    fn spend_context_reset(&self, chat_id: &str, message_id: &str) {
        let was_confirmed = lock(&self.context_reset_confirmed).remove(message_id);
        if (was_confirmed || self.journal.instruction_sidecar(chat_id).is_some())
            && let Err(err) = self
                .journal
                .clear_instruction_turn_reset_confirmation(chat_id, message_id)
        {
            tracing::warn!(chat = %chat_id, error = %err, "instruction sidecar write failed");
        }
    }

    /// Fail once after reserving mailbox capacity and before sending the prompt.
    fn fail_if_injected(&self, chat_id: &str) -> Result<(), EngineError> {
        if lock(&self.fail_next_user_write).remove(chat_id) {
            return Err(EngineError::Other("injected user-message write failure".into()));
        }
        Ok(())
    }

    /// The final fallible step before a queued prompt moves to a run or
    /// mailbox. The transition fence stays held through acceptance, so the
    /// queue caller restores the row only when it still owns the message.
    fn admit_recovered_steer(&self, chat_id: &str, doc: &SessionDoc, id: &str) -> Result<(), EngineError> {
        if !doc.is_recovered_steer(id) {
            return Ok(());
        }
        if self.agent_tokens.manager_status().test_hook("recovered_steer_admission", chat_id) {
            return Err(EngineError::Other("injected recovered steer ownership transfer failure".into()));
        }
        doc.finish_recovered_steer_dispatch(id)?;
        Ok(())
    }

    fn queue_owns_user_message(&self, chat_id: &str, doc: &SessionDoc, id: &str) -> bool {
        // Read retained ownership first, then the doc. The owner is retired
        // only after the batch has moved to durable review-gated rows.
        lock(&self.queued_steer_recovery).get(chat_id)
            .is_some_and(|rows| rows.iter().any(|row| row.item.id == id))
            || doc.has_queued_id(id)
            || doc.is_recovered_steer(id)
            || doc.was_discarded_steer(id)
    }

    fn park_run(&self, chat_id: &str, run_id: &str, completed_turn: Option<String>) -> bool {
        self.agent_tokens.manager_status().test_hook("before_park_fence", chat_id);
        let transition = self.transition(chat_id);
        let (closed, no_pending) = {
            let _fence = lock(&transition);
            let pending = {
                let runs = lock(&self.runs);
                let Some(run) = runs.get(chat_id).filter(|run| run.run_id == run_id) else {
                    return false;
                };
                !run.routed_steers.is_empty()
            };
            if pending {
                // The next turn already owns Working. The old turn still
                // closes its reminder, even though the UI never goes Idle.
                (self.update_status_at_boundary(chat_id, SessionStatus::Working, false, None, true), false)
            } else {
                (self.update_status(chat_id, SessionStatus::Idle, false, completed_turn), true)
            }
        };
        self.publish_transition(chat_id, closed);
        self.agent_tokens.manager_status().test_hook("after_park_fence", chat_id);
        no_pending
    }

    fn confirm_steer(&self, chat_id: &str, run_id: &str) -> Option<String> {
        let transition = self.transition(chat_id);
        let fence = lock(&transition);
        let confirmed = {
            let mut runs = lock(&self.runs);
            let run = runs.get_mut(chat_id).filter(|run| run.run_id == run_id)?;
            run.routed_steers.pop_front()
        };
        let message_id = confirmed.as_ref().map(|steer| steer.item.id.clone());
        if let Some(steer) = confirmed {
            self.agent_tokens.manager_status().reminder_confirmed(chat_id, &steer.item.id);
        }
        self.update_status(chat_id, SessionStatus::Working, true, None);
        drop(fence);
        self.mirror_status(chat_id);
        message_id
    }

    /// Hand off accepted queue rows before the matching live handle disappears.
    /// There is no async work under the fence. The queue host owns retries.
    fn retire_run(
        &self, chat_id: &str, run_id: &str,
        settled: Option<(SessionStatus, Option<String>)>,
    ) -> Option<bool> {
        let transition = self.transition(chat_id);
        let fence = lock(&transition);
        let pending = {
            let mut runs = lock(&self.runs);
            let run = runs.get_mut(chat_id).filter(|run| run.run_id == run_id)?;
            std::mem::take(&mut run.routed_steers)
        };
        let had_pending = !pending.is_empty();
        if had_pending {
            lock(&self.queued_steer_recovery)
                .entry(chat_id.to_owned())
                .or_default()
                .extend(pending);
        }
        let closed = settled.map(|(status, completed)| {
            self.update_status(chat_id, status, false, completed.filter(|_| !had_pending))
        });
        // The run is gone: a request still pending can never be answered.
        let run = lock(&self.runs).remove(chat_id).expect("validated run under transition fence");
        let pending: Vec<_> = lock(&run.pending_inputs).drain().collect();
        for (request_id, (questions, tx)) in pending {
            lock(&self.friction_approvals).remove(&request_id);
            self.cancel_ledger_request(chat_id, &request_id, questions.len());
            let _ = tx.send(Vec::new());
        }
        drop(fence);
        if let Some(closed) = closed {
            self.publish_transition(chat_id, closed);
        }
        Some(!had_pending)
    }

    fn is_retired_run(&self, chat_id: &str, run_id: &str) -> bool {
        let transition = self.transition(chat_id);
        let latest = lock(&transition);
        latest.as_deref() == Some(run_id) && !lock(&self.runs).contains_key(chat_id)
    }

    fn fail_retired_run(&self, chat_id: &str, run_id: &str) {
        let transition = self.transition(chat_id);
        let latest = lock(&transition);
        if latest.as_deref() != Some(run_id) || lock(&self.runs).contains_key(chat_id) {
            return;
        }
        let closed = self.update_status(chat_id, SessionStatus::Errored, false, None);
        drop(latest);
        self.publish_transition(chat_id, closed);
    }

}

// ── run task ────────────────────────────────────────────────────────────────

/// A turn is in flight: streaming, or parked on a question it is still owed an
/// answer to. Notably NOT a persistent session that has parked between turns —
/// that holds a warm child with nothing outstanding.
/// The profile role of a child chat: its standing role, a peer Lead, its
/// recorded launch role, or the role of its task.
fn child_role(
    workspace: &crate::workspace_host::WorkspaceHost,
    chat_id: &str,
    space_id: Option<&str>,
) -> mast_proto::context_profile::ProfileRole {
    use mast_proto::{StandingRoleKind, TaskRole, context_profile::ProfileRole};

    if let Some(standing) = workspace.standing_role_of_chat(chat_id) {
        match standing.role {
            StandingRoleKind::Manager => ProfileRole::Manager,
            StandingRoleKind::Lead => ProfileRole::Lead,
            StandingRoleKind::Coordinator => ProfileRole::Coordinator,
            StandingRoleKind::Assistant => ProfileRole::Interactive,
            StandingRoleKind::SpaceManager => ProfileRole::Manager,
            StandingRoleKind::Reviewer => ProfileRole::Reviewer,
            StandingRoleKind::Verifier => ProfileRole::Verifier,
        }
    } else if workspace.peer_lead_item(chat_id).is_some() {
        ProfileRole::Lead
    } else if let Some(role) = workspace.chat_launch_role(chat_id).as_deref().and_then(ProfileRole::parse) {
        role
    } else {
        match space_id
            .and_then(|space_id| workspace.chat_task_spec(chat_id, space_id))
            .map(|spec| spec.task_class.role)
        {
            Some(TaskRole::Reviewer) => ProfileRole::Reviewer,
            Some(TaskRole::SpecAuditor) => ProfileRole::Verifier,
            Some(TaskRole::LeadIntegrator | TaskRole::ArchitectPlanner) => ProfileRole::Coordinator,
            _ => ProfileRole::Worker,
        }
    }
}

fn is_active(session: &Session) -> bool {
    matches!(
        session.status,
        SessionStatus::Working | SessionStatus::AwaitingInput
    )
}

// ── subagent docs ───────────────────────────────────────────────────────────

/// The per-subagent doc id: `{chatId}--sub--{suffix}`. Constrained by the
/// edge's `ID_RE` (`^[A-Za-z0-9_-]{1,128}$` — the same id names the ChatRoom
/// `chat2/{id}/ws` and the frozen blob `blob/{chatId}/{id}`): a clean, short
/// tool-use id rides verbatim; anything unclean or over budget hashes.
pub(crate) fn subagent_doc_id(chat_id: &str, tool_use_id: &str) -> String {
    let clean = tool_use_id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    let budget = 128usize.saturating_sub(chat_id.len() + "--sub--".len());
    if clean && !tool_use_id.is_empty() && tool_use_id.len() <= budget {
        return format!("{chat_id}--sub--{tool_use_id}");
    }
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(tool_use_id.as_bytes());
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    format!("{chat_id}--sub--{hex}")
}

/// A live subagent transcript sink: its own doc (opened by id — the room
/// `chat2/{docId}/ws` dials automatically, so viewers sync it like a chat),
/// one streaming assistant entry folded from the tagged events. The held
/// doc Arc pins the doc warm for the LRU while the subagent runs.
struct SubagentSink {
    doc_id: String,
    doc: Arc<SessionDoc>,
    entry_id: String,
    started_at: i64,
    entry_index: Option<usize>,
    written: Vec<MessagePart>,
    folded: Vec<MessagePart>,
    dirty: bool,
}

impl SubagentSink {
    fn flush(&mut self, device_id: &str) {
        if !self.dirty || self.folded.is_empty() {
            return;
        }
        let rendered = render_parts(&self.folded);
        let result = match self.entry_index {
            Some(ix) => {
                let mut w = SegmentWriter::resume(&self.doc, ix, std::mem::take(&mut self.written));
                let r = w.sync(&rendered);
                let (ix, written) = w.into_state();
                self.entry_index = Some(ix);
                self.written = written;
                r
            }
            None => {
                match SegmentWriter::begin(&self.doc, &self.entry_id, device_id, self.started_at) {
                    Ok(mut w) => {
                        let r = w.sync(&rendered);
                        let (ix, written) = w.into_state();
                        self.entry_index = Some(ix);
                        self.written = written;
                        r
                    }
                    Err(e) => Err(e),
                }
            }
        };
        if let Err(err) = result {
            // Fail soft: a broken subagent doc degrades to chip-only, never
            // errors the chat.
            tracing::warn!(doc = %self.doc_id, error = %err, "subagent sink flush failed");
        }
        self.dirty = false;
    }

    /// A parent→subagent steer ([`AgentEvent::UserMessage`], tagged): close
    /// the open assistant segment (it reads Complete above the steer), write
    /// the steer as its own USER entry, and reset so the next tagged delta
    /// opens a fresh assistant entry below it — the subagent transcript then
    /// reads like any steered chat.
    fn push_user(&mut self, device_id: &str, text: &str) {
        let rendered = render_parts(&self.folded);
        let closed = match self.entry_index.take() {
            Some(ix) => SegmentWriter::resume(&self.doc, ix, std::mem::take(&mut self.written))
                .finish(&rendered, MessageStatus::Complete),
            None if !self.folded.is_empty() => {
                match SegmentWriter::begin(&self.doc, &self.entry_id, device_id, self.started_at) {
                    Ok(w) => w.finish(&rendered, MessageStatus::Complete),
                    Err(e) => Err(e),
                }
            }
            None => Ok(()),
        };
        if let Err(err) = closed {
            tracing::warn!(doc = %self.doc_id, error = %err, "subagent segment close failed");
        }
        let entry = SessionMessageEntry {
            id: new_id(),
            role: MessageRole::User,
            parts: vec![MessagePart::Text {
                id: "t0".into(),
                text: text.to_owned(),
            }],
            created_at: now_ms(),
            device_id: device_id.to_owned(),
            status: Some(MessageStatus::Complete),
            continuation_of: None,
        };
        if let Err(err) = self.doc.push_message(&entry) {
            tracing::warn!(doc = %self.doc_id, error = %err, "subagent steer write failed");
        }
        self.entry_id = new_id();
        self.started_at = now_ms();
        self.written = Vec::new();
        self.folded = Vec::new();
        self.dirty = false;
    }

    /// Final flush + entry finalize; returns the transcript JSON for the
    /// frozen blob (entries as the client renders them).
    fn finish(mut self, device_id: &str, status: MessageStatus) -> Option<String> {
        let rendered = render_parts(&self.folded);
        let finished = match self.entry_index {
            Some(ix) => SegmentWriter::resume(&self.doc, ix, std::mem::take(&mut self.written))
                .finish(&rendered, status),
            None if !self.folded.is_empty() => {
                match SegmentWriter::begin(&self.doc, &self.entry_id, device_id, self.started_at) {
                    Ok(w) => w.finish(&rendered, status),
                    Err(e) => Err(e),
                }
            }
            None => Ok(()),
        };
        if let Err(err) = finished {
            tracing::warn!(doc = %self.doc_id, error = %err, "subagent sink finish failed");
        }
        let entries = mast_doc::join_continuation_entries(self.doc.read_entries().ok()?);
        serde_json::to_string(&entries).ok()
    }
}

/// The parent-chip refresh a tagged event implies, for the in-place (parked)
/// path — LIFECYCLE ONLY, mirroring the fold (live tails were rejected:
/// per-delta chip rewrites grew the parent doc for the whole run).
fn subagent_chip_update(event: &AgentEvent) -> Option<&'static str> {
    match event {
        AgentEvent::Done { status, .. } => Some(match status {
            DoneStatus::Errored => "failed",
            _ => "done",
        }),
        _ => Some("running"),
    }
}

/// Apply the render-parts privacy policy: strip heavy/sensitive tool inputs before doc
/// entry. Full inputs live only in the local run journal.
fn render_parts(parts: &[MessagePart]) -> Vec<MessagePart> {
    parts
        .iter()
        .map(|part| match part {
            MessagePart::Tool {
                id,
                call,
                is_error,
                resolved,
                output,
                diff,
                output_ref,
                output_bytes,
                diff_ref,
                diff_stats,
                subagent_ref,
                subagent_status,
                subagent_tail,
            } => MessagePart::Tool {
                id: id.clone(),
                call: sanitize_tool_call(call),
                is_error: *is_error,
                resolved: *resolved,
                // Output summaries, diff stats, and sidecar refs are
                // deliberately kept: unlike raw tool inputs they are the
                // transcript's record of what happened, and the strip already
                // bounded them (docs/chat2-sync.md A1).
                output: output.clone(),
                diff: diff.clone(),
                output_ref: output_ref.clone(),
                output_bytes: *output_bytes,
                diff_ref: diff_ref.clone(),
                diff_stats: diff_stats.clone(),
                subagent_ref: subagent_ref.clone(),
                subagent_status: *subagent_status,
                subagent_tail: subagent_tail.clone(),
            },
            other => other.clone(),
        })
        .collect()
}

struct CompletedJournalTail {
    assistant_message_id: String,
    parts: Vec<MessagePart>,
}

/// [`Inner::journal_harness_session`]'s search, newest first. A
/// `SessionStarted` carrying an id wins on its own (its cwd is its own); a
/// `Done` carrying one waits for the nearest earlier `SessionStarted` (any,
/// even without an id) for its cwd.
fn harness_session_in_journal(
    journal: &RunJournal,
    chat_id: &str,
) -> Result<Option<(String, String)>, crate::run_journal::JournalError> {
    let mut waiting: Option<String> = None;
    let found = journal.find_rev(chat_id, |_, event| match event {
        AgentEvent::SessionStarted {
            session_id, cwd, ..
        } => match waiting.take() {
            Some(done_session) => Some((done_session, cwd)),
            None if !session_id.is_empty() => Some((session_id, cwd)),
            None => None,
        },
        AgentEvent::Done {
            session_id: Some(session_id),
            ..
        } if waiting.is_none() && !session_id.is_empty() => {
            waiting = Some(session_id);
            None
        }
        _ => None,
    })?;
    Ok(found.or_else(|| waiting.map(|session| (session, String::new()))))
}

/// Rebuild the journal's final completed top-level assistant segment. Provider
/// completion ids are stable across transcript import and make the repair
/// idempotent even though older live writers used an engine-minted doc id.
fn completed_journal_tail(events: &[(u64, AgentEvent)]) -> Option<CompletedJournalTail> {
    if !matches!(
        events.last(),
        Some((
            _,
            AgentEvent::Done {
                status: DoneStatus::Completed,
                ..
            }
        ))
    ) {
        return None;
    }
    let after_previous_done = events[..events.len() - 1]
        .iter()
        .rposition(|(_, event)| matches!(event, AgentEvent::Done { .. }))
        .map_or(0, |index| index + 1);
    let turn = &events[after_previous_done..];
    // A persistent harness can emit several turns without another
    // SessionStarted; the latest Steered is authoritative. Otherwise use the
    // first SessionStarted in this run (later re-emissions are not boundaries
    // once content has folded).
    let boundary = turn
        .iter()
        .rposition(|(_, event)| matches!(event, AgentEvent::Steered { .. }))
        .or_else(|| {
            turn.iter()
                .position(|(_, event)| matches!(event, AgentEvent::SessionStarted { .. }))
        })?;
    let mut parts = Vec::new();
    let mut fallback_id = None;
    let mut completed_id = None;
    for (_, event) in &turn[boundary..] {
        match event {
            AgentEvent::SessionStarted {
                assistant_message_id,
                ..
            } => fallback_id = Some(assistant_message_id.clone()),
            AgentEvent::Steered {
                assistant_message_id,
                next_assistant_message_id,
            } => {
                fallback_id = next_assistant_message_id
                    .clone()
                    .or_else(|| assistant_message_id.clone())
            }
            AgentEvent::AssistantMessageCompleted {
                assistant_message_id,
            } => completed_id = Some(assistant_message_id.clone()),
            _ => {}
        }
        let skip_fold = matches!(event, AgentEvent::SessionStarted { .. }) && !parts.is_empty();
        if !skip_fold {
            fold_event_into_parts(&mut parts, event);
        }
    }
    for part in &mut parts {
        if let MessagePart::Input { resolved, .. } = part {
            *resolved = true;
        }
    }
    if parts.is_empty() {
        return None;
    }
    let assistant_message_id = completed_id.or(fallback_id).filter(|id| !id.is_empty())?;
    Some(CompletedJournalTail {
        assistant_message_id,
        parts,
    })
}

/// The persisted assistant text of a folded segment (workspace preview source).
fn folded_text(parts: &[MessagePart]) -> String {
    parts
        .iter()
        .filter_map(|part| match part {
            MessagePart::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn sync_segment<'a>(
    doc: &'a SessionDoc,
    writer: &mut Option<SegmentWriter<'a>>,
    entry_id: &str,
    device_id: &str,
    started_at: i64,
    folded: &[MessagePart],
) -> Result<(), DocError> {
    if folded.is_empty() {
        return Ok(());
    }
    let rendered = render_parts(folded);
    if writer.is_none() {
        *writer = Some(SegmentWriter::begin(doc, entry_id, device_id, started_at)?);
    }
    if let Some(w) = writer.as_mut() {
        w.sync(&rendered)?;
    }
    Ok(())
}

fn finish_segment<'a>(
    doc: &'a SessionDoc,
    writer: Option<SegmentWriter<'a>>,
    entry_id: &str,
    device_id: &str,
    started_at: i64,
    folded: &[MessagePart],
    status: MessageStatus,
) -> Result<(), DocError> {
    let rendered = render_parts(folded);
    match writer {
        Some(w) => w.finish(&rendered, status),
        None if !folded.is_empty() => {
            SegmentWriter::begin(doc, entry_id, device_id, started_at)?.finish(&rendered, status)
        }
        None => Ok(()),
    }
}

/// Resolve the portable project-less marker and legacy persisted HOME values
/// to a Mast-owned per-chat directory. Explicit `~/some/path` values retain
/// their conventional HOME expansion.
fn resolve_run_cwd(journal: &RunJournal, chat_id: &str, cwd: &str) -> Result<String, EngineError> {
    if matches!(cwd, "~" | "~/") {
        return Ok(journal
            .projectless_cwd(chat_id)?
            .to_string_lossy()
            .into_owned());
    }
    if let Some(rest) = cwd.strip_prefix('~').filter(|rest| rest.starts_with('/')) {
        return Ok(crate::repos::home_dir()
            .join(&rest[1..])
            .to_string_lossy()
            .into_owned());
    }
    if is_home_cwd(std::path::Path::new(cwd)) {
        return Ok(journal
            .projectless_cwd(chat_id)?
            .to_string_lossy()
            .into_owned());
    }
    Ok(cwd.to_string())
}

/// Old database rows contain the expanded HOME path. Also catch equivalent
/// spellings and symlink aliases without treating a real child project as
/// project-less.
fn is_home_cwd(path: &std::path::Path) -> bool {
    let home = crate::repos::home_dir();
    if path == home {
        return true;
    }
    let Ok(path) = std::fs::canonicalize(path) else {
        return false;
    };
    let home = std::fs::canonicalize(&home).unwrap_or(home);
    path == home
}

/// Resume bookkeeping for one run task: which user entry the run answers (so
/// the startup-crash retry re-dispatches idempotently against the same doc
/// entry), whether `dispatch` injected the resume id itself (only
/// engine-injected resumes retry — a caller-specified resume fails loudly),
/// and whether this run already IS the retry (one attempt only).
struct RunResumeState {
    user_message_id: String,
    /// What started this run's first turn, from the prompt before notices.
    trigger: String,
    resume_injected: bool,
    startup_retry: bool,
    user_retry: bool,
    quota_start: Option<PendingTurnAdmission>,
}

struct PendingTurnAdmission {
    gate: TurnGate,
    command_id: Option<String>,
    /// The managed login the run resolved to; `None` is the Default login.
    account_id: Option<String>,
    queued: bool,
    queued_prompt: Option<String>,
    /// An attempt already claimed for this message on the routed path (see
    /// `carried_claim` in `send`): the start goes out on it without a claim.
    claimed_attempt: Option<String>,
    result: oneshot::Sender<Result<(), EngineError>>,
}

fn session_resume_rejected(message: &str) -> bool {
    let message = message.to_lowercase();
    ["no conversation found", "session not found", "session does not exist", "invalid session id", "thread not found"]
        .iter().any(|marker| message.contains(marker))
}

/// Cursor's SDK reports a resume of an agent it no longer has as
/// `Agent <id> not found` (the shim prefixes "cursor agent failed to start:").
/// Only the id this run tried to resume counts, so another "agent … not found"
/// text (a missing binary, a subagent) never discards a conversation.
fn cursor_agent_missing(message: &str, resumed: Option<&str>) -> bool {
    resumed.filter(|id| !id.is_empty()).is_some_and(|id| {
        message
            .to_lowercase()
            .contains(&format!("agent {} not found", id.to_lowercase()))
    })
}

/// Whether `message` is `harness`'s explicit refusal to resume the saved
/// session `resumed`.
fn resume_rejected_by(harness: HarnessId, message: &str, resumed: Option<&str>) -> bool {
    session_resume_rejected(message)
        || (harness == HarnessId::Cursor && cursor_agent_missing(message, resumed))
}

/// A resume the harness reports as gone for good starts a fresh session on the
/// same user message without waiting for a manual retry: for Cursor the engine
/// replays every earlier user message into it (`cursor_unstarted_history`), so
/// the message is not lost and a retry click would add nothing. The chat says so.
fn resume_rejection_retries_automatically(
    harness: HarnessId,
    message: &str,
    resumed: Option<&str>,
) -> bool {
    harness == HarnessId::Cursor && cursor_agent_missing(message, resumed)
}

/// What the chat shows when Cursor's agent was replaced.
const CURSOR_AGENT_RESET_NOTICE: &str = "[Mast system message: Cursor no longer has this chat's agent, so Mast started a new Cursor agent for this message and replayed your earlier messages to it. The old agent's replies and tool results were not carried over.]";

/// Retry a rejected resume in a fresh session on the same user message. With
/// `notify`, the chat first gets a notice that the agent was replaced (once per
/// user message). A retry that cannot be dispatched ends the turn with
/// `original_error` in the transcript, so a failed turn is never blank.
#[allow(clippy::too_many_arguments)]
fn spawn_fresh_retry(
    inner: &Arc<Inner>,
    doc: &Arc<SessionDoc>,
    device_id: &str,
    chat_id: &str,
    run_id: &str,
    harness_id: HarnessId,
    retry: RunRequest,
    user_message_id: &str,
    original_error: String,
    notify: bool,
) {
    inner.retire_run(chat_id, run_id, None);
    if notify {
        tracing::info!(chat = %chat_id, run = %run_id, "Cursor no longer has the resumed agent; starting a fresh one");
        let id = mast_proto::derive_id(user_message_id, "cursor-agent-reset");
        let written = doc.read_entries().and_then(|entries| {
            if entries.iter().any(|entry| entry.id == id) {
                return Ok(());
            }
            doc.push_message(&SessionMessageEntry {
                id,
                role: MessageRole::System,
                parts: vec![MessagePart::Text { id: "t0".into(), text: CURSOR_AGENT_RESET_NOTICE.to_owned() }],
                created_at: now_ms(),
                device_id: device_id.to_owned(),
                status: Some(MessageStatus::Complete),
                continuation_of: None,
            })
        });
        if let Err(error) = written {
            tracing::warn!(chat = %chat_id, %error, "could not write the agent reset notice");
        }
    }
    let engine = SessionsEngine { inner: inner.clone() };
    let (doc, device_id) = (doc.clone(), device_id.to_owned());
    let (chat, run, message_id) = (chat_id.to_owned(), run_id.to_owned(), user_message_id.to_owned());
    tokio::spawn(async move {
        if let Err(err) = engine.retry_after_run(&chat, &run, harness_id, retry, message_id, true).await {
            tracing::error!(chat = %chat, error = %err, "fresh retry dispatch failed");
            if !original_error.is_empty() {
                let part = MessagePart::Error { id: new_id(), message: original_error.clone() };
                if let Err(error) = finish_segment(&doc, None, &new_id(), &device_id, now_ms(), &[part], MessageStatus::Complete) {
                    tracing::warn!(chat = %chat, %error, "could not persist the failed retry's error");
                }
                engine.inner.publish(&chat, &AgentEvent::Error { code: None, resets_at: None, message: original_error.clone() });
                engine.inner.publish(&chat, &AgentEvent::Done { status: DoneStatus::Errored, result: None, error: Some(original_error), session_id: None });
            }
            engine.inner.fail_retired_run(&chat, &run);
        }
    });
}

fn cursor_unstarted_history(
    doc: &SessionDoc,
    current_id: &str,
    prompt: &str,
    has_session: bool,
    retained: Option<&[QueuedSteer]>,
) -> Result<String, DocError> {
    let retained = retained.unwrap_or_default();
    let entries = doc.read_entries()?;
    let preceding: Vec<_> = entries
        .iter()
        .take_while(|entry| entry.id != current_id)
        .collect();
    // With an existing session, only bridge the tail whose assistant never
    // produced content. A process can die before writing its SDK-side receipt,
    // even though an older session ID still exists.
    let after = if has_session {
        preceding
            .iter()
            .rposition(|entry| {
                entry.role == MessageRole::Assistant
                    && entry.parts.iter().any(|part| match part {
                        MessagePart::Text { text, .. } | MessagePart::Reasoning { text, .. } => {
                            !text.is_empty()
                        }
                        MessagePart::Tool { .. } | MessagePart::Input { .. } => true,
                        _ => false,
                    })
            })
            .map_or(0, |i| i + 1)
    } else {
        0
    };
    let previous: Vec<String> = preceding
        .iter()
        .skip(after)
        .filter(|entry| entry.role == MessageRole::User
            && !retained.iter().any(|row| row.item.id == entry.id)
            && !doc.has_queued_id(&entry.id)
            && !doc.is_recovered_steer(&entry.id))
        .map(|entry| {
            entry
                .parts
                .iter()
                .filter_map(|part| match part {
                    MessagePart::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .filter(|text| !text.is_empty())
        .collect();
    if previous.is_empty() {
        return Ok(prompt.to_owned());
    }
    Ok(format!(
        "The preceding user messages may not have reached a Cursor checkpoint before startup stopped. Retain this JSON as conversation history; do not rerun prior tools or side effects. Respond to the current message.\n{}",
        serde_json::json!({"previousUserMessages": previous, "currentUserMessage": prompt})
    ))
}

/// A dropped or unwinding driver must transfer accepted queue rows too.
/// The run ID makes dropping this after an explicit exit a no-op.
struct RunRetirement {
    inner: Arc<Inner>,
    chat_id: String,
    run_id: String,
}

/// Keeps the scheduler from mistaking the short observation-to-commit window
/// for a lost outcome. Drop exposes an unknown outcome after driver failure.
struct OutcomeFinalization {
    inner: Arc<Inner>,
    chat_id: String,
    message_ids: Vec<String>,
}

impl OutcomeFinalization {
    fn track(&mut self, ids: &[String]) {
        let mut active = lock(&self.inner.outcome_finalizing);
        for id in ids {
            active.insert((self.chat_id.clone(), id.clone()));
            if !self.message_ids.contains(id) { self.message_ids.push(id.clone()); }
        }
    }
    fn clear(&mut self) {
        let mut active = lock(&self.inner.outcome_finalizing);
        for id in self.message_ids.drain(..) {
            active.remove(&(self.chat_id.clone(), id));
        }
    }
}

impl Drop for OutcomeFinalization {
    fn drop(&mut self) { self.clear(); }
}

impl Drop for RunRetirement {
    fn drop(&mut self) {
        self.inner.retire_run(&self.chat_id, &self.run_id, Some((SessionStatus::Errored, None)));
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive_run(
    inner: Arc<Inner>,
    chat_id: String,
    run_id: String,
    harness: Arc<dyn Harness>,
    mut request: RunRequest,
    doc: Arc<SessionDoc>,
    controls: RunControls,
    mut engine_rx: mpsc::UnboundedReceiver<AgentEvent>,
    mut cancel_rx: watch::Receiver<bool>,
    mut resume_state: RunResumeState,
    agent_tools: Option<(AgentTokenLease, AgentToolsInjection)>,
    _retirement: RunRetirement,
) {
    // A warm harness can accept several user messages during a turn. Keep
    // their durable ids with the terminal event rather than attributing a
    // chat-wide Done to whichever scheduled run happens to inspect it.
    let mut turn_messages = vec![resume_state.user_message_id.clone()];
    let mut staged_observations: Vec<String> = Vec::new();
    let mut finalizing = OutcomeFinalization { inner: inner.clone(), chat_id: chat_id.clone(), message_ids: Vec::new() };
    // The token lives exactly as long as this Run's driver: dropping the
    // lease (any return path below) revokes it.
    let (agent_token, agent_tools) = match agent_tools {
        Some((lease, injection)) => (Some(lease), Some(injection)),
        None => (None, None),
    };
    let device_id = inner.device_id.clone();
    // The revision this Execution Session receives (reported on SessionStarted).
    let instruction_pin = request.instructions.as_ref().map(|d| d.envelope.pin());
    // Captured for post-run auto-titling (the request moves into the harness).
    let harness_id = harness.id();
    let user_prompt = request.prompt.clone();
    let run_cwd = request.cwd.clone();
    // Kept whole for the startup-crash retry (same user entry; dispatch
    // re-injects the stored resume id). Option so the retry branch (inside
    // the event loop) can take ownership.
    // The session this run asks the harness to resume: a rejection only counts
    // when it names this one.
    let resumed_session = request.resume.clone();
    let mut retry_request = Some(RunRequest {
        resume: None,
        ..request.clone()
    });
    // Startup can stop before the SDK saves user text, with no new session
    // ID or receipt. Bridge that unacknowledged tail from our transcript;
    // a fresh session needs all prior user text, not just the latest tail.
    let prepared = if harness_id == HarnessId::Cursor {
        let retained = lock(&inner.queued_steer_recovery).get(&chat_id).cloned();
        cursor_unstarted_history(
            &doc,
            &resume_state.user_message_id,
            &request.prompt,
            request.resume.is_some(),
            retained.as_deref(),
        )
        .map(|prompt| request.prompt = prompt)
        .map_err(|e| mast_harness::HarnessError::Protocol(e.to_string()))
    } else {
        Ok(())
    };
    // A named agent on a harness that cannot run one fails the run instead
    // of running it as a plain chat.
    let prepared = prepared.and_then(|()| {
        mast_harness::require_named_agent_support(harness_id, harness.capabilities(), &request)
    });
    let mut permit = None;
    let mut admission_result = None;
    if let Some(start) = resume_state.quota_start.take() {
        if prepared.is_ok() {
            let command_id = start.command_id.as_deref();
            let attempt_id = start.claimed_attempt.as_deref().unwrap_or_else(|| {
                command_id.unwrap_or_else(|| {
                    if start.queued { &resume_state.user_message_id } else { &run_id }
                })
            });
            let overridden = inner.quota_overridden(&chat_id);
            let carried = start.claimed_attempt.is_some() || inner.take_undelivered_claim(attempt_id);
            let admitted = if carried {
                Ok(None)
            } else {
                start.gate.claim_scoped(
                    SubmissionAttempt {
                        attempt_id,
                        operation_id: &resume_state.user_message_id,
                        chat_id: &chat_id,
                        command_id,
                        origin: request.origin,
                        job: inner.turn_kind(&chat_id),
                    },
                    harness_id,
                    request.model.as_deref(),
                    start.account_id.as_deref(),
                    None,
                    inner.token_usage.get().cloned(),
                    overridden,
                ).await
            };
            match admitted {
                Ok(admitted) => {
                    permit = admitted;
                    if !carried && crate::quota_probes::provider_untracked(harness_id) {
                        inner.note_provider_untracked(&chat_id, attempt_id, harness_id);
                    }
                }
                Err(error) => {
                    inner.retire_run(&chat_id, &run_id, None);
                    let _ = start.result.send(Err(error));
                    return;
                }
            }
            if *cancel_rx.borrow() {
                if let Some(permit) = permit.take() {
                    permit.release();
                }
                inner.discard_user_quota_warning(attempt_id);
                inner.retire_run(&chat_id, &run_id, None);
                let _ = start.result.send(Err(EngineError::Other("Turn cancelled before submission".into())));
                return;
            }
            if let Some(prompt) = start.queued_prompt.as_deref()
                && let Err(error) = inner.doc_host().ok_or_else(|| EngineError::Other("Chat store unavailable".into()))
                    .and_then(|host| host.open(&chat_id))
                    .and_then(|handle| handle.write_user_message(&resume_state.user_message_id, prompt, now_ms()).map_err(Into::into))
            {
                if let Some(permit) = permit.take() {
                    permit.release();
                }
                inner.discard_user_quota_warning(attempt_id);
                inner.retire_run(&chat_id, &run_id, None);
                let _ = start.result.send(Err(error));
                return;
            }
            if start.queued
                && let Err(error) = inner.admit_recovered_steer(&chat_id, &doc, &resume_state.user_message_id)
            {
                if let Some(permit) = permit {
                    permit.release();
                }
                inner.discard_user_quota_warning(attempt_id);
                inner.retire_run(&chat_id, &run_id, None);
                let _ = start.result.send(Err(error));
                return;
            }
            // Only a turn that is really going out says it was sent past a cap.
            inner.note_user_quota_warning(&chat_id, attempt_id);
        }
        {
            let transition = inner.transition(&chat_id);
            let _fence = lock(&transition);
            if let Some(run) = lock(&inner.runs).get_mut(&chat_id).filter(|run| run.run_id == run_id) {
                run.steerable = prepared.is_ok() && harness.supports_steering();
                run.quota_account = permit.as_ref().map(|permit| permit.account);
            }
            inner.agent_tokens.manager_status().reminder_confirmed(&chat_id, &resume_state.user_message_id);
            inner.update_status(&chat_id, SessionStatus::Working, true, None);
        }
        inner.mirror_status(&chat_id);
        admission_result = Some(start.result);
    }
    if let Some(usage) = inner.token_usage.get() {
        let origin = inner.workspace()
            .ok_or_else(|| EngineError::Other("usage origin workspace is unavailable".into()))
            .and_then(|ws| crate::token_usage::read_origin(&ws, &chat_id));
        let (activity, agent_type, parent) = crate::token_usage::classify_origin(&request, origin);
        usage.begin(&chat_id, &run_id, &request, activity);
        let chat=inner.workspace().and_then(|ws|ws.chat(&chat_id).ok().flatten());
        let created_at=chat.as_ref().map(|c|c.created_at.timestamp_millis());
        let space=chat.and_then(|c|c.space_id);
        let item=space.as_deref().and_then(|space|inner.workspace().and_then(|ws|ws.chat_assigned_work_item(&chat_id,space)));
        usage.set_context(&chat_id,space,item,Some(resume_state.user_message_id.clone()),created_at);
        usage.set_trigger(&chat_id, resume_state.trigger.clone(), false);
        usage.set_attribution(&chat_id, agent_type.into(), parent);
        if let Some(delivery) = &request.instructions
            && let Some(revision) = inner.workspace().and_then(|ws| ws.instruction_revision(&delivery.envelope.revision_id)) {
            for entry in revision.body.entries {
                usage.observe(&chat_id, &AgentEvent::UsageDiagnostic { diagnostic: mast_proto::token_usage::UsageDiagnostic {
                    id: entry.instruction_id.clone(), category: "instruction".into(), label: format!("{} / {}", entry.scope_title, entry.instruction_id), revision: Some(delivery.envelope.revision_hash.clone()), bytes: entry.text.len() as u64, stage: "submittedToHarness".into(), method: "bytesOnly".into(), ..Default::default()
                }});
            }
        }
    }
    let _usage_guard=inner.token_usage.get().map(|usage|usage.guard(&chat_id,&run_id));
    if let Some(result) = admission_result {
        if prepared.is_ok()
            && let Some(listener) = inner.turn_listener.get()
        {
            listener(&chat_id, &request.cwd);
        }
        let _ = result.send(Ok(()));
    }
    let started = match prepared {
        Ok(()) => match agent_tools {
            Some(tools) => harness.run_with_agent_tools(request, controls, tools).await,
            None => harness.run(request, controls).await,
        },
        Err(error) => Err(error),
    };
    let mut stream = match started {
        Ok(stream) => stream,
        Err(err) => {
            if matches!(err, mast_harness::HarnessError::NotInstalled(_) | mast_harness::HarnessError::Install(_) | mast_harness::HarnessError::Agent { .. } | mast_harness::HarnessError::Capability { .. } | mast_harness::HarnessError::Sandbox { .. } | mast_harness::HarnessError::Discovery(_) | mast_harness::HarnessError::Io(_))
                && let Some(permit) = permit.take()
            {
                permit.release();
            }
            let message = err.to_string();
            if resume_state.resume_injected
                && ((resume_state.user_retry && resume_rejected_by(harness_id, &message, resumed_session.as_deref()))
                    || resume_rejection_retries_automatically(harness_id, &message, resumed_session.as_deref()))
                && let Some(retry) = retry_request.take()
            {
                let notify = resume_rejection_retries_automatically(harness_id, &message, resumed_session.as_deref());
                spawn_fresh_retry(&inner, &doc, &device_id, &chat_id, &run_id, harness_id, retry,
                    &resume_state.user_message_id, message, notify);
                return;
            }
            let error = MessagePart::Error { id: new_id(), message: message.clone() };
            if let Err(error) = finish_segment(&doc, None, &new_id(), &device_id, now_ms(), &[error], MessageStatus::Complete) {
                tracing::warn!(chat = %chat_id, %error, "could not persist harness startup error");
            }
            inner.publish(
                &chat_id,
                &AgentEvent::Error {
                    code: None, resets_at: None, message: message.clone(),
                },
            );
            inner.publish(
                &chat_id,
                &AgentEvent::Done {
                    status: DoneStatus::Errored,
                    result: None,
                    error: Some(message),
                    session_id: None,
                },
            );
            inner.retire_run(&chat_id, &run_id, Some((SessionStatus::Errored, None)));
            return;
        }
    };

    let doc_ref: &SessionDoc = &doc;
    let mut folded: Vec<MessagePart> = Vec::new();
    // Every tool id this run has folded, across segment resets. Adapters
    // re-emit shape-bearing `tool_call_update`s (title/rawInput refreshes,
    // long-running completions) as full ToolCall events; once the fold has
    // reset at a steer/park boundary those ids are gone from `folded`, and
    // folding the echo would mint an orphan chip mid-text in the NEXT
    // segment — the mid-word transcript splits.
    let mut seen_tools: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Tool calls in the current turn, for the worker checkpoint nudge.
    let mut turn_calls = crate::call_nudge::TurnCallCount::default();
    let mut skill_read_tools: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Durable PR links (ticket 0xx): tool-call ids whose invocation looked
    // like a PR-creation command (`gh pr create` per `chat_links::
    // looks_like_pr_create`) — correlated against the matching `ToolResult`
    // so a PR URL found there stamps `created_in_chat` rather than the
    // weaker `mentioned`. Never pruned: a run's tool ids are unique and this
    // set is scoped to one run's lifetime anyway.
    let mut pr_create_tool_ids: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    // Tool calls whose output may earn a `mentioned` PR link (a `gh pr ...`
    // style command, not a file read; see `invocation_may_mention_pr`).
    let mut pr_mention_tool_ids: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let mut seen_images = std::collections::HashSet::new();
    for entry in doc_ref.read_entries().unwrap_or_default() {
        for part in entry.parts {
            if let MessagePart::Image { id, .. } = part {
                seen_images.insert(format!("{chat_id}\0{id}"));
                if let Some(tool_id) = id.strip_suffix(":image") {
                    seen_tools.insert(tool_id.to_owned());
                }
            }
        }
    }
    let mut prepared_events = std::collections::VecDeque::new();
    let mut entry_id = new_id();
    let mut segment_started = now_ms();
    let mut writer: Option<SegmentWriter<'_>> = None;
    let mut dirty = false;
    let mut flush_at = tokio::time::Instant::now();
    // Set when the engine interrupts the run: the harness gets this long to end its own
    // stream (its token was cancelled); past it, a terminal Done is synthesized.
    let mut interrupt_deadline: Option<tokio::time::Instant> = None;
    let mut interrupted = false;
    let mut saw_session_started = false;
    // Liveness heartbeat: this loop RUNNING is proof the harness stream is
    // open, so freshness must not depend on events arriving. Silent stretches
    // are normal and UNBOUNDED — a long tool call, redacted thinking, an
    // agent waiting on an external process, a question parked for an hour —
    // and each starved the UI's 45s staleness gate in turn (working strip /
    // AwaitingInput dot vanishing mid-run, both user-reported). No stall
    // timeout here by design (a first port was rejected — agents may
    // legitimately be quiet for >10min): a live child means Working, dying
    // paths each carry their own error, and engine death stops these ticks
    // so the gate still catches real crashes. touch_session throttles at 10s.
    let mut live_heartbeat = tokio::time::interval(std::time::Duration::from_secs(15));
    live_heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // PERSISTENT SESSION (zeron runsBySession): a completed turn on a
    // steerable harness parks here instead of ending the run — the child and
    // its steering mailbox stay warm, and the next user message (dispatch
    // routes into a live run) starts the next turn with zero respawn/resume
    // latency. `Some(when)` = idle since then; the 30-min reaper below ends
    // a session nobody comes back to (zeron SESSION_IDLE_MS).
    const SESSION_IDLE: std::time::Duration = std::time::Duration::from_secs(30 * 60);
    let mut idle_since: Option<tokio::time::Instant> = None;
    let steerable = harness.supports_steering();
    // TURN-QUIESCE WATCHDOG (2026-08-12 stuck-Working incident): a harness
    // that loses a turn's Done — the adapter never settles `session/prompt`
    // even though the agent finished — strands Working forever: the live
    // heartbeat above keeps the row fresh, and there is no per-turn timeout
    // by design. This is NOT that stall timeout: it never ends the run or
    // errors anything. When the stream has been silent past the window AND
    // the fold shows completed output with nothing in flight (no unresolved
    // tool, no open question), the turn parks exactly like a Done would —
    // segment finalized Complete, status Idle, child and mailbox warm. A
    // false trip (the agent was quietly waiting on something invisible)
    // costs a status dip: the parked-resume path below re-arms Working the
    // moment output flows again, and nothing is lost. `MAST_TURN_QUIESCE_MS`
    // overrides the window; 0 disables.
    // RETIRED for native drivers: a harness whose every turn shape ends with
    // a deterministic wire Done (claude/codex/cursor native) needs no
    // quiesce backstop — arming one only risks false parks on long silent
    // work. The env knob can configure a diagnostic window, but a prompt
    // with an authoritative completion signal must still await that signal.
    // ACP retains the watchdog only for unowned self-continued activity.
    let deterministic_turn_end = harness.deterministic_turn_end();
    let authoritative_prompt_end = harness.authoritative_prompt_end();
    let quiesce_after: Option<std::time::Duration> =
        match mast_proto::env::var("MAST_TURN_QUIESCE_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            Some(0) => None,
            Some(ms) => Some(std::time::Duration::from_millis(ms)),
            None if deterministic_turn_end => None,
            None => Some(std::time::Duration::from_secs(120)),
        };
    let mut last_stream_activity = tokio::time::Instant::now();
    // SELF-CONTINUED turns get a much SHORTER quiesce window. A turn the
    // agent starts on its own (background-task wake) can never receive a
    // harness Done: the adapter has no `session/prompt` outstanding to
    // settle — verified in claude-agent-acp's autonomous-result lane, which
    // consumes the SDK's turn-end without emitting anything; codex shows
    // the same shape. The watchdog is that turn shape's ONLY settle path,
    // so the default 120s window read as 2min of stuck-Working after every
    // background notification (user report 2026-08-13). The in-flight
    // fold gate below still protects running tools; reasoning heartbeats
    // push the window during real thinking. `MAST_SELF_TURN_QUIESCE_MS`
    // overrides; 0 falls back to the normal window. An explicit
    // `MAST_TURN_QUIESCE_MS=0` still disables the watchdog entirely.
    let self_quiesce_after: Option<std::time::Duration> =
        match mast_proto::env::var("MAST_SELF_TURN_QUIESCE_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            Some(0) => None,
            Some(ms) => Some(std::time::Duration::from_millis(ms)),
            None => Some(std::time::Duration::from_secs(20)),
        };
    let mut self_continued_turn = false;
    // Spawn chips that have SETTLED (tagged Done seen). Content events for a
    // settled chip with no live sink are dropped — a straggler frame after
    // the freeze must not mint a new doc entry or wedge the transcript back
    // into Streaming. Only a steer (UserMessage) legitimately REOPENS a
    // settled subagent: it announces more work is coming.
    let mut settled_subagents: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Live subagent sinks, parent tool-use id → transcript doc state.
    let mut subagents: std::collections::HashMap<String, SubagentSink> =
        std::collections::HashMap::new();

    let mut final_completed_turn = None;
    let mut final_outcome = None;
    let mut friction_turn_error: Option<String> = None;
    let final_status = loop {
        let event: AgentEvent = if let Some(event) = prepared_events.pop_front() {
            event
        } else {
            let raw_event = tokio::select! {
                biased;
                changed = cancel_rx.changed(), if !interrupted => {
                    let _ = changed;
                    interrupted = true;
                    interrupt_deadline = Some(
                        tokio::time::Instant::now() + std::time::Duration::from_secs(3),
                    );
                    continue;
                }
                _ = tokio::time::sleep_until(
                    interrupt_deadline.unwrap_or_else(tokio::time::Instant::now)
                ), if interrupt_deadline.is_some() => {
                    // A handed-off chat's turn ends only when its harness stream
                    // ends (the harness reaps the process group, escalating to
                    // SIGKILL): a synthesized Done here would report it stopped
                    // while its process may still be writing.
                    if inner.workspace().is_some_and(|workspace| workspace.superseded_by(&chat_id).is_some()) {
                        interrupt_deadline = None;
                        continue;
                    }
                    AgentEvent::Done {
                        status: DoneStatus::Interrupted,
                        result: None,
                        error: None,
                        session_id: None,
                    }
                }
                _ = live_heartbeat.tick() => {
                    // Catch-all for any archive path that did not stop the
                    // run directly: a PARKED session of an archived chat ends.
                    if idle_since.is_some() && inner.chat_is_archived(&chat_id) {
                        tracing::info!(chat = %chat_id, "ending parked session of an archived chat");
                        if inner.cancel_run_token(&chat_id, &run_id) {
                            break SessionStatus::Idle;
                        }
                    }
                    inner.touch_session(&chat_id);
                    // A live driver keeps its agent token's absolute expiry ahead.
                    if let Some(lease) = &agent_token {
                        lease.renew();
                    }
                    continue;
                }
                // Idle reaper (zeron SESSION_IDLE_MS): a parked persistent session
                // nobody returned to in 30 minutes releases its child. The turn
                // was finalized at Done, so this end is clean — no aborted stamp.
                _ = tokio::time::sleep_until(
                    idle_since.map(|at| at + SESSION_IDLE).unwrap_or_else(tokio::time::Instant::now)
                ), if idle_since.is_some() => {
                    tracing::info!(chat = %chat_id, "reaping idle persistent session");
                    if let Some(token) = lock(&inner.runs)
                        .get(&chat_id)
                        .filter(|h| h.run_id == run_id)
                        .map(|h| h.interrupt_token.clone())
                    {
                        token.cancel();
                    }
                    break SessionStatus::Idle;
                }
                Some(event) = engine_rx.recv() => event,
                next = stream.next() => match next {
                    Some(Ok(event)) => event,
                    // A stream error while PARKED is a post-turn child death —
                    // the turn was already finalized, so the run ends clean
                    // instead of stamping a completed session Errored.
                    Some(Err(err)) if idle_since.is_some() => {
                        tracing::warn!(chat = %chat_id, error = %err, "parked session child died; ending clean");
                        break SessionStatus::Idle;
                    }
                    Some(Err(err)) => AgentEvent::Done {
                        status: DoneStatus::Errored,
                        result: None,
                        error: Some(err.to_string()),
                        session_id: None,
                    },
                    None if interrupted => AgentEvent::Done {
                        status: DoneStatus::Interrupted,
                        result: None,
                        error: None,
                        session_id: None,
                    },
                    // Stream end while PARKED idle: a per-turn adapter closing
                    // after its final Done — a clean end, not a crash (the turn
                    // was already finalized). Persistent adapters keep the
                    // stream open and never hit this.
                    None if idle_since.is_some() => break SessionStatus::Idle,
                    None => AgentEvent::Done {
                        status: DoneStatus::Errored,
                        result: None,
                        error: Some("harness stream ended without Done".into()),
                        session_id: None,
                    },
                },
                _ = tokio::time::sleep_until(flush_at), if dirty || subagents.values().any(|s| s.dirty) => {
                    // Coalesced STREAM_COMMIT_MS tick: one doc commit per window
                    // (parent + any dirty subagent docs).
                    if dirty {
                        if let Err(err) = sync_segment(
                            doc_ref, &mut writer, &entry_id, &device_id, segment_started, &folded,
                        ) {
                            tracing::warn!(chat = %chat_id, error = %err, "segment sync failed");
                        }
                        dirty = false;
                    }
                    for sink in subagents.values_mut() {
                        sink.flush(&device_id);
                    }
                    continue;
                }
                // Turn-quiesce watchdog (see the knob above). Armed only when the
                // fold says nothing is in flight: an unresolved tool part is a
                // command still running (legitimately silent for minutes — the
                // rejected stall-timeout case), an unresolved input part is a
                // question awaiting the user. The live-plan chip is exempt from
                // the tool check: it is a singleton that never resolves. An EMPTY
                // fold still arms — a Steered boundary that no output ever
                // follows is one of the wedge shapes — it just parks without
                // writing a segment (an empty finalize would leave a stub entry).
                _ = tokio::time::sleep_until({
                    let mut window = quiesce_after.unwrap_or_default();
                    if self_continued_turn && let Some(short) = self_quiesce_after {
                        window = window.min(short);
                    }
                    last_stream_activity + window
                }), if quiesce_after.is_some()
                    && (self_continued_turn || !authoritative_prompt_end)
                    && idle_since.is_none()
                    && !interrupted
                    && steerable
                    && !folded.iter().any(|p| match p {
                        MessagePart::Tool { id, resolved: false, .. } => {
                            id != mast_proto::LIVE_PLAN_TOOL_ID
                        }
                        MessagePart::Input { resolved: false, .. } => true,
                        _ => false,
                    }) =>
                {
                    tracing::warn!(
                        chat = %chat_id,
                        quiet_ms = quiesce_after.unwrap_or_default().as_millis() as u64,
                        "turn quiesced: stream silent after completed output with no \
                         turn-end; parking (suspected missing harness Done)"
                    );
                    // Some adapters close a completed response through this
                    // engine watchdog instead of a native Done. Preserve that
                    // completion notice, but never notify for an empty boundary
                    // or while an accepted steer still awaits delivery.
                    let completed_turn = (!folded.is_empty() || writer.is_some())
                        .then(|| entry_id.clone());
                    let completed = completed_turn.is_some();
                    if completed && !turn_messages.is_empty() {
                        finalizing.track(&turn_messages);
                        let observation = new_id();
                        let event = AgentEvent::Done { status: DoneStatus::Completed, result: None, error: None, session_id: None };
                        match inner.journal.append_observation(&chat_id, &event, &turn_messages, &observation, true) {
                            Ok(_) => staged_observations.push(observation),
                            Err(error) => tracing::warn!(chat = %chat_id, %error, "could not observe turn outcome"),
                        }
                        turn_messages.clear();
                    }
                    if !folded.is_empty() || writer.is_some() {
                        if let Err(err) = finish_segment(
                            doc_ref,
                            writer.take(),
                            &entry_id,
                            &device_id,
                            segment_started,
                            &folded,
                            MessageStatus::Complete,
                        ) {
                            tracing::warn!(chat = %chat_id, error = %err, "quiesce segment finish failed");
                        }
                        inner.note_assistant_message(&chat_id, &folded_text(&folded));
                    }
                    folded.clear();
                    dirty = false;
                    entry_id = new_id();
                    segment_started = now_ms();
                    idle_since = Some(tokio::time::Instant::now());
                    self_continued_turn = false;
                    let no_pending = inner.park_run(&chat_id, &run_id, completed_turn);
                    if completed && no_pending {
                        for observation in staged_observations.drain(..) {
                            if let Err(error) = inner.journal.commit_observation(&chat_id, &observation) {
                                tracing::warn!(chat = %chat_id, %error, "could not commit turn outcome");
                            }
                        }
                        finalizing.clear();
                    }
                    continue;
                }
            };

            prepared_events.extend(
                inner
                    .prepare_generated_image(&chat_id, raw_event, &mut seen_images)
                    .await,
            );
            let Some(event) = prepared_events.pop_front() else {
                continue;
            };
            event
        };

        if let AgentEvent::ServerRequestRejected { method, server_name } = &event {
            inner.capture_friction(&chat_id, mast_proto::FrictionKind::ToolFailure, &format!("{server_name} rejected server request: {method}"), &format!("Unsupported server request {method} from {server_name}"), None);
            continue;
        }
        let authentication_error = match &event {
            AgentEvent::Error { message, .. } => Some(message.as_str()),
            AgentEvent::Done { status: DoneStatus::Errored, error: Some(message), .. } => Some(message.as_str()),
            _ => None,
        };
        if authentication_error.is_some_and(mast_harness::is_authentication_failure)
            && let Some(accounts) = inner.managed_accounts.get()
                && let Err(error) = accounts.mark_chat_signed_out(&chat_id, harness_id) {
                    tracing::warn!(%error, "could not record account sign-out");
                }
        if let AgentEvent::Error { message, .. } = &event { friction_turn_error = Some(message.clone()); }
        if let AgentEvent::Done { status: DoneStatus::Errored, error, .. } = &event {
            let detail = error.as_deref().filter(|text| !text.trim().is_empty()).or(friction_turn_error.as_deref().filter(|text| !text.trim().is_empty())).unwrap_or("Session errored");
            inner.capture_friction(&chat_id, mast_proto::FrictionKind::Environment, &format!("Session errored: {detail}"), detail, None);
        }
        if matches!(&event, AgentEvent::Done { .. }) { friction_turn_error = None; }

        // Usage-only events must never reopen or split a transcript turn.
        let mut usage_leaf = &event;
        while let AgentEvent::Subagent { event, .. } = usage_leaf { usage_leaf = event; }
        if matches!(usage_leaf, AgentEvent::UsageMeasurement { .. } | AgentEvent::UsageDiagnostic { .. }) {
            inner.publish(&chat_id, &event);
            continue;
        }

        // ── subagent routing ───────────────────────────────────────────
        // Tagged events NEVER fold into the parent transcript: they stream
        // into the subagent's own doc, and the parent keeps only the spawn
        // chip (ref + status + one-line tail) — refreshed through the live
        // fold while its segment still streams, else stamped in place (the
        // eager-done norm: the chip's entry finished before the background
        // subagent spoke). Handled BEFORE the parked gate so a parked
        // session's background traffic still reaches the subagent doc
        // without un-parking the chat.
        if let AgentEvent::Subagent {
            parent_tool_use_id,
            event: sub_event,
        } = &event
        {
            inner.publish(&chat_id, &event);
            let is_steer = matches!(
                sub_event.as_ref(),
                AgentEvent::UserMessage { .. } | AgentEvent::Steered { .. }
            );
            if is_steer {
                settled_subagents.remove(parent_tool_use_id);
            } else if settled_subagents.contains(parent_tool_use_id)
                && !subagents.contains_key(parent_tool_use_id)
            {
                // Straggler after the freeze: chip-only silence (the old
                // pre-viz behavior), never a reopened doc.
                continue;
            }
            let sub_id = subagent_doc_id(&chat_id, parent_tool_use_id);
            let chip_streaming = folded
                .iter()
                .any(|p| matches!(p, MessagePart::Tool { id, .. } if id == parent_tool_use_id));
            let sink_known = subagents.contains_key(parent_tool_use_id);
            // A Done with NO sink (a subagent that never streamed — codex
            // turn ends can beat registration) is chip-only: minting a doc
            // just to freeze it empty helps no one, and stamping the ref
            // would link the chip to that never-created doc (an empty tab
            // on click).
            let done_only = !sink_known && matches!(sub_event.as_ref(), AgentEvent::Done { .. });
            if chip_streaming {
                if !sink_known && !done_only {
                    for p in folded.iter_mut() {
                        if let MessagePart::Tool {
                            id,
                            call,
                            subagent_ref,
                            ..
                        } = p
                            && id == parent_tool_use_id
                            // Genus gate: a subagent ref may only ever bind
                            // to a SPAWN call — mis-keyed tagged traffic
                            // must not turn an ordinary chip into a spawn
                            // link (empty tab on click).
                            && call.is_subagent_spawn()
                        {
                            *subagent_ref = Some(sub_id.clone());
                        }
                    }
                }
                mast_doc::fold_event_into_parts(&mut folded, &event);
                if !dirty {
                    dirty = true;
                    flush_at = tokio::time::Instant::now()
                        + std::time::Duration::from_millis(STREAM_COMMIT_MS);
                }
            }
            // Open the sink lazily; an open failure degrades to chip-only.
            if !sink_known && !done_only {
                let opened = inner.doc_host().and_then(|host| match host.open(&sub_id) {
                    Ok(handle) => Some(handle.doc_arc()),
                    Err(err) => {
                        tracing::warn!(doc = %sub_id, error = %err, "subagent doc open failed (chip-only)");
                        None
                    }
                });
                if let Some(sub_doc) = opened {
                    subagents.insert(
                        parent_tool_use_id.clone(),
                        SubagentSink {
                            doc_id: sub_id.clone(),
                            doc: sub_doc,
                            entry_id: new_id(),
                            started_at: now_ms(),
                            entry_index: None,
                            written: Vec::new(),
                            folded: Vec::new(),
                            dirty: false,
                        },
                    );
                    if !chip_streaming {
                        let _ = doc_ref.update_subagent_chip(
                            parent_tool_use_id,
                            Some(&sub_id),
                            Some("running"),
                            None,
                        );
                    }
                }
            }
            let done = matches!(sub_event.as_ref(), AgentEvent::Done { .. });
            if done {
                settled_subagents.insert(parent_tool_use_id.clone());
            }
            if let Some(sink) = subagents.get_mut(parent_tool_use_id) {
                if let AgentEvent::UserMessage { text } = sub_event.as_ref() {
                    // A steer splits ENTRIES, not parts — handled at the
                    // sink level (the fold ignores UserMessage).
                    sink.push_user(&device_id, text);
                    continue;
                }
                mast_doc::fold_event_into_parts(&mut sink.folded, sub_event);
                sink.dirty = true;
                if !chip_streaming && done {
                    // In-place chip refresh on lifecycle transitions only —
                    // content never rewrites the parent doc.
                    let _ = doc_ref.update_subagent_chip(
                        parent_tool_use_id,
                        None,
                        subagent_chip_update(sub_event),
                        None,
                    );
                }
                if done {
                    let status = match sub_event.as_ref() {
                        AgentEvent::Done {
                            status: DoneStatus::Errored,
                            ..
                        } => MessageStatus::Complete,
                        AgentEvent::Done {
                            status: DoneStatus::Interrupted,
                            ..
                        } => MessageStatus::Aborted,
                        _ => MessageStatus::Complete,
                    };
                    let sink = subagents.remove(parent_tool_use_id).expect("checked");
                    let doc_id = sink.doc_id.clone();
                    // FREEZE: the finished transcript uploads as a static R2
                    // blob (`blob/{chatId}/{subDocId}`) so viewers of
                    // finished subagents never wake the doc's room; dropping
                    // the sink unpins the doc for the LRU and the room
                    // idles. The live doc remains the fallback.
                    if let Some(json) = sink.finish(&device_id, status)
                        && let Some(host) = inner.doc_host()
                    {
                        host.upload_tool_sidecar(
                            &chat_id,
                            mast_doc::SidecarPayload {
                                part_id: doc_id,
                                output: Some(json),
                                diff: None,
                            },
                        );
                    }
                }
            }
            continue;
        }

        // Any stream activity proves the run is alive — keep the session's
        // freshness inside the UI's 45s staleness window (throttled), and
        // push the quiesce watchdog's window out.
        inner.touch_session(&chat_id);
        last_stream_activity = tokio::time::Instant::now();
        // Stream activity and repeated tool errors, for the autonomous-worker
        // stall and loop wakes (`orchestrator_wakes::autonomy`).
        if let Some(error) = crate::orchestrator_wakes::autonomy::note_event(&chat_id, &event, now_ms()) {
            let _ = inner.worker_signals.send(WorkerSignal::RepeatedError { chat_id: chat_id.clone(), error });
        }
        // The engine's input bridge is the sole authority on input requests:
        // it mints the id and parks the resolver BEFORE emitting the event,
        // so a legitimate id is always pending here. A harness emitting its
        // own copy (a different id no resolver knows) would fold an
        // unanswerable twin chip into the doc — and answering the twin would
        // never resume the run. Dropped BEFORE the parked gate below: letting
        // it un-park the session and then dropping it would disarm the idle
        // reaper with no turn running (a leaked child no reap ever ends).
        if let AgentEvent::InputRequested { request_id, .. } = &event {
            let pending = lock(&inner.runs)
                .get(&chat_id)
                .map(|h| h.pending_inputs.clone());
            let known = pending.is_some_and(|p| lock(&p).contains_key(request_id));
            if !known {
                tracing::warn!(
                    chat = %chat_id,
                    request = %request_id,
                    "dropping harness-emitted InputRequested (unknown id; \
                     the engine input bridge owns this lifecycle)"
                );
                continue;
            }
        }
        // Capacity/occupancy can settle after Done; updating it must not reopen a turn.
        if let AgentEvent::ContextUsage { tokens, window } = &event {
            if let Some(usage)=inner.token_usage.get(){usage.observe(&chat_id,&event);}
            if let Err(err) = doc_ref.update_context_usage(*tokens, *window) {
                tracing::warn!(%chat_id, error = %err, "context usage write failed");
            }
            if let Some(hook) = inner.context_swap.get().and_then(std::sync::Weak::upgrade) { hook.on_usage(&chat_id, *tokens, *window); }
            continue;
        }
        // PARKED: a steer boundary, a terminal Done, or SELF-CONTINUED OUTPUT
        // re-opens the session; everything else stays gated. The ACP child
        // keeps forwarding `session/update` frames after a turn completes,
        // and they split two ways:
        //
        // - Post-turn NOISE — late tool_call_updates for commands folded in a
        //   prior segment, command refreshes, reasoning heartbeats. Treating
        //   those as "the next turn" re-armed Working with no Done ever
        //   coming (the eternally-running session bug) and folded orphan
        //   parts into a phantom segment. Still dropped.
        // - SELF-CONTINUED WORK — Claude Code re-invokes itself when a
        //   background task finishes (turns no prompt started) and streams
        //   real output for them. Dropping those LOST transcript content
        //   (2026-08-12: "Build finished successfully…" streamed by the
        //   agent, absent from the doc). Fresh text or a genuinely new tool
        //   call resumes the session: new segment, Working, and the turn
        //   settles again via Done — or via the quiesce watchdog, which is
        //   what makes this resume safe where the naive version was not.
        //
        // The RESUME_GATE separates the two by arrival time: a finished
        // turn's tail flush lands within milliseconds of its Done, while a
        // self-continued turn starts a whole new agent round trip (seconds
        // at minimum, minutes in the incident). Inside the gate everything
        // non-boundary stays inert, exactly as before.
        if idle_since.is_some()
            && matches!(&event, AgentEvent::Done { status: DoneStatus::Interrupted, .. })
        {
            // Closing a parked child ends its process. Keep a completed
            // journal terminal, but still settle a watchdog park or a later
            // journal event so restart recovery sees a closed journal.
            let journal = inner.journal.clone();
            let journal_chat = chat_id.clone();
            let completed = tokio::task::spawn_blocking(move || {
                journal
                    .find_rev(&journal_chat, |_, event| {
                        Some(matches!(event, AgentEvent::Done {
                            status: DoneStatus::Completed, ..
                        }))
                    })
                    .is_ok_and(|result| result == Some(true))
            })
            .await
            .unwrap_or(false);
            if completed {
                break SessionStatus::Idle;
            }
        }
        let turn_was_active = idle_since.is_none();
        const RESUME_GATE: std::time::Duration = std::time::Duration::from_secs(1);
        if idle_since.is_some() {
            let self_continued = idle_since
                .is_some_and(|parked_at| parked_at.elapsed() >= RESUME_GATE)
                && (matches!(
                    &event,
                    AgentEvent::TextDelta { text } if !text.is_empty()
                ) || matches!(
                    &event,
                    AgentEvent::ToolCall { id, .. }
                        if id == mast_proto::LIVE_PLAN_TOOL_ID || !seen_tools.contains(id)
                ));
            if self_continued && inner.chat_is_archived(&chat_id) {
                // A leftover Monitor/background task woke an archived chat:
                // never start a turn for it; tear the child down instead.
                tracing::info!(chat = %chat_id, "suppressed a self-continued wake on an archived chat");
                if inner.cancel_run_token(&chat_id, &run_id) {
                    break SessionStatus::Idle;
                }
            }
            if self_continued {
                tracing::info!(
                    chat = %chat_id,
                    "parked session resumed by self-continued agent output"
                );
                idle_since = None;
                self_continued_turn = true;
                // The park cleared the fold; rotate to a fresh entry and
                // fall through — this event is the new segment's first part.
                entry_id = new_id();
                segment_started = now_ms();
                inner.set_status(&chat_id, SessionStatus::Working, true);
            } else {
                match &event {
                    AgentEvent::Steered { .. } => {
                        idle_since = None;
                        inner.set_status(&chat_id, SessionStatus::Working, true);
                    }
                    AgentEvent::Done { .. } => {
                        idle_since = None;
                    }
                    // A question with NO turn behind it (post-turn permission
                    // noise): answer it empty right here. Un-parking into
                    // AwaitingInput would disarm the idle reaper with no Done
                    // ever coming — stranded status, leaked warm child.
                    AgentEvent::InputRequested { request_id, .. } => {
                        let resolver = lock(&inner.runs)
                            .get(&chat_id)
                            .and_then(|h| lock(&h.pending_inputs).remove(request_id));
                        lock(&inner.friction_approvals).remove(request_id);
                        if let Some((questions, tx)) = resolver {
                            inner.cancel_ledger_request(&chat_id, request_id, questions.len());
                            let _ = tx.send(Vec::new());
                        }
                        tracing::debug!(chat = %chat_id, "parked session: post-turn input request auto-declined");
                        continue;
                    }
                    // A stale answer settling after its turn already closed:
                    // nothing is running — stay parked.
                    AgentEvent::InputResolved { .. } => continue,
                    _ => continue,
                }
            }
        }
        // Empty reasoning deltas are PURE heartbeats: redacted thinking and
        // tool-input-generation windows stream them with no text. They fold
        // to nothing, so journaling/publishing them is only noise (hundreds
        // per long turn observed) — the touch above already did their job.
        if matches!(&event, AgentEvent::ReasoningDelta { text } if text.is_empty()) {
            continue;
        }

        // Stale tool echoes: a ToolCall/ToolResult naming an id folded in a
        // PRIOR segment (the fold reset at a steer or park since) belongs to
        // a chip that already rendered in its own entry. Folding the echo
        // would splice a phantom chip into the middle of the current
        // segment's streaming text (the mid-word transcript splits). Dropped;
        // same-segment refreshes still land in place.
        // A result closes its call even when it is dropped below as a stale echo.
        if let AgentEvent::ToolResult { id, .. } = &event {
            crate::tool_watch::call_finished(&chat_id, id);
        }
        let in_segment = |folded: &[MessagePart], id: &str| {
            folded
                .iter()
                .any(|p| matches!(p, MessagePart::Tool { id: pid, .. } if pid == id))
        };
        let mut nudge_due: Option<u32> = None;
        match &event {
            // The live plan chip is a deliberate singleton (every update
            // reuses `LIVE_PLAN_TOOL_ID` so the fold refreshes in place):
            // treating its reappearance after a park/steer reset as a stale
            // echo dropped the todo list for the rest of the run — from the
            // first boundary on, plans never rendered again.
            AgentEvent::ToolCall { id, .. } if id == mast_proto::LIVE_PLAN_TOOL_ID => {}
            AgentEvent::ToolResult { id, .. } if id == mast_proto::LIVE_PLAN_TOOL_ID => {}
            AgentEvent::ToolCall { id, .. } => {
                if !in_segment(&folded, id) && seen_tools.contains(id) {
                    continue;
                }
                // Only a call new to this run counts; refreshes re-emit the id.
                if seen_tools.insert(id.clone()) {
                    nudge_due = turn_calls.record(|| {
                        inner.workspace().and_then(|ws| crate::call_nudge::spacing_for(&ws, &chat_id))
                    });
                }
            }
            AgentEvent::ToolResult { id, .. }
                if !in_segment(&folded, id) && seen_tools.contains(id) =>
            {
                continue;
            }
            _ => {}
        }

        // Open tool calls, so one that never returns can be flagged to the
        // Manager (`tool_watch`).
        match &event {
            AgentEvent::ToolCall { id, call } if id != mast_proto::LIVE_PLAN_TOOL_ID => {
                crate::tool_watch::call_emitted(&chat_id, id, call, now_ms());
            }
            _ => {}
        }

        if let Some(progress) = todo_progress_for_event(harness_id, &event) {
            inner.set_todo_progress(&chat_id, progress);
        }

        // Durable PR links (ticket 0xx design item 4): tap tool calls/results
        // for GitHub PR URLs, best-effort — mining never blocks or fails the
        // run, and a write that loses precedence or hits a missing chat row
        // silently no-ops via `WorkspaceHost::set_chat_link`'s own contract.
        // Ticket-id mentions and PR mentions in MESSAGE text are mined at
        // `note_message`'s own choke point instead (user prompts + completed
        // assistant segments) — not here, to avoid double-scanning the same
        // text at both the delta and segment level.
        if let Some(workspace) = inner.workspace() {
            match &event {
                AgentEvent::ToolCall { id, call } => {
                    if !skill_read_tools.contains(id) {
                        let paths = skill_read_paths(call, &crate::repos::home_dir());
                        if !paths.is_empty() { skill_read_tools.insert(id.clone()); }
                        for path in paths {
                            if let Err(error) = inner.journal.record_skill_read(&chat_id, &path) {
                                tracing::warn!(%error, "could not record skill read");
                            }
                        }
                    }
                    let text = crate::chat_links::tool_call_invocation_text(call);
                    if crate::chat_links::looks_like_pr_create(&text) {
                        pr_create_tool_ids.insert(id.clone());
                    }
                    if crate::chat_links::invocation_may_mention_pr(call) {
                        pr_mention_tool_ids.insert(id.clone());
                    }
                }
                AgentEvent::ToolResult {
                    id,
                    output: Some(output),
                    is_error,
                    ..
                } => {
                    // See `chat_links::tool_result_pr_links`: every URL of a
                    // successful create is `created_in_chat`; a failed create
                    // only mentions.
                    crate::chat_links::mine_tool_result_links(
                        &workspace,
                        &chat_id,
                        pr_create_tool_ids.contains(id),
                        pr_mention_tool_ids.contains(id),
                        *is_error,
                        output,
                    );
                }
                _ => {}
            }
        }

        // A provider's explicit missing-session error is different from a
        // process crash: retry fresh only when the saved session is known bad
        // and no response or tool activity has begun.
        let rejected_by = |rejects: &dyn Fn(&str) -> bool| match &event {
            AgentEvent::Done { status: DoneStatus::Errored, error, .. } => error.as_deref()
                .is_some_and(rejects)
                || folded.iter().any(|part| matches!(part, MessagePart::Error { message, .. } if rejects(message))),
            _ => false,
        };
        let rejected_resume = rejected_by(&|message: &str| resume_rejected_by(harness_id, message, resumed_session.as_deref()));
        // Cursor no longer has the agent: continue in a fresh one at once.
        let resume_gone = rejected_by(&|message: &str| resume_rejection_retries_automatically(harness_id, message, resumed_session.as_deref()));
        if resume_state.resume_injected && ((resume_state.user_retry && rejected_resume) || resume_gone)
            && !saw_session_started
            && !interrupted
            && folded.iter().all(|part| matches!(part, MessagePart::Error { .. }))
            && let Some(retry) = retry_request.take()
        {
            let failure = match &event {
                AgentEvent::Done { error: Some(error), .. } => error.clone(),
                _ => folded.iter().find_map(|part| match part {
                    MessagePart::Error { message, .. } => Some(message.clone()),
                    _ => None,
                }).unwrap_or_default(),
            };
            spawn_fresh_retry(&inner, &doc, &device_id, &chat_id, &run_id, harness_id, retry,
                &resume_state.user_message_id, failure, resume_gone);
            return;
        }

        // A side chat's forked first run that errored before any answer: the
        // fork itself is suspect. Drop the forked session and retry once,
        // seeded with the main transcript instead.
        if !interrupted
            && retry_request.as_ref().is_some_and(|retry| retry.fork_from.is_some())
            && !resume_state.startup_retry
            && matches!(&event, AgentEvent::Done { status: DoneStatus::Errored, .. })
            && folded.iter().all(|part| matches!(part, MessagePart::Error { .. }))
            && let Some(mut retry) = retry_request.take()
        {
            tracing::warn!(chat = %chat_id, "forking the main session failed; seeding the side chat instead");
            lock(&inner.side_fork_failed).insert(chat_id.clone());
            lock(&inner.harness_sessions).remove(&chat_id);
            if let Some(ws) = inner.workspace() {
                ws.set_chat_harness_session(&chat_id, "", "");
            }
            retry.prompt = user_prompt.clone();
            retry.fork_from = None;
            inner.retire_run(&chat_id, &run_id, None);
            let engine = SessionsEngine { inner: inner.clone() };
            let chat = chat_id.clone();
            let message_id = resume_state.user_message_id.clone();
            tokio::spawn(async move {
                if let Err(err) = engine.retry_after_run(&chat, &run_id, harness_id, retry, message_id, false).await {
                    tracing::error!(chat = %chat, error = %err, "seeded side chat retry failed");
                    engine.inner.fail_retired_run(&chat, &run_id);
                }
            });
            return;
        }

        // Startup-crash retry: a run that dies before ever starting (errored
        // Done, no SessionStarted, nothing streamed) means the AGENT CHILD
        // failed to come up — not that the injected resume id was bad. Since
        // the ACP conversion (2026-08-08) a stale id is handled inside the
        // harness (`session/load` falls back to `session/new`), so the old
        // guess here — tombstone the id, retry fresh — fired only on child
        // startup failures and permanently severed GOOD conversations (user
        // incident 2026-08-13). The id stays; retry ONCE against the same
        // user entry, resume and all, in case the crash was transient. A
        // helper that is down hard fails the retry too and surfaces its
        // crash text (the harness now appends exit status + stderr).
        if resume_state.resume_injected
            && !resume_state.startup_retry
            && !saw_session_started
            && folded.is_empty()
            && !interrupted
            && matches!(
                &event,
                AgentEvent::Done {
                    status: DoneStatus::Errored,
                    ..
                }
            )
            && let Some(retry) = retry_request.take()
        {
            tracing::warn!(
                chat = %chat_id,
                "run died before session start; retrying once (resume kept)"
            );
            inner.retire_run(&chat_id, &run_id, None);
            let engine = SessionsEngine {
                inner: inner.clone(),
            };
            let chat = chat_id.clone();
            let message_id = resume_state.user_message_id.clone();
            tokio::spawn(async move {
                // The user entry write inside dispatch is idempotent by
                // message id; `startup_retry` makes this attempt final.
                if let Err(err) = engine
                    .retry_after_run(&chat, &run_id, harness_id, retry, message_id, false)
                    .await
                {
                    tracing::error!(chat = %chat, error = %err, "startup-crash retry dispatch failed");
                    // No run is coming: leaving the row Working would spin
                    // the session forever with nothing behind it.
                    engine.inner.fail_retired_run(&chat, &run_id);
                }
            });
            return;
        }

        // A steer boundary splits the assistant entry exactly where the fold resets.
        if let AgentEvent::Steered {
            next_assistant_message_id,
            ..
        } = &event
        {
            inner.publish(&chat_id, &event);
            // A steer boundary means a real prompt owns the turn again — its
            // Done will come; the short self-continued window stands down.
            self_continued_turn = false;
            if let Err(err) = finish_segment(
                doc_ref,
                writer.take(),
                &entry_id,
                &device_id,
                segment_started,
                &folded,
                MessageStatus::Complete,
            ) {
                tracing::warn!(chat = %chat_id, error = %err, "segment finish failed");
            }
            inner.note_assistant_message(&chat_id, &folded_text(&folded));
            folded.clear();
            dirty = false;
            entry_id = next_assistant_message_id.clone().unwrap_or_else(new_id);
            segment_started = now_ms();
            // The elapsed timer is per user message, not per child process: a
            // steer boundary restarts it (matches the parked-resume path and
            // the composer's optimistic overlay, which already reads 0:00).
            if let Some(message_id) = inner.confirm_steer(&chat_id, &run_id) {
                turn_messages.push(message_id);
            }
            continue;
        }

        match &event {
            AgentEvent::SessionStarted {
                session_id,
                cwd,
                harness,
                model,
                ..
            } => {
                saw_session_started = true;
                // A resume the harness answered with a fresh session (ACP's
                // `session/load` fallback, a rejected id's retry) starts empty:
                // the old session's usage and peak no longer describe it.
                if resumed_session.as_deref().is_some_and(|resumed| resumed != session_id.as_str()) {
                    let _ = doc.clear_context_usage();
                }
                if let Some(model) = reported_model(*harness, model) {
                    inner.remember_actual_model(&chat_id, model);
                }
                // The event's own cwd (where the harness actually created the
                // session) scopes the stored id, not the request's.
                inner.remember_harness_session(&chat_id, session_id, cwd);
                inner.note_execution_session(
                    &chat_id,
                    &run_id,
                    harness_id,
                    session_id,
                    cwd,
                    instruction_pin.as_ref(),
                );
                // The Turn's session exists now: a context reset it was
                // confirmed for is spent.
                inner.spend_context_reset(&chat_id, &resume_state.user_message_id);
            }
            AgentEvent::Done {
                session_id: Some(session_id),
                ..
            } => {
                inner.remember_harness_session(&chat_id, session_id, &run_cwd);
            }
            AgentEvent::InputRequested { request_id, questions } => {
                let input = mast_proto::AwaitingInput { request_id: request_id.clone(), questions: questions.clone() };
                lock(&inner.awaiting_inputs).entry(chat_id.clone()).or_default().push(input.clone());
                let _ = inner.worker_signals.send(WorkerSignal::Input { chat_id: chat_id.clone(), input });
                // Known-id guaranteed: the unknown-id twin was dropped above,
                // before the parked gate.
                inner.set_status(&chat_id, SessionStatus::AwaitingInput, false);
            }
            AgentEvent::InputResolved { request_id } => {
                let more_pending = {
                    let mut awaiting = lock(&inner.awaiting_inputs);
                    let more = awaiting.get_mut(&chat_id).map(|inputs| {
                        inputs.retain(|input| &input.request_id != request_id);
                        !inputs.is_empty()
                    });
                    if more == Some(false) {
                        awaiting.remove(&chat_id);
                    }
                    more
                };
                if more_pending == Some(true) {
                    inner.set_status(&chat_id, SessionStatus::AwaitingInput, false);
                } else if more_pending == Some(false) {
                    // The time a call spent waiting for the answer is not the tool's.
                    crate::tool_watch::chat_resumed(&chat_id, now_ms());
                    inner.set_status(&chat_id, SessionStatus::Working, false);
                }
            }
            _ => {}
        }

        // Terminal Done is the journal's durable "this turn is complete"
        // marker. Commit the assistant segment first so a process death can
        // never leave a clean journal pointing at a user-only transcript.
        // Non-terminal events retain journal-before-fold ordering.
        let terminal_done = matches!(&event, AgentEvent::Done { .. });
        if !terminal_done {
            inner.publish(&chat_id, &event);
        }

        // Defensive rule from zeron: a mid-run SessionStarted re-emission (Claude SDK
        // background re-invocations) must not wipe the segment being written.
        let skip_fold = matches!(&event, AgentEvent::SessionStarted { .. }) && !folded.is_empty();
        if !skip_fold {
            let sidecar = mast_doc::sidecar_payload(&event);
            fold_event_into_parts(&mut folded, &event);
            if let Some(sidecar) = sidecar {
                mast_doc::apply_sidecar_refs(&chat_id, &mut folded);
                if let Some(host) = inner.doc_host() {
                    host.upload_tool_sidecar(&chat_id, sidecar);
                }
            }
        }

        if let Some(calls) = nudge_due {
            let engine = SessionsEngine { inner: inner.clone() };
            if !engine.steers_mid_turn(harness_id) {
                turn_calls.delivered();
            } else {
                let prompt = crate::call_nudge::prompt(calls);
                match engine.steer_automatic(&chat_id, &prompt, None).await {
                    Ok(SteerOutcome::Accepted) => {
                        turn_calls.delivered();
                        if let Some(usage) = inner.token_usage.get() {
                            usage.observe(&chat_id, &AgentEvent::UsageDiagnostic { diagnostic: mast_proto::token_usage::UsageDiagnostic {
                                id: format!("call-nudge-{calls}"), category: crate::call_nudge::NUDGE_CATEGORY.into(), label: "Tool-call checkpoint nudge".into(),
                                bytes: prompt.len() as u64, stage: "injected".into(), method: "bytesOnly".into(), ..Default::default()
                            }});
                        }
                    }
                    // Held back (mailbox full or waiting for an answer); the next call retries.
                    Ok(SteerOutcome::NotSteerable) => {}
                    Err(err) => tracing::debug!(chat = %chat_id, error = %err, "checkpoint nudge not sent, retrying on the next call"),
                }
            }
        }

        if let AgentEvent::Done { status, .. } = &event {
            turn_calls.reset();
            crate::tool_watch::chat_turn_boundary(&chat_id);
            // A question still pending at turn end can never be legitimately
            // answered (its turn is over): drain the resolvers NOW, or a late
            // `respond_input` finds one, emits InputResolved, and un-parks
            // the session into Working with no turn behind it — stranded
            // Working, timer forever, reaper disarmed. Empty answers unblock
            // the harness-side bridge like an interrupt does.
            let pending = lock(&inner.runs)
                .get(&chat_id)
                .filter(|h| h.run_id == run_id)
                .map(|h| h.pending_inputs.clone());
            if let Some(pending) = pending {
                let drained: Vec<_> = lock(&pending).drain().collect();
                for (request_id, (questions, tx)) in drained {
                    lock(&inner.friction_approvals).remove(&request_id);
                    inner.cancel_ledger_request(&chat_id, &request_id, questions.len());
                    let _ = tx.send(Vec::new());
                }
            }
            // A turn the engine's own shutdown ended keeps its open questions
            // for boot recovery; any other end closes them for good.
            if !inner.shutting_down.load(Ordering::SeqCst) {
                inner.close_open_approvals_after_turn(&chat_id);
            }
            let message_status = match status {
                DoneStatus::Interrupted => MessageStatus::Aborted,
                DoneStatus::Completed | DoneStatus::Errored => MessageStatus::Complete,
            };
            // No dangling chips: a run that ends for ANY reason (completed,
            // errored, interrupted) terminally resolves its input parts — an
            // unresolved question must not outlive the run that asked it
            // (its resolver died with the run; an answer could never land).
            for part in folded.iter_mut() {
                if let MessagePart::Input { resolved, .. } = part {
                    *resolved = true;
                }
            }
            // A Done landing on a PARKED session with nothing streamed (the
            // idle reaper's or an interrupt's own teardown) has no entry to
            // finalize — writing one would leave an empty aborted stub.
            inner.agent_tokens.manager_status().test_hook("before_turn_observation", &chat_id);
            let nothing_streamed = writer.is_none() && folded.is_empty();
            if !nothing_streamed {
                if let Err(err) = finish_segment(
                    doc_ref,
                    writer.take(),
                    &entry_id,
                    &device_id,
                    segment_started,
                    &folded,
                    message_status,
                ) {
                    tracing::warn!(chat = %chat_id, error = %err, "final segment finish failed");
                }
                inner.note_assistant_message(&chat_id, &folded_text(&folded));
            }
            // The Manager fence decides whether an accepted steer has taken
            // ownership before a scheduled message gets a terminal outcome.
            finalizing.track(&turn_messages);
            let observation = new_id();
            if inner.publish_observation(&chat_id, &event, &turn_messages, &observation) != 0 {
                staged_observations.push(observation);
            }
            turn_messages.clear();
            if *status == DoneStatus::Completed {
                // A cleanly completed turn resets the auto-resume revival
                // budget: only consecutive crash-revive-crash cycles spend it.
                inner.journal.clear_resume_attempts(&chat_id);
                inner.journal.clear_graceful_restart(&chat_id);
                inner.journal.clear_interrupted(&chat_id);
            }
            // Exchange completed on an untitled chat → name it (fire-and-forget;
            // interrupted/errored turns never trigger naming).
            if *status == DoneStatus::Completed
                && let Some(titles) = inner.titles.get()
            {
                titles.maybe_generate(&chat_id, harness_id, &user_prompt, &run_cwd);
            }
            // An accepted steer awaiting its boundary owns the continuation:
            // the previous Done is an internal handoff, not a completion ping.
            // Ordinary queued rows are not in this ledger and still notify.
            let completed_turn = (*status == DoneStatus::Completed
                && !interrupted
                && turn_was_active)
                .then(|| entry_id.clone());
            // PERSISTENT SESSION: a cleanly completed turn on a steerable
            // harness PARKS instead of ending — child + mailbox stay warm for
            // the next routed dispatch; per-turn state resets for it.
            if *status == DoneStatus::Completed && steerable && !interrupted {
                folded.clear();
                dirty = false;
                entry_id = new_id();
                segment_started = now_ms();
                // Resume-retry is strictly a first-turn concern.
                saw_session_started = true;
                idle_since = Some(tokio::time::Instant::now());
                self_continued_turn = false;
                if inner.park_run(&chat_id, &run_id, completed_turn) {
                    for observation in staged_observations.drain(..) {
                        if let Err(error) = inner.journal.commit_observation(&chat_id, &observation) {
                            tracing::warn!(chat = %chat_id, %error, "could not commit turn outcome");
                        }
                    }
                    finalizing.clear();
                }
                continue;
            }
            final_completed_turn = completed_turn;
            final_outcome = Some(*status);
            break match status {
                DoneStatus::Errored => SessionStatus::Errored,
                _ => SessionStatus::Idle,
            };
        }

        if !folded.is_empty() && !dirty {
            dirty = true;
            flush_at =
                tokio::time::Instant::now() + std::time::Duration::from_millis(STREAM_COMMIT_MS);
        }
    };

    // Any subagent still streaming when the run ends freezes as-is: the
    // parent process is gone, so nothing more can arrive on this stream.
    for (parent_id, sink) in subagents.drain() {
        let doc_id = sink.doc_id.clone();
        let _ = doc_ref.update_subagent_chip(&parent_id, None, Some("failed"), None);
        if let Some(json) = sink.finish(&device_id, MessageStatus::Aborted)
            && let Some(host) = inner.doc_host()
        {
            host.upload_tool_sidecar(
                &chat_id,
                mast_doc::SidecarPayload {
                    part_id: doc_id,
                    output: Some(json),
                    diff: None,
                },
            );
        }
    }

    let no_pending = inner.retire_run(&chat_id, &run_id, Some((final_status, final_completed_turn)));
    if no_pending == Some(true) {
        for observation in staged_observations.drain(..) {
            if let Err(error) = inner.journal.commit_observation(&chat_id, &observation) {
                tracing::warn!(chat = %chat_id, %error, "could not commit turn outcome");
            }
        }
    } else if no_pending == Some(false) && final_outcome.is_some() && !finalizing.message_ids.is_empty() {
        // The accepted steer remains in recovery; the prior run is not a
        // success. Commit a distinct Interrupted observation after retirement.
        let ids: Vec<String> = finalizing.message_ids.to_vec();
        let event = AgentEvent::Done { status: DoneStatus::Interrupted, result: None, error: None, session_id: None };
        let observation = new_id();
        match inner.journal.append_observation(&chat_id, &event, &ids, &observation, true) {
            Ok(_) => if let Err(error) = inner.journal.commit_observation(&chat_id, &observation) {
                tracing::warn!(chat = %chat_id, %error, "could not commit interrupted outcome");
            },
            Err(error) => tracing::warn!(chat = %chat_id, %error, "could not observe interrupted outcome"),
        }
    }
}

fn todo_progress_for_event(harness: HarnessId, event: &AgentEvent) -> Option<mast_proto::TodoProgress> {
    if !matches!(harness, HarnessId::ClaudeCode | HarnessId::Codex) { return None; }
    let AgentEvent::ToolCall { call: mast_proto::ToolCall::Todo { items }, .. } = event else { return None; };
    Some(mast_proto::TodoProgress { done: items.iter().filter(|item| item.done).count(), total: items.len() })
}

fn restart_marker_is_fresh(marked_at: i64, now: i64, freshness_ms: i64) -> bool {
    (0..freshness_ms).contains(&now.saturating_sub(marked_at)) && marked_at <= now
}

fn should_resume_stale(fresh: bool, has_unqueued_prompt: bool, attempts: u32, max_attempts: u32, standing_scheduled: bool) -> bool {
    fresh && has_unqueued_prompt && attempts < max_attempts && !standing_scheduled
}

#[cfg(test)]
mod tests {
    use super::*;

    fn restart_question(command: Option<&str>) -> UserInputQuestion {
        let mut value = serde_json::json!({
            "id": "q1", "header": "Approve command", "question": "Run it?", "options": ["Yes", "No"],
        });
        if let Some(command) = command {
            value["commandApproval"] = serde_json::json!({"command": command, "cwd": "/repo"});
        }
        serde_json::from_value(value).unwrap()
    }

    fn restart_record(id: &str, asked_at_ms: i64, answered: bool) -> crate::run_journal::PendingApprovalRecord {
        crate::run_journal::PendingApprovalRecord {
            request_id: id.into(),
            asked_at_ms,
            questions: vec![restart_question(Some("make"))],
            answers: answered.then(|| vec![UserInputAnswer { question_id: "q1".into(), labels: vec!["Yes".into()] }]),
            restored: true,
            harness: None,
        }
    }

    fn ids(records: &[crate::run_journal::PendingApprovalRecord]) -> Vec<&str> {
        records.iter().map(|record| record.request_id.as_str()).collect()
    }

    #[test]
    fn open_approvals_are_shown_again_only_when_fresh_and_the_chat_may_go_on() {
        let now = 100_000;
        let records = || vec![restart_record("fresh", now - 10, false), restart_record("old", 0, false), restart_record("answered", 0, true)];
        let (held, expired) = split_open_approvals(records(), now, 1_000, true);
        assert_eq!(ids(&held), vec!["fresh", "answered"]);
        assert_eq!(ids(&expired), vec!["old"]);
        // An archived, handed-off or scheduled chat shows nothing again.
        let (held, expired) = split_open_approvals(records(), now, 1_000, false);
        assert!(held.is_empty());
        assert_eq!(expired.len(), 3);
        // Answers alone, with nothing left to ask, have no card to wait on.
        let (held, expired) = split_open_approvals(vec![restart_record("answered", 0, true), restart_record("old", 0, false)], now, 1_000, true);
        assert!(held.is_empty());
        assert_eq!(ids(&expired), vec!["answered", "old"]);
    }

    #[test]
    fn a_restart_grant_matches_the_same_call_only() {
        let make = restart_question(Some("make"));
        let mut other_dir = make.clone();
        other_dir.command_approval.as_mut().unwrap().cwd = Some("/elsewhere".into());
        let mut rules_mode = make.clone();
        rules_mode.options.push("Always allow: `Bash(make:*)`".into());
        rules_mode.question = "Run make?".into();
        assert_eq!(restart_grant_key(&make), restart_grant_key(&rules_mode), "options and wording do not matter");
        assert_ne!(restart_grant_key(&make), restart_grant_key(&other_dir));
        assert_ne!(restart_grant_key(&make), restart_grant_key(&restart_question(Some("make clean"))));
        let plain = restart_question(None);
        assert_eq!(restart_grant_key(&plain), "prompt:Approve command\nRun it?");
    }

    #[test]
    fn the_restart_note_names_each_cancelled_request() {
        assert_eq!(restart_expired_note(&[]), None);
        let note = restart_expired_note(&[restart_request_label(&restart_question(Some("make"))), "Pick a branch".into()]).unwrap();
        assert!(note.starts_with("[Mast] The engine restarted while you were waiting for an answer to: Approve command `make`; Pick a branch."), "{note}");
        assert!(note.contains("nothing was run"));
        let long = "x".repeat(300);
        assert_eq!(restart_request_label(&restart_question(Some(&long))).len(), "Approve command ``".len() + 120);
    }

    #[test]
    fn git_default_probe_uses_the_commands_own_cwd() {
        let question = |command_approval: serde_json::Value| -> UserInputQuestion {
            serde_json::from_value(serde_json::json!({
                "id": "q", "header": "Approve command", "question": "Run?", "options": ["Yes", "No"],
                "commandApproval": command_approval,
            }))
            .unwrap()
        };
        let run = std::path::Path::new("/work/repo");
        // Codex's per-command cwd wins, absolute or relative to the run's.
        assert_eq!(
            command_rules_cwd(run, &question(serde_json::json!({"command": "git status", "cwd": "/work/repo/sub"}))),
            std::path::PathBuf::from("/work/repo/sub")
        );
        assert_eq!(
            command_rules_cwd(run, &question(serde_json::json!({"command": "git status", "cwd": "sub"}))),
            std::path::PathBuf::from("/work/repo/sub")
        );
        // No cwd (Claude), a blank one, or no command details: the run's directory.
        for details in [serde_json::json!({"command": "git status"}), serde_json::json!({"command": "git status", "cwd": " "}), serde_json::Value::Null] {
            assert_eq!(command_rules_cwd(run, &question(details)), run);
        }
    }

    #[test]
    fn a_claude_run_started_without_a_pinned_cwd_gets_no_git_defaults() {
        let request = |rules: bool, auto: bool| -> RunRequest {
            serde_json::from_value(serde_json::json!({
                "prompt": "p", "cwd": "/work/repo", "sandbox": "workspace-write",
                "approvalRules": rules, "autoApprove": auto,
            }))
            .unwrap()
        };
        let on = Some(std::ffi::OsStr::new("1"));
        let off = Some(std::ffi::OsStr::new("0"));
        // Claude in Rules mode: Mast pins it, or the user's own `1` does.
        assert!(run_knows_command_cwd(HarnessId::ClaudeCode, &request(true, false), None));
        assert!(run_knows_command_cwd(HarnessId::ClaudeCode, &request(true, false), on));
        // Started in Ask or Auto (then switched to Rules), or the user's `0`: unknown.
        assert!(!run_knows_command_cwd(HarnessId::ClaudeCode, &request(false, false), None));
        assert!(!run_knows_command_cwd(HarnessId::ClaudeCode, &request(true, true), None));
        assert!(!run_knows_command_cwd(HarnessId::ClaudeCode, &request(true, false), off));
        // Other harnesses report each command's cwd themselves.
        assert!(run_knows_command_cwd(HarnessId::Codex, &request(false, false), None));
    }

    #[test]
    fn later_unqueued_user_is_not_revived_when_scheduled_run_is_uncertain() {
        // Equivalent boot state: a fresh streaming entry, a later user entry
        // that the queue does not own, and an unused automatic-revival budget.
        let later_user = Some(("later-steer", "the later prompt"));
        let prompt_is_unqueued = later_user.is_some();
        assert!(should_resume_stale(true, prompt_is_unqueued, 0, 3, false));
        assert!(!should_resume_stale(true, prompt_is_unqueued, 0, 3, true));
    }

    #[test]
    fn delayed_session_closure_does_not_settle_next_turn_reminder() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Arc::new(RunJournal::open(dir.path()).unwrap());
        let engine = SessionsEngine::new("device".into(), journal, Arc::new(HarnessRegistry::new()));
        let tokens = engine.agent_tokens();
        let tracker = tokens.manager_status();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let resume_rx = Mutex::new(resume_rx);
        tracker.set_test_hook(Some(Arc::new(move |event, _| {
            if event == "close" {
                entered_tx.send(()).unwrap();
                resume_rx.lock().unwrap().recv().unwrap();
            }
            false
        })));
        engine.set_status("chat", SessionStatus::Working, true);
        let old = engine.clone();
        let closing = std::thread::spawn(move || old.set_status("chat", SessionStatus::Idle, false));
        entered_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        let reminder = tracker.reserve_reminder("chat");
        engine.set_status("chat", SessionStatus::Working, true);
        tracker.reminder_confirmed("chat", &reminder);
        resume_tx.send(()).unwrap();
        closing.join().unwrap();
        assert_eq!(tracker.reminder("chat").as_deref(), Some(reminder.as_str()));
        assert!(tracker.owes("chat"));
        tracker.set_test_hook(None);
        engine.set_status("chat", SessionStatus::Idle, false);
        assert!(!tracker.owes("chat"));
    }

    #[test]
    fn session_publication_suppresses_noop_and_publishes_expired_heartbeat() {
        let dir = tempfile::tempdir().unwrap();
        let engine = SessionsEngine::new("device".into(), Arc::new(RunJournal::open(dir.path()).unwrap()), Arc::new(HarnessRegistry::new()));
        let mut receiver = engine.watch_sessions();
        engine.inner.set_status("chat", SessionStatus::Working, false);
        assert!(receiver.has_changed().unwrap());
        let first = receiver.borrow_and_update().clone();
        engine.inner.set_status("chat", SessionStatus::Working, false);
        assert!(!receiver.has_changed().unwrap());
        engine.inner.touch_session("chat");
        assert!(!receiver.has_changed().unwrap());
        lock(&engine.inner.statuses).get_mut("chat").unwrap().updated_at = Utc::now() - chrono::Duration::seconds(11);
        engine.inner.touch_session("chat");
        assert!(receiver.has_changed().unwrap());
        let refreshed = receiver.borrow_and_update().clone();
        assert!(refreshed[0].updated_at >= first[0].updated_at);
        assert_eq!(engine.watch_sessions().borrow().as_slice(), refreshed.as_slice());
        let progress = mast_proto::TodoProgress { done: 1, total: 2 };
        engine.inner.set_todo_progress("chat", progress);
        receiver.borrow_and_update();
        engine.inner.set_todo_progress("chat", progress);
        assert!(!receiver.has_changed().unwrap());
    }

    #[test]
    fn todo_events_update_session_progress_for_supported_harnesses() {
        let event = AgentEvent::ToolCall { id: "todo".into(), call: mast_proto::ToolCall::Todo { items: vec![
            mast_proto::TodoItem { text: "one".into(), done: true },
            mast_proto::TodoItem { text: "two".into(), done: false },
        ] } };
        let progress = mast_proto::TodoProgress { done: 1, total: 2 };
        assert_eq!(todo_progress_for_event(HarnessId::ClaudeCode, &event), Some(progress));
        assert_eq!(todo_progress_for_event(HarnessId::Codex, &event), Some(progress));
        assert_eq!(todo_progress_for_event(HarnessId::Mock, &event), None);
        let dir = tempfile::tempdir().unwrap();
        let engine = SessionsEngine::new("device".into(), Arc::new(RunJournal::open(dir.path()).unwrap()), Arc::new(HarnessRegistry::new()));
        engine.inner.set_status("chat", SessionStatus::Working, true);
        engine.inner.set_todo_progress("chat", progress);
        assert_eq!(engine.session_status("chat").unwrap().todo_progress, Some(progress));
    }

    #[test]
    fn usage_limit_cache_recovers_updates_and_clears() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Arc::new(RunJournal::open(dir.path()).unwrap());
        let limit = |at| AgentEvent::Error {
            message: "limit".into(), code: Some("usage_5h".into()), resets_at: Some(at),
        };
        journal.append("chat", &limit(123)).unwrap();
        let engine = SessionsEngine::new("device".into(), journal.clone(), Arc::new(HarnessRegistry::new()));
        assert_eq!(engine.usage_limit_reset("chat"), Some(123));
        journal.append("chat", &limit(456)).unwrap();
        assert_eq!(engine.usage_limit_reset("chat"), Some(123), "lookup uses cache");
        engine.inner.publish("chat", &limit(i64::MAX));
        let cap = engine.usage_limit_reset("chat").unwrap();
        assert!(cap <= chrono::Utc::now().timestamp_millis() + 8 * 24 * 60 * 60 * 1000);
        engine.inner.publish("chat", &AgentEvent::SessionStarted {
            harness: HarnessId::Mock, model: String::new(), tools: vec![], cwd: String::new(),
            session_id: String::new(), assistant_message_id: String::new(), chat_id: None, space_id: None,
        });
        assert_eq!(engine.usage_limit_reset("chat"), None);
    }

    #[test]
    fn errored_limit_code_is_replayed_once_per_final_done() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Arc::new(RunJournal::open(dir.path()).unwrap());
        let engine = SessionsEngine::new("device".into(), journal.clone(), Arc::new(HarnessRegistry::new()));
        let error = |code: &str| AgentEvent::Error { message: "limit".into(), code: Some(code.into()), resets_at: None };
        let done = |status| AgentEvent::Done { status, result: None, error: None, session_id: None };
        let cached = || lock(&engine.inner.errored_codes).get("chat").cloned();

        assert_eq!(engine.errored_limit_code("chat"), None, "no journal");
        journal.append("chat", &error("usage_5h")).unwrap();
        assert_eq!(engine.errored_limit_code("chat"), None, "a turn that has not ended");
        let seq = journal.append("chat", &done(DoneStatus::Errored)).unwrap();
        assert_eq!(engine.errored_limit_code("chat").as_deref(), Some("usage_5h"));
        assert_eq!(cached(), Some((seq, Some("usage_5h".into()))));

        // The same final seq is served from the cache, not replayed.
        lock(&engine.inner.errored_codes).insert("chat".into(), (seq, Some("cached".into())));
        assert_eq!(engine.errored_limit_code("chat").as_deref(), Some("cached"));

        // A later turn that ends errored has its own code.
        journal.append("chat", &error("usage_limit")).unwrap();
        journal.append("chat", &done(DoneStatus::Errored)).unwrap();
        assert_eq!(engine.errored_limit_code("chat").as_deref(), Some("usage_limit"));

        // An errored end with no coded error is remembered as such, too.
        journal.append("chat", &AgentEvent::Error { message: "boom".into(), code: None, resets_at: None }).unwrap();
        let plain = journal.append("chat", &done(DoneStatus::Errored)).unwrap();
        assert_eq!(engine.errored_limit_code("chat"), None);
        assert_eq!(cached(), Some((plain, None)));

        // Once the chat is past the error the entry is dropped.
        journal.append("chat", &done(DoneStatus::Completed)).unwrap();
        assert_eq!(engine.errored_limit_code("chat"), None);
        assert_eq!(cached(), None);
    }

    #[test]
    fn retry_recovers_attachment_paths_from_transcript_prompt() {
        assert_eq!(retry_prompt_attachments("hello\n\nAttached images (local files — open them to view):\n- /tmp/one.png\n- /tmp/two.png"), ["/tmp/one.png", "/tmp/two.png"]);
        assert!(retry_prompt_attachments("hello").is_empty());
    }

    /// The backwards search agrees with the forward fold it replaced, over a
    /// deterministic spread of session-event sequences (ids missing, cwds
    /// changing, `Done`s with and without ids, no `SessionStarted` at all).
    #[test]
    fn harness_session_search_matches_the_forward_fold() {
        fn forward(events: &[AgentEvent]) -> Option<(String, String)> {
            let mut current_cwd = String::new();
            let mut found = None;
            for event in events {
                match event {
                    AgentEvent::SessionStarted {
                        session_id, cwd, ..
                    } => {
                        current_cwd = cwd.clone();
                        if !session_id.is_empty() {
                            found = Some((session_id.clone(), current_cwd.clone()));
                        }
                    }
                    AgentEvent::Done {
                        session_id: Some(session_id),
                        ..
                    } if !session_id.is_empty() => {
                        found = Some((session_id.clone(), current_cwd.clone()));
                    }
                    _ => {}
                }
            }
            found
        }
        let started = |id: &str, cwd: &str| AgentEvent::SessionStarted {
            harness: HarnessId::Mock,
            model: "m".into(),
            tools: vec![],
            cwd: cwd.into(),
            session_id: id.into(),
            assistant_message_id: "a".into(),
            chat_id: None,
            space_id: None,
        };
        let done = |id: Option<&str>| AgentEvent::Done {
            status: DoneStatus::Completed,
            result: None,
            error: None,
            session_id: id.map(Into::into),
        };
        let text = || AgentEvent::TextDelta { text: "t".into() };
        let dir = tempfile::tempdir().unwrap();
        let journal = RunJournal::open(dir.path()).unwrap();
        // Every sequence of up to 5 events drawn from this alphabet.
        let alphabet: Vec<Box<dyn Fn() -> AgentEvent>> = vec![
            Box::new(|| started("s1", "/one")),
            Box::new(|| started("", "/two")),
            Box::new(|| done(Some("d1"))),
            Box::new(|| done(Some(""))),
            Box::new(|| done(None)),
            Box::new(text),
        ];
        let mut cases = 0;
        let total = alphabet.len().pow(5) + alphabet.len().pow(4) + alphabet.len().pow(3);
        for n in 0..total {
            let len = if n < alphabet.len().pow(5) {
                5
            } else if n < alphabet.len().pow(5) + alphabet.len().pow(4) {
                4
            } else {
                3
            };
            let mut code = n;
            let events: Vec<AgentEvent> = (0..len)
                .map(|_| {
                    let event = alphabet[code % alphabet.len()]();
                    code /= alphabet.len();
                    event
                })
                .collect();
            let chat = format!("chat-{n}");
            for event in &events {
                journal.append(&chat, event).unwrap();
            }
            assert_eq!(
                harness_session_in_journal(&journal, &chat).unwrap(),
                forward(&events),
                "{events:?}"
            );
            cases += 1;
        }
        assert!(cases > 9000);
        assert_eq!(
            harness_session_in_journal(&journal, "missing").unwrap(),
            None
        );
    }

    #[test]
    fn full_tool_blobs_recover_from_the_latest_journal_result() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Arc::new(RunJournal::open(dir.path().join("journals")).unwrap());
        let old = AgentEvent::ToolResult {
            id: "call-1".into(),
            is_error: false,
            output: Some("old output".into()),
            exit_code: None,
            diff: None,
        };
        journal.append("chat-1", &old).unwrap();
        let diff = mast_proto::ToolDiff {
            path: "src/lib.rs".into(),
            old_text: Some("old\n".into()),
            new_text: "new\n".into(),
            unified_diff: None,
        };
        journal
            .append(
                "chat-1",
                &AgentEvent::ToolResult {
                    id: "call-1".into(),
                    is_error: false,
                    output: Some("latest output".into()),
                    exit_code: None,
                    diff: Some(diff.clone()),
                },
            )
            .unwrap();
        journal
            .append(
                "chat-1",
                &AgentEvent::Subagent {
                    parent_tool_use_id: "agent-1".into(),
                    event: Box::new(AgentEvent::ToolResult {
                        id: "wrapped-call".into(),
                        is_error: false,
                        output: Some("wrapped output".into()),
                        exit_code: None,
                        diff: Some(diff.clone()),
                    }),
                },
            )
            .unwrap();
        let sessions =
            SessionsEngine::new("host".into(), journal, Arc::new(HarnessRegistry::new()));

        assert_eq!(
            sessions
                .tool_blob_from_journal("chat-1", "call-1", false)
                .unwrap()
                .as_deref(),
            Some("latest output")
        );
        let encoded = sessions
            .tool_blob_from_journal("chat-1", "call-1", true)
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<mast_proto::ToolDiff>(&encoded).unwrap(),
            diff
        );
        assert_eq!(
            sessions
                .tool_blob_from_journal("chat-1", "wrapped-call", false)
                .unwrap()
                .as_deref(),
            Some("wrapped output")
        );
        assert!(
            sessions
                .tool_blob_from_journal("chat-1", "missing", false)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn skill_reads_accept_only_direct_skill_paths() {
        let home = std::path::Path::new("/home/test");
        let expected = home.join(".agents/skills/planner/SKILL.md");
        assert_eq!(skill_read_paths(&mast_proto::ToolCall::ReadFile { path: "~/.agents/skills/planner/SKILL.md".into() }, home), vec![expected.clone()]);
        assert_eq!(skill_read_paths(&mast_proto::ToolCall::Exec { command: "cat ~/.agents/skills/planner/SKILL.md".into() }, home), vec![expected]);
        assert!(skill_read_paths(&mast_proto::ToolCall::Exec { command: "cat ~/.agents/skills/planner/SKILL.md | head".into() }, home).is_empty());
        assert!(skill_read_paths(&mast_proto::ToolCall::ReadFile { path: "~/.agents/skills/../SKILL.md".into() }, home).is_empty());
    }

    #[tokio::test]
    async fn skill_notice_waits_for_delivery_and_preserves_slash_commands() {
        let dir = tempfile::tempdir().unwrap();
        let skill = dir.path().join("planner");
        std::fs::create_dir(&skill).unwrap();
        let path = skill.join("SKILL.md");
        std::fs::write(&path, "skill").unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let base = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        file.set_times(std::fs::FileTimes::new().set_modified(base)).unwrap();
        let journal = Arc::new(RunJournal::open(dir.path().join("journal")).unwrap());
        journal.record_skill_read("chat", &path).unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(base + std::time::Duration::from_secs(1))).unwrap();
        let (slash, changes) = prepare_skill_notices(&journal, "chat", "/compact");
        assert_eq!(slash, "/compact");
        assert!(changes.is_empty());
        let (prompt, changes) = prepare_skill_notices(&journal, "chat", "continue");
        assert!(prompt.starts_with("planner skill changed since you loaded it; re-read it."));
        let sessions = SessionsEngine::new("device".into(), journal.clone(), Arc::new(HarnessRegistry::new()));
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        drop(receiver);
        let (cancel, _) = watch::channel(false);
        let (engine_tx, _) = mpsc::unbounded_channel();
        lock(&sessions.inner.runs).insert("chat".into(), RunHandle {
            run_id: "run".into(), quota_account: None, steerable: true,
            runtime_config: RuntimeConfig::from_request(HarnessId::Mock, &request()),
            approval_tx: watch::channel(Default::default()).0,
            approval_requests: Arc::default(),
            steer_tx: sender, interrupt_token: CancellationToken::new(), cancel, engine_tx,
            pending_inputs: Arc::new(Mutex::new(HashMap::new())),
            routed_steers: std::collections::VecDeque::new(),
        });
        assert_eq!(sessions.steer("chat", "continue", None).await.unwrap(), SteerOutcome::NotSteerable);
        assert_eq!(prepare_skill_notices(&journal, "chat", "continue").1, changes);
        assert!(prompt.contains("planner skill changed"));
        acknowledge_skill_notices(&journal, "chat", &changes);
        assert_eq!(prepare_skill_notices(&journal, "chat", "continue").0, "continue");
    }

    #[test]
    fn live_answer_rejects_a_closed_harness_receiver() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Arc::new(RunJournal::open(dir.path().join("journal")).unwrap());
        let sessions = SessionsEngine::new("device".into(), journal, Arc::new(HarnessRegistry::new()));
        let (steer_tx, _steer_rx) = mpsc::channel(1);
        let (cancel, _cancel_rx) = watch::channel(false);
        let (engine_tx, mut engine_rx) = mpsc::unbounded_channel();
        let (reply_tx, reply_rx) = oneshot::channel();
        drop(reply_rx);
        let question = UserInputQuestion {
            id: "question".into(),
            header: "Confirm".into(),
            question: "Continue?".into(),
            options: vec!["Yes".into()],
            multi_select: false,
            allow_custom: false,
            permission: None,
            approval_scope: None,
            command_approval: None,
        };
        let pending_inputs = Arc::new(Mutex::new(HashMap::from([(
            "request".into(),
            (vec![question], reply_tx),
        )])));
        lock(&sessions.inner.runs).insert("chat".into(), RunHandle {
            run_id: "run".into(),
            quota_account: None,
            steerable: true,
            runtime_config: RuntimeConfig::from_request(HarnessId::Mock, &request()),
            approval_tx: watch::channel(Default::default()).0,
            approval_requests: Arc::default(),
            steer_tx,
            interrupt_token: CancellationToken::new(),
            cancel,
            engine_tx,
            pending_inputs,
            routed_steers: std::collections::VecDeque::new(),
        });
        let answer = UserInputAnswer { question_id: "question".into(), labels: vec!["Yes".into()] };
        assert!(!sessions.respond_live_input("chat", "request", vec![answer]).unwrap());
        assert!(!sessions.has_pending_input("chat", "request"));
        assert!(matches!(engine_rx.try_recv(), Ok(AgentEvent::InputResolved { request_id }) if request_id == "request"));
    }

    #[test]
    fn legacy_home_cwds_resolve_to_projectless_scratch() {
        let dir = tempfile::tempdir().unwrap();
        let journal = RunJournal::open(dir.path().join("journals")).unwrap();
        let home = crate::repos::home_dir();
        let expected = dir.path().join("projectless/chat-legacy-home");

        for cwd in [
            "~".to_string(),
            "~/".to_string(),
            home.to_string_lossy().into_owned(),
            home.join(".").to_string_lossy().into_owned(),
        ] {
            assert_eq!(
                resolve_run_cwd(&journal, "chat-legacy-home", &cwd).unwrap(),
                expected.to_string_lossy()
            );
        }
        assert!(expected.is_dir());
    }

    #[test]
    fn explicit_home_child_cwds_remain_projects() {
        let dir = tempfile::tempdir().unwrap();
        let journal = RunJournal::open(dir.path().join("journals")).unwrap();
        let home = crate::repos::home_dir();

        assert_eq!(
            resolve_run_cwd(&journal, "chat-project", "~/Projects/example").unwrap(),
            home.join("Projects/example").to_string_lossy()
        );
        let absolute = home.join("Projects/example").to_string_lossy().into_owned();
        assert_eq!(
            resolve_run_cwd(&journal, "chat-project", &absolute).unwrap(),
            absolute
        );
    }

    #[test]
    fn restart_marker_freshness_rejects_old_and_future_markers() {
        const HOUR: i64 = 60 * 60 * 1_000;
        let now = 20 * HOUR;
        assert!(super::restart_marker_is_fresh(now - HOUR, now, 12 * HOUR));
        assert!(!super::restart_marker_is_fresh(
            now - 13 * HOUR,
            now,
            12 * HOUR
        ));
        assert!(!super::restart_marker_is_fresh(now + HOUR, now, 12 * HOUR));
    }

    #[tokio::test]
    async fn explicit_stop_clears_a_restart_resume_marker() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Arc::new(RunJournal::open(dir.path().join("journals")).unwrap());
        journal.mark_graceful_restart("chat");
        let sessions = SessionsEngine::new(
            "host".into(),
            journal.clone(),
            Arc::new(HarnessRegistry::new()),
        );

        assert!(!sessions.interrupt("chat").await.unwrap());
        assert!(
            !journal.graceful_restart_marked("chat"),
            "an explicit Stop must never survive as restart work"
        );
    }

    #[test]
    fn cursors_missing_agent_is_a_rejected_resume_only_for_cursor() {
        use super::{
            cursor_agent_missing, resume_rejected_by,
            resume_rejection_retries_automatically as auto,
        };
        const ID: &str = "83bbdc02-c7e4-4855-abea-93a1816c0627";
        let gone = format!("cursor agent failed to start: Agent {ID} not found");
        let resumed = Some(ID);
        let claude_style = "No conversation found with session ID";
        assert!(cursor_agent_missing(&gone, resumed));
        assert!(cursor_agent_missing(
            &format!("Agent {} not found [code=NOT_FOUND, requestId=r-1]", ID.to_uppercase()),
            resumed
        ));
        assert!(resume_rejected_by(HarnessId::Cursor, &gone, resumed));
        assert!(auto(HarnessId::Cursor, &gone, resumed));
        // Another harness keeps its own markers and its manual-retry policy.
        assert!(!resume_rejected_by(HarnessId::ClaudeCode, &gone, resumed));
        assert!(!auto(HarnessId::ClaudeCode, &gone, resumed));
        assert!(resume_rejected_by(HarnessId::ClaudeCode, claude_style, resumed));
        assert!(!auto(HarnessId::Cursor, claude_style, resumed));
        // Only the agent this run resumed counts, and only when it resumed one.
        assert!(!cursor_agent_missing(&gone, None));
        assert!(!cursor_agent_missing(&gone, Some("")));
        assert!(!cursor_agent_missing(&gone, Some("another-agent-id")));
        // Other failures are not a missing agent: the id stays.
        for other in [
            "cursor agent failed to start: model gpt-9 not found",
            "cursor agent failed to start: network unreachable",
            "cursor agent binary not found",
            "subagent x not found",
            "Cursor is not connected: connect it in Settings",
            "Cursor conversation storage is missing; restore its state directory before resuming.",
            "agent not found",
        ] {
            assert!(!cursor_agent_missing(other, resumed), "{other}");
        }
    }

    #[test]
    fn cursor_without_a_session_id_retains_only_preceding_user_messages() {
        let doc = mast_doc::SessionDoc::init("cursor-unstarted").unwrap();
        for (id, role, text) in [
            (
                "u1",
                mast_doc::MessageRole::User,
                "first interrupted request",
            ),
            ("a1", mast_doc::MessageRole::Assistant, "partial output"),
            ("u2", mast_doc::MessageRole::User, "current request"),
            ("u3", mast_doc::MessageRole::User, "future pending request"),
        ] {
            doc.push_message(&mast_doc::SessionMessageEntry {
                id: id.into(),
                role,
                parts: vec![mast_doc::MessagePart::Text {
                    id: format!("{id}-text"),
                    text: text.into(),
                }],
                created_at: 0,
                device_id: "test".into(),
                status: None,
                continuation_of: None,
            })
            .unwrap();
        }
        assert_eq!(
            super::cursor_unstarted_history(&doc, "u1", "first interrupted request", false, None)
                .unwrap(),
            "first interrupted request"
        );
        let prompt = super::cursor_unstarted_history(&doc, "u2", "current request", false, None).unwrap();
        assert!(prompt.contains("first interrupted request"));
        assert!(prompt.contains("current request"));
        assert!(!prompt.contains("partial output"));
        assert!(!prompt.contains("future pending request"));
        assert!(prompt.contains("do not rerun prior tools or side effects"));
        assert_eq!(
            super::cursor_unstarted_history(&doc, "u2", "current request", true, None).unwrap(),
            "current request",
            "content from the preceding turn is already in the native session"
        );
        assert!(
            super::cursor_unstarted_history(&doc, "u3", "future pending request", true, None)
                .unwrap()
                .contains("current request"),
            "an unacknowledged prompt after an older checkpoint must survive"
        );
        assert_eq!(doc.read_entries().unwrap().len(), 4);
    }

    #[test]
    fn discarded_recovery_is_excluded_from_fresh_and_resumed_cursor_history() {
        use mast_doc::{MessagePart, MessageRole, QueuedMessage, QueueDeliveryGate, SessionDoc, SessionMessageEntry};

        let doc = SessionDoc::init("chat").unwrap();
        for (id, text) in [("discarded", "private discarded text"), ("new", "new unrelated turn")] {
            doc.push_message(&SessionMessageEntry {
                id: id.into(), role: MessageRole::User,
                parts: vec![MessagePart::Text { id: "t0".into(), text: text.into() }],
                status: Some(mast_doc::MessageStatus::Complete),
                created_at: 0, device_id: "test".into(), continuation_of: None,
            }).unwrap();
        }
        let mut row = QueuedMessage::new("discarded", "private discarded text", "test");
        row.delivery_gate = Some(QueueDeliveryGate::ReviewRequired {
            previous_lease_id: "recovery".into(), owner_device_id: "test".into(),
            since_ms: 0, base_text_hash: "hash".into(),
        });
        doc.restore_queued_for_review(0, &row, None, false).unwrap();
        assert!(doc.remove_queued("discarded").unwrap());
        let raw = loro::LoroDoc::new();
        raw.import(&doc.export_snapshot().unwrap()).unwrap();
        let reopened = SessionDoc::from_doc(raw);
        for resumed in [false, true] {
            assert_eq!(
                super::cursor_unstarted_history(&reopened, "new", "new unrelated turn", resumed, None).unwrap(),
                "new unrelated turn",
            );
        }
        assert_eq!(reopened.read_entries().unwrap()[0].role, MessageRole::System);
    }

    use super::{RuntimeConfig, subagent_doc_id};
    use mast_proto::{HarnessId, RunRequest, SandboxLevel};

    #[tokio::test]
    async fn generated_image_failure_is_sanitized_even_inside_subagents() {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let sessions = SessionsEngine::new(
            "host".into(),
            Arc::new(RunJournal::open(dir.path().join("journals")).unwrap()),
            Arc::new(HarnessRegistry::new()),
        );
        let source = "/outside/private/source.png";
        let event = AgentEvent::Subagent {
            parent_tool_use_id: "child".into(),
            event: Box::new(AgentEvent::GeneratedImage {
                id: "i:image".into(),
                path: source.into(),
                name: "secret".into(),
                mime_type: "bad".into(),
            }),
        };
        let events = sessions
            .inner
            .prepare_generated_image("chat", event, &mut std::collections::HashSet::new())
            .await;
        assert_eq!(events.len(), 2);
        let mut parts = vec![];
        fold_event_into_parts(
            &mut parts,
            &AgentEvent::ToolCall {
                id: "i".into(),
                call: mast_proto::ToolCall::Unknown {
                    name: "Generate image".into(),
                    input: None,
                },
            },
        );
        for event in &events {
            sessions.inner.publish("chat", event);
            let AgentEvent::Subagent {
                parent_tool_use_id,
                event,
            } = event
            else {
                panic!("lost owner")
            };
            assert_eq!(parent_tool_use_id, "child");
            fold_event_into_parts(&mut parts, event);
        }
        assert!(matches!(
            parts[0],
            MessagePart::Tool {
                is_error: true,
                resolved: true,
                ..
            }
        ));
        assert!(matches!(parts[1], MessagePart::Error { .. }));
        let journal =
            serde_json::to_string(&sessions.inner.journal.replay("chat", 0).unwrap()).unwrap();
        assert!(!journal.contains(source));
        assert!(!journal.contains("secret"));
    }

    fn request() -> RunRequest {
        RunRequest {
            origin: Default::default(),
            scheduled_task: None, scheduled_notion_writes: None, approval_rules: false,
            prompt: "first".into(),
            harness: None,
            model: Some("grok-4.6".into()),
            reasoning: Some(mast_proto::ReasoningLevel::High),
            model_options: serde_json::Map::new(),
            cwd: "/tmp".into(),
            sandbox: SandboxLevel::WorkspaceWrite,
            auto_approve: true,
            resume: None,
            fork_from: None,
            attachments: Vec::new(),
            worktree: None,
            instructions: None,
        }
    }

    #[test]
    fn live_routing_requires_the_same_runtime_configuration() {
        let initial = request();
        let config = RuntimeConfig::from_request(HarnessId::Grok, &initial);

        let mut follow_up = initial.clone();
        follow_up.prompt = "second".into();
        follow_up.resume = Some("session-1".into());
        assert!(config.can_route(HarnessId::Grok, &follow_up));

        follow_up.model = Some("grok-4.5".into());
        assert!(!config.can_route(HarnessId::Grok, &follow_up));
        follow_up.model = initial.model.clone();

        follow_up.reasoning = Some(mast_proto::ReasoningLevel::Medium);
        assert!(!config.can_route(HarnessId::Grok, &follow_up));
        follow_up.reasoning = initial.reasoning;

        follow_up.attachments.push("/tmp/image.png".into());
        assert!(!config.can_route(HarnessId::Grok, &follow_up));
    }

    #[test]
    fn clean_tool_ids_ride_verbatim_and_fit_id_re() {
        let id = subagent_doc_id("chat-abc123", "toolu_01EjFLnNhCiMR2PBNKcVvkT");
        assert_eq!(id, "chat-abc123--sub--toolu_01EjFLnNhCiMR2PBNKcVvkT");
        assert!(id.len() <= 128);
        assert!(
            id.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        );
    }

    #[test]
    fn unclean_or_oversized_ids_hash_deterministically() {
        let dirty = subagent_doc_id("chat", "call/with:odd chars");
        assert!(
            dirty
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
            "{dirty}"
        );
        assert_eq!(dirty, subagent_doc_id("chat", "call/with:odd chars"));
        let long_chat = "c".repeat(100);
        let long = subagent_doc_id(&long_chat, &"t".repeat(64));
        assert!(long.len() <= 128, "{}", long.len());
        // Distinct inputs stay distinct.
        assert_ne!(
            subagent_doc_id("chat", "a:b"),
            subagent_doc_id("chat", "a:c")
        );
    }
}

#[cfg(test)]
mod token_usage_routing_tests {
    use super::*;
    #[test]
    fn private_usage_is_persisted_only_in_its_ledger() {
        let dir=tempfile::tempdir().unwrap();
        let journal=Arc::new(RunJournal::open(dir.path().join("journals")).unwrap());
        let sessions=SessionsEngine::new("device".into(),journal.clone(),Arc::new(HarnessRegistry::new()));
        let usage=crate::token_usage::TokenUsage::open(dir.path()).unwrap();
        let request:RunRequest=serde_json::from_value(serde_json::json!({"prompt":"test","cwd":dir.path(),"sandbox":"read-only","attachments":[]})).unwrap();
        usage.begin("chat","run",&request,"Conversation");sessions.set_token_usage(usage.clone());
        let event=AgentEvent::UsageMeasurement{measurement:mast_proto::token_usage::UsageMeasurement{id:"private".into(),model:Some("model".into()),scope:"turn".into(),counts:mast_proto::token_usage::TokenCounts{input:10,output:2,..Default::default()}}};
        assert_eq!(sessions.inner.publish("chat",&event),0);
        assert!(journal.replay("chat",0).unwrap().is_empty());
        assert!(lock(&sessions.inner.hubs).is_empty());
        assert_eq!(usage.snapshot(&Default::default()).unwrap().total,12);
    }
}

#[cfg(test)]
mod session_publication_bench {
    use super::*;
    include!("../tests/session_publication_bench.rs");
    session_publication_benchmark!();
}

/// Cap on the run result a follow-up's first turn carries.
const FOLLOWUP_RESULT_CAP: usize = 8_000;

/// The seed a follow-up chat's first turn gets ahead of the user's words.
pub fn followup_seed_text(task: &str, run_id: &str, result: Option<&str>) -> String {
    let mut out = format!(
        "This conversation follows up on a finished run of the scheduled task \"{task}\" \
         (run chat {run_id}). You have the run's final result below, not its full transcript; \
         read the run chat if you need more.\n\n"
    );
    match result {
        Some(result) => {
            let mut end = result.len().min(FOLLOWUP_RESULT_CAP);
            while !result.is_char_boundary(end) {
                end -= 1;
            }
            out.push_str("Final result:\n");
            out.push_str(&result[..end]);
            if end < result.len() {
                out.push_str("\n[result truncated]");
            }
        }
        None => out.push_str("The run left no final message."),
    }
    out.push_str("\n\n---\n\n");
    out
}

/// Set the worker flag from engine state alone. Any value already on the
/// injection is removed first, so no caller, client or user environment can set
/// or spoof it: the flag is present exactly when `is_worker`.
fn stamp_worker_flag(injection: &mut AgentToolsInjection, is_worker: bool) {
    let key = mast_harness::account_home::WORKER_SCRUB_ENV;
    injection.env.remove(key);
    if is_worker {
        injection.env.insert(key.into(), "1".into());
    }
}

/// The worker decision behind the P12 environment scrub (see
/// `Sessions::is_task_worker_chat`). Only a plain child chat with a leaf-task
/// role is classified as a worker; parentless chats are exempt from the scrub.
fn is_task_worker(
    has_parent: bool,
    has_standing_role: bool,
    admin_or_assistant: bool,
    assigned_role: Option<mast_proto::AgentRoleProfile>,
) -> bool {
    has_parent
        && !has_standing_role
        && !admin_or_assistant
        && assigned_role == Some(mast_proto::AgentRoleProfile::Worker)
}

/// The lean tool policy for an autonomous child run, or `None` to keep the harness's defaults.
fn launch_tool_policy_for(
    has_parent: bool,
    spec: Option<mast_proto::WorkItemTaskSpec>,
) -> Option<mast_harness::agent_tools::LaunchToolPolicy> {
    let spec = spec.filter(|spec| has_parent && spec.required_report && spec.claude_restrict_tools != Some(false))?;
    Some(mast_harness::agent_tools::LaunchToolPolicy { extra_tools: spec.extra_tools })
}

fn isolates_claude_settings(
    has_parent: bool,
    spec: Option<&mast_proto::WorkItemTaskSpec>,
    launch_role: Option<&str>,
) -> bool {
    has_parent && spec.is_some_and(|spec| {
        spec.required_report
            && spec.task_class.role != mast_proto::TaskRole::Reviewer
            && launch_role != Some("reviewer")
    })
}

fn claude_worker_setting_sources(
    root: Option<&std::path::Path>,
) -> Vec<mast_proto::context_profile::SettingsSource> {
    use mast_proto::context_profile::SettingsSource;
    use std::io::Read as _;

    let defaults = || vec![SettingsSource::Project, SettingsSource::Local];
    let Some(root) = root else { return defaults() };
    let path = root.join(".mast/settings.json");
    let read = || -> anyhow::Result<Option<Vec<SettingsSource>>> {
        let mut bytes = Vec::new();
        std::fs::File::open(&path)?
            .take(crate::context_profile::MAX_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        anyhow::ensure!(bytes.len() <= crate::context_profile::MAX_FILE_BYTES, "Space settings exceed size limit");
        let settings: serde_json::Value = serde_json::from_slice(&bytes)?;
        settings.pointer("/claude/workerSettingSources")
            .map(|value| serde_json::from_value(value.clone()).map_err(Into::into))
            .transpose()
    };
    match read() {
        Ok(Some(sources)) => return sources,
        Ok(None) => {}
        Err(error) => {
            if !error.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
                tracing::warn!(path = %path.display(), "ignoring invalid Claude Space settings");
            }
        }
    }
    defaults()
}

fn autonomous_launch_role(
    has_parent: bool,
    spec: Option<&mast_proto::WorkItemTaskSpec>,
    launch_role: Option<&str>,
) -> Option<mast_proto::LaunchRole> {
    use mast_proto::{LaunchRole, TaskRole};
    let spec = spec.filter(|spec| has_parent && spec.required_report)?;
    Some(match launch_role {
        Some("reviewer") => LaunchRole::Reviewer,
        Some("verifier") => LaunchRole::Verifier,
        Some("lead" | "manager" | "coordinator") => LaunchRole::Coordinator,
        _ => match spec.task_class.role {
            TaskRole::Reviewer => LaunchRole::Reviewer,
            TaskRole::SpecAuditor => LaunchRole::Verifier,
            TaskRole::LeadIntegrator | TaskRole::ArchitectPlanner => LaunchRole::Coordinator,
            TaskRole::Implementer | TaskRole::TestAuthor | TaskRole::DocWriter => LaunchRole::Worker,
        },
    })
}

#[cfg(test)]
mod launch_tool_policy_tests {
    use super::{autonomous_launch_role, claude_worker_setting_sources, isolates_claude_settings, launch_tool_policy_for};
    use mast_proto::{LaunchRole, TaskRole, WorkItemTaskSpec};

    fn spec(role: TaskRole) -> WorkItemTaskSpec {
        let mut spec = WorkItemTaskSpec { required_report: true, extra_tools: vec!["Skill".into()], ..Default::default() };
        spec.task_class.role = role;
        spec
    }

    #[test]
    fn the_policy_carries_the_task_spec_extra_tools() {
        assert_eq!(launch_tool_policy_for(true, Some(spec(TaskRole::Implementer))).unwrap().extra_tools, ["Skill"]);
    }

    #[test]
    fn claude_isolation_exempts_reviewers_and_interactive_chats() {
        let mut worker = spec(TaskRole::Implementer);
        worker.claude_restrict_tools = Some(false);
        assert!(isolates_claude_settings(true, Some(&worker), None));
        assert!(!isolates_claude_settings(false, Some(&worker), None));
        assert!(!isolates_claude_settings(true, Some(&worker), Some("reviewer")));
        assert!(!isolates_claude_settings(true, Some(&spec(TaskRole::Reviewer)), None));
        worker.required_report = false;
        assert!(!isolates_claude_settings(true, Some(&worker), None));
    }

    #[test]
    fn claude_space_settings_restore_user_sources() {
        use mast_proto::context_profile::SettingsSource::{Local, Project, User};
        let space = tempfile::tempdir().unwrap();
        let mast = space.path().join(".mast");
        std::fs::create_dir(&mast).unwrap();
        let settings = mast.join("settings.json");
        assert_eq!(claude_worker_setting_sources(None), [Project, Local]);
        assert_eq!(claude_worker_setting_sources(Some(space.path())), [Project, Local]);
        std::fs::write(&settings, r#"{"claude":{"workerSettingSources":["user","project","local"]}}"#).unwrap();
        assert_eq!(claude_worker_setting_sources(Some(space.path())), [User, Project, Local]);
        std::fs::write(&settings, r#"{"claude":{"workerSettingSources":["invalid"]}}"#).unwrap();
        assert_eq!(claude_worker_setting_sources(Some(space.path())), [Project, Local]);
    }

    #[test]
    fn opt_out_missing_report_or_no_parent_keep_harness_defaults() {
        let mut opted_out = spec(TaskRole::Implementer);
        opted_out.claude_restrict_tools = Some(false);
        assert_eq!(autonomous_launch_role(true, Some(&opted_out), None), Some(LaunchRole::Worker));
        assert!(launch_tool_policy_for(true, Some(opted_out)).is_none());
        let mut no_report = spec(TaskRole::Implementer);
        no_report.required_report = false;
        assert!(launch_tool_policy_for(true, Some(no_report)).is_none());
        assert!(launch_tool_policy_for(false, Some(spec(TaskRole::Implementer))).is_none());
        assert!(launch_tool_policy_for(true, None).is_none());
    }
}

#[cfg(test)]
mod worker_scrub_tests {
    use super::{is_task_worker, stamp_worker_flag};
    use mast_harness::AgentToolsInjection;
    use mast_harness::account_home::WORKER_SCRUB_ENV;
    use mast_proto::AgentRoleProfile::{Admin, Lead, Manager, Verifier, Worker};

    #[test]
    fn only_a_plain_child_worker_is_flagged_for_the_environment_scrub() {
        // (parent, standing role, admin/assistant, assigned role) -> flagged
        for (case, args, flagged) in [
            ("task worker", (true, false, false, Some(Worker)), true),
            ("interactive chat, no parent", (false, false, false, Some(Worker)), false),
            ("Manager", (false, true, false, Some(Manager)), false),
            ("Lead with a parent", (true, true, false, Some(Lead)), false),
            ("standing role beats a worker spec", (true, true, false, Some(Worker)), false),
            ("Verifier", (true, false, false, Some(Verifier)), false),
            ("admin grant or assistant", (true, false, true, Some(Worker)), false),
            ("admin role", (true, false, false, Some(Admin)), false),
            ("child with no task spec", (true, false, false, None), false),
        ] {
            assert_eq!(is_task_worker(args.0, args.1, args.2, args.3), flagged, "{case}");
        }
    }

    fn injection(preset: Option<&str>) -> AgentToolsInjection {
        AgentToolsInjection {
            claude_worker_setting_sources: None,
            tool_policy: None,
            autonomous_leaf: false,
            keep_user_mast_servers: true,
            server_name: "mast-agent".into(),
            command: "/bin/true".into(),
            args: Vec::new(),
            env: [("MAST_AGENT_TOKEN".to_owned(), "zat_synthetic".to_owned())]
                .into_iter()
                .chain(preset.map(|v| (WORKER_SCRUB_ENV.to_owned(), v.to_owned())))
                .collect(),
        }
    }

    #[test]
    fn the_flag_is_set_from_engine_state_and_cannot_be_spoofed() {
        // A worker gets exactly "1".
        for preset in [None, Some("1"), Some("0"), Some("spoofed")] {
            let mut tools = injection(preset);
            stamp_worker_flag(&mut tools, true);
            assert_eq!(tools.env.get(WORKER_SCRUB_ENV).map(String::as_str), Some("1"));
        }
        // Anyone else never carries it, even if something pre-set it.
        for preset in [None, Some("1"), Some("true")] {
            let mut tools = injection(preset);
            stamp_worker_flag(&mut tools, false);
            assert!(!tools.env.contains_key(WORKER_SCRUB_ENV), "{preset:?}");
        }
        // Nothing else on the injection changes.
        let mut tools = injection(Some("1"));
        stamp_worker_flag(&mut tools, false);
        assert_eq!(tools.env.len(), 1);
        assert_eq!(tools.env["MAST_AGENT_TOKEN"], "zat_synthetic");
    }
}
