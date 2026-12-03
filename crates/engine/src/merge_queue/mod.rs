//! Durable per-project merge queue (`merge-queue.sqlite3`, W3-T5).
//!
//! A worker's tested commit becomes a [`LandRequest`]. Requests for one
//! `(repository, target ref)` land one at a time:
//!
//! 1. **Early conflict check** on submit: `git merge-tree --write-tree` of the
//!    tested commit against the current target. It touches no worktree.
//! 2. **Prepare**: merge the tested commit onto the target in a scratch
//!    worktree the queue owns, fold the changelog fragment into that same merge
//!    commit ([`changelog`]), save the commit on the request, and enqueue the
//!    build through [`BuildJobs::enqueue`] under an operation id derived from
//!    it, so a crash never leaves a second, untracked build. The commit that is
//!    built is the commit that lands.
//! 3. **Build**: wait for the job to reach a terminal state.
//! 4. **Review**: wait for an approving [`ReviewVerdict`].
//! 5. **Land**: `git update-ref <target> <candidate> <expected old>`. If the
//!    target moved, the request goes back to the queue and is merged and built
//!    again; the ref is never overwritten.
//!
//! A failed step leaves the target ref untouched and records why on the
//! request. The queue refuses to move a ref that is checked out in any
//! worktree, including one paused in a rebase or bisect (it would leave that
//! checkout stale), and waits until it is free. A checkout made between that
//! check and the ref update is not detected.
//!
//! The pipeline is a state machine: [`MergeQueue::tick`] makes whatever
//! progress is possible and returns; it never sleeps. Calls block on git and
//! SQLite, so async callers use `spawn_blocking`. One engine owns a queue.
//!
//! [`MergeQueue::landed`] is the "landed" signal that ends
//! `QueueWaitReason::NotLanded` (the work queue reads it). Every terminal
//! transition also hands a typed [`terminal::TerminalResult`] to the installed
//! [`terminal::TerminalSink`]: see [`terminal`] for the contract.
//!
//! Trust: the caller supplies `build.argv` already validated against the
//! approval rules (or sets `awaiting_approval`), and is the one that decides
//! whose verdict to record.

pub mod autoland;
pub mod host;
pub mod changelog;
pub mod completion;
mod git;
mod store;
pub mod terminal;
use terminal::{BuildProvenance, RetryCause, SavedRetry, SavedTerminal, SavedVerdict};

use crate::build_jobs::{BuildJobError, BuildJobs, JobState, NewJob};
use crate::review_dispatch::ReviewerChoice;
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};
use terminal::{
    InfraKind, ReviewerProvenance, RoutingProvenance, SLOW_SINK, TerminalOutcome, TerminalResult,
    TerminalSink,
};

/// Times a request is re-merged because the target moved before it fails.
pub const MAX_ATTEMPTS: u32 = 5;
/// Most doc deltas one request carries.
const MAX_DOC_DELTAS: usize = 32;
/// Longest doc delta note and review summary kept, in bytes.
const MAX_NOTE_BYTES: usize = 4096;
/// Transitions one lane may make in one [`MergeQueue::tick`].
const MAX_STEPS_PER_TICK: usize = 8;
const SCRATCH_DIR: &str = "merge-queue-worktrees";
const PIN_INTENT_PREFIX: &str = "tested-pin-intent-";
const PIN_LOCK_FILE: &str = "tested-pin-intents.lock";
const REF_PREFIX: &str = "refs/mast/merge-queue";

#[derive(Debug, thiserror::Error)]
pub enum MergeQueueError {
    #[error("merge queue store: {0}")]
    Store(String),
    #[error("merge queue: {0}")]
    Git(String),
    #[error("no such land request: {0}")]
    NotFound(String),
    #[error("{0}")]
    Invalid(String),
}

impl From<MergeQueueError> for crate::EngineError {
    fn from(error: MergeQueueError) -> Self {
        crate::EngineError::Other(error.to_string())
    }
}

/// A note for a shared document the worker may not edit itself. The queue
/// carries it to the [`LandedRecord`]; it does not edit the document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DocDelta {
    pub path: String,
    pub note: String,
}

/// How the merged tree is built and tested.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildSpec {
    pub argv: Vec<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// No approval rule matched `argv`: the job waits for approval.
    #[serde(default)]
    pub awaiting_approval: bool,
}

/// Who the build job belongs to. Taken from the agent token, never from input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildOwner {
    pub chat_id: String,
    pub space_id: String,
    pub device_id: String,
}

/// What a caller hands to [`MergeQueue::submit`].
#[derive(Debug, Clone)]
pub struct NewLandRequest {
    /// Any checkout of the repository.
    pub repo: PathBuf,
    pub project_id: String,
    pub work_item_id: String,
    /// The worker's branch. Informational: only `tested_sha` is merged.
    pub branch: String,
    pub tested_sha: String,
    /// What the work started from. A `mast/int/...` target that does not exist
    /// yet is created from it.
    pub base_ref: String,
    /// `main` or `mast/int/<project>/<lead>`, with or without `refs/heads/`.
    pub target_ref: String,
    pub changelog_fragment: Option<String>,
    pub doc_deltas: Vec<DocDelta>,
    pub build: BuildSpec,
    pub owner: BuildOwner,
    /// Which model did the work, for the [`TerminalResult`]. `None` leaves the
    /// result unattributed (and so not scoreable).
    pub routing: Option<RoutingProvenance>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LandState {
    Queued,
    Building,
    AwaitingReview,
    Landed,
    /// The tested commit does not merge into the target.
    Conflicted,
    /// Preparing, building or advancing the ref failed.
    Failed,
    /// The review rejected the change.
    Rejected,
    Cancelled,
}

impl LandState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Building => "building",
            Self::AwaitingReview => "awaiting_review",
            Self::Landed => "landed",
            Self::Conflicted => "conflicted",
            Self::Failed => "failed",
            Self::Rejected => "rejected",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Queued | Self::Building | Self::AwaitingReview)
    }
}

/// The result of merging a request against the target as it was then.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictCheck {
    pub target_sha: String,
    /// Conflicting paths; empty means the merge is clean.
    pub paths: Vec<String>,
}

impl ConflictCheck {
    pub fn is_clean(&self) -> bool {
        self.paths.is_empty()
    }
}

/// A reviewer's answer about one commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewVerdict {
    pub approved: bool,
    /// The tested commit, or the request's current merge commit.
    pub reviewed_sha: String,
    pub reviewer_chat_id: String,
    pub summary: String,
}

/// One land request and where it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LandRequest {
    pub id: String,
    pub seq: i64,
    /// The repository's canonical common git directory.
    pub repo: String,
    pub project_id: String,
    pub work_item_id: String,
    pub branch: String,
    /// Full id of the tested commit.
    pub tested_sha: String,
    pub base_ref: String,
    /// Full ref name.
    pub target_ref: String,
    pub changelog_fragment: Option<String>,
    pub doc_deltas: Vec<DocDelta>,
    pub build: BuildSpec,
    pub owner: BuildOwner,
    /// Which model did the work; see [`NewLandRequest::routing`].
    #[serde(default)]
    pub routing: Option<RoutingProvenance>,
    /// The target ref has been seen to exist, so it is never created again.
    #[serde(default)]
    pub target_existed: bool,
    pub state: LandState,
    /// Why the request ended, was requeued, or is waiting.
    pub reason: Option<String>,
    pub conflict_check: Option<ConflictCheck>,
    /// The target commit the merge commit sits on.
    pub expected_target: Option<String>,
    /// The target ref did not exist when the merge was made.
    #[serde(default)]
    pub creates_target: bool,
    /// The merge commit being built, reviewed and landed.
    pub candidate_sha: Option<String>,
    pub build_job_id: Option<String>,
    /// Counts the merge commits given up. It is part of the build's operation
    /// id, so even an identical commit made again gets a new job.
    #[serde(default)]
    pub generation: u32,
    /// The saved merge commit is being given up and its build was asked to
    /// stop. Neither is used again, even if the target moves back.
    #[serde(default)]
    pub discarding: bool,
    pub reviewer: Option<ReviewerChoice>,
    pub verdict: Option<ReviewVerdict>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) terminal: Option<SavedTerminal>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) saved_verdicts: Vec<SavedVerdict>,
    /// The operation that created this attempt. Later adoption of a manual
    /// request does not rewrite the origin of that request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) completion_operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) retry: Option<SavedRetry>,
    /// Submitted by an automatic completion, so the auto-landing driver may
    /// step it and its guards apply. Only the completion path sets it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto: bool,
    /// Times the request was requeued because the target moved.
    pub attempts: u32,
    pub created_at: i64,
    pub updated_at: i64,
}

impl LandRequest {
    fn reviewer_provenance(&self, chat_id: Option<String>) -> Option<ReviewerProvenance> {
        self.reviewer.as_ref().map(|choice| ReviewerProvenance {
            harness: choice.harness,
            model: choice.model.clone(),
            effort: None,
            cross_family: choice.is_cross_family(),
            chat_id,
        })
    }

    pub(crate) fn terminal_result(&self) -> Option<TerminalResult> {
        let terminal = self.terminal.as_ref()?;
        Some(TerminalResult {
            attempt_id: self.id.clone(),
            implementing_chat_id: self.owner.chat_id.clone(),
            work_item_id: self.work_item_id.clone(),
            project_id: self.project_id.clone(),
            tested_sha: self.tested_sha.clone(),
            landed_sha: terminal.landed_sha.clone(),
            outcome: terminal.outcome,
            reason: self.reason.clone(),
            routing: self.routing.clone(),
            reviewer: self.reviewer_provenance(
                self.verdict.as_ref().map(|v| v.reviewer_chat_id.clone()),
            ),
        })
    }

    fn save_terminal(&mut self, outcome: TerminalOutcome, landed_sha: Option<String>) {
        self.terminal = Some(SavedTerminal {
            outcome,
            landed_sha,
            build: BuildProvenance::current(),
            operation_id: self.completion_operation_id.clone(),
            device_id: Some(&self.owner.device_id)
                .filter(|id| !id.is_empty())
                .cloned(),
        });
    }

    fn save_verdict(&mut self, verdict: &ReviewVerdict) {
        if self.saved_verdicts.iter().any(|saved| {
            saved.reviewer_chat_id == verdict.reviewer_chat_id
                && saved.reviewed_sha == verdict.reviewed_sha
        }) {
            return;
        }
        self.saved_verdicts.push(SavedVerdict {
            reviewed_sha: verdict.reviewed_sha.clone(),
            reviewer_chat_id: verdict.reviewer_chat_id.clone(),
            approved: verdict.approved,
            at: now_ms(),
            reviewer: self.reviewer_provenance(Some(verdict.reviewer_chat_id.clone())),
            build: BuildProvenance::current(),
        });
    }
}

/// A work item's change reached a target ref.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LandedRecord {
    pub request_id: String,
    pub project_id: String,
    pub work_item_id: String,
    pub repo: String,
    pub target_ref: String,
    pub tested_sha: String,
    pub landed_sha: String,
    /// Notes still to be applied to shared documents.
    pub doc_deltas: Vec<DocDelta>,
    pub landed_at: i64,
}

/// What one [`MergeQueue::step`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    /// The lane has no unfinished request.
    Idle,
    /// The lane's request cannot move until something outside the queue does.
    Waiting { request_id: String, reason: String },
    /// The request changed state.
    Advanced {
        request_id: String,
        state: LandState,
    },
}

#[derive(Clone)]
pub struct MergeQueue {
    inner: Arc<Inner>,
}

struct Inner {
    root: PathBuf,
    store: store::Store,
    builds: BuildJobs,
    /// Serializes every change, so a verdict or a cancel never races a step.
    changes: Mutex<Changes>,
    /// Called after each landing is saved.
    land_hook: Mutex<Option<LandHook>>,
    /// Called inside each landing's critical section, before it is saved.
    land_marker: Mutex<Option<Arc<dyn LandMarker>>>,
    /// Called once per terminal transition; see [`terminal`].
    terminal_sink: Mutex<Option<Arc<dyn TerminalSink>>>,
    model_fit_sink: Mutex<Option<tokio::sync::mpsc::UnboundedSender<LandRequest>>>,
    /// Set while a [`MergeQueue::tick`] runs, so an overlapping tick does nothing.
    ticking: std::sync::atomic::AtomicBool,
    /// The registry-backed checks and the Manager notice for auto-landing.
    policy: Mutex<Option<Arc<dyn autoland::AutolandPolicy>>>,
    /// Wakes the auto-landing driver when a lane is armed.
    arm_wake: tokio::sync::Notify,
    /// Counts landings, so a watcher wakes on each one.
    landings: tokio::sync::watch::Sender<u64>,
}

#[derive(Default)]
struct Changes {
    pending: VecDeque<Pending>,
    draining: bool,
}

/// What [`MergeQueue::cancel_checked`] did. Additive: [`MergeQueue::cancel`] is unchanged.
#[derive(Debug, Clone, PartialEq)]
pub enum CancelOutcome {
    Cancelled(LandRequest),
    /// The change is already in the target; nothing was changed.
    AlreadyLanded(LandRequest),
}

/// A notification waiting for the change lock to be released.
#[allow(clippy::large_enum_variant)] // short-lived in-process value; boxing only reshapes construction and matches
enum Pending {
    Terminal(TerminalResult),
    ModelFit(Box<LandRequest>),
    Landed(Box<(LandRequest, LandedRecord)>),
}

/// The change lock also protects the notification FIFO. A drainer can only
/// take a notification after the mutation that queued it releases this lock.
struct ChangeGuard<'a> {
    queue: &'a MergeQueue,
    lock: Option<MutexGuard<'a, Changes>>,
}

impl ChangeGuard<'_> {
    fn push(&mut self, item: Pending) {
        self.lock.as_mut().unwrap().pending.push_back(item);
    }
}

impl Drop for ChangeGuard<'_> {
    fn drop(&mut self) {
        let mut changes = self.lock.take().unwrap();
        if changes.draining || changes.pending.is_empty() || std::thread::panicking() {
            return;
        }
        changes.draining = true;
        drop(changes);
        self.queue.deliver();
    }
}

/// Runs after a landing is recorded and its change lock is released, in commit
/// order. It may call back into the queue. A hook cannot fail the land.
pub type LandHook = Arc<dyn Fn(&LandRequest, &LandedRecord) + Send + Sync>;

/// Told of a land inside `mark_landed`, before the land is saved, so a gate
/// can treat the project as "a land is still being processed" from the first
/// moment the land can be seen. `unmark` undoes it when the save fails. Both
/// must be cheap: no git, no waiting.
pub trait LandMarker: Send + Sync {
    fn mark(&self, landing: &LandedRecord);
    fn unmark(&self, landing: &LandedRecord);
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn invalid(message: impl Into<String>) -> MergeQueueError {
    MergeQueueError::Invalid(message.into())
}

fn cut(text: &str, max: usize) -> String {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// A work item id is used in file and ref names.
fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Whether a landing on `target_ref` is a landing for the work queue of
/// `project_id`: one on `main`, or on an integration branch of that project
/// (`mast/int/<project_id>/<lead>`). A landing on another project's integration
/// branch is not.
pub fn lands_for_project(target_ref: &str, project_id: &str) -> bool {
    let short = target_ref.strip_prefix("refs/heads/").unwrap_or(target_ref);
    short == "main"
        || short
            .strip_prefix("mast/int/")
            .and_then(|rest| rest.split_once('/'))
            .is_some_and(|(project, lead)| project == project_id && !lead.is_empty())
}

/// The full ref a land may advance: `refs/heads/main` or
/// `refs/heads/mast/int/<project>/<lead>`.
pub fn normalize_target_ref(target: &str) -> Result<String, MergeQueueError> {
    let short = target.strip_prefix("refs/heads/").unwrap_or(target);
    let allowed = short == "main"
        || short.strip_prefix("mast/int/").is_some_and(|rest| {
            let parts: Vec<&str> = rest.split('/').collect();
            parts.len() == 2
                && parts.iter().all(|part| {
                    !part.is_empty()
                        && !part.starts_with(['.', '-'])
                        && !part.ends_with('.')
                        && !part.ends_with(".lock")
                        && !part.contains("..")
                        && part
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
                })
        });
    if !allowed {
        return Err(invalid(format!(
            "target ref {target:?} must be main or mast/int/<project>/<lead>"
        )));
    }
    Ok(format!("refs/heads/{short}"))
}

impl MergeQueue {
    /// Open (or create) the queue under `root`, which also holds its scratch
    /// worktrees. Builds run through `builds`, whose own loop the caller drives.
    pub fn open(root: &Path, builds: BuildJobs) -> Result<Self, MergeQueueError> {
        std::fs::create_dir_all(root).map_err(|e| MergeQueueError::Store(e.to_string()))?;
        let root =
            std::fs::canonicalize(root).map_err(|e| MergeQueueError::Store(e.to_string()))?;
        let store = store::Store::open(&root)?;
        recover_pin_intents(&root, &store)?;
        Ok(Self {
            inner: Arc::new(Inner {
                root,
                store,
                builds,
                changes: Mutex::new(Changes::default()),
                land_hook: Mutex::new(None),
                land_marker: Mutex::new(None),
                terminal_sink: Mutex::new(None),
                model_fit_sink: Mutex::new(None),
                ticking: std::sync::atomic::AtomicBool::new(false),
                policy: Mutex::new(None),
                arm_wake: tokio::sync::Notify::new(),
                landings: tokio::sync::watch::channel(0).0,
            }),
        })
    }

    /// Run `hook` after every landing from now on (replacing any earlier one).
    pub fn set_land_hook(&self, hook: LandHook) {
        *self
            .inner
            .land_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    /// Mark every landing from now on, inside its critical section.
    pub fn set_land_marker(&self, marker: Arc<dyn LandMarker>) {
        *self
            .inner
            .land_marker
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(marker);
    }

    /// Lands whose document debt has not been recorded (saved with the land,
    /// so it survives a restart), oldest first.
    pub fn pending_doc_applies(&self) -> Result<Vec<LandedRecord>, MergeQueueError> {
        self.inner.store.pending_doc_applies()
    }

    /// Clear one land's durable pending marker once its owed rows are
    /// persisted; `false` when the clear failed (the caller retries). Holds the
    /// queue weakly, so a worker holding it does not keep the queue alive; a
    /// dropped queue reads as a failure.
    pub fn doc_apply_clearer(&self) -> Arc<dyn Fn(&str) -> bool + Send + Sync> {
        let inner = Arc::downgrade(&self.inner);
        Arc::new(move |request_id| {
            let Some(inner) = inner.upgrade() else { return false };
            match inner.store.clear_doc_apply(request_id) {
                Ok(()) => true,
                Err(error) => {
                    tracing::warn!(request = request_id, %error, "merge queue: could not clear a pending doc apply; retrying");
                    false
                }
            }
        })
    }

    /// A receiver whose value changes after each landing is saved and its
    /// hook has run (a counter: only the change matters).
    pub fn watch_landings(&self) -> tokio::sync::watch::Receiver<u64> {
        self.inner.landings.subscribe()
    }

    /// Send every terminal result from now on to `sink` (replacing any earlier
    /// one). The sink runs after the change lock is released: see [`terminal`].
    pub fn set_terminal_sink(&self, sink: Arc<dyn TerminalSink>) {
        *self
            .inner
            .terminal_sink
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(sink);
    }

    /// Install the live sink and queue recovery under the same change lock,
    /// so a new transition cannot overtake the saved requests at startup.
    pub(crate) fn subscribe_model_fit(
        &self,
    ) -> Result<tokio::sync::mpsc::UnboundedReceiver<LandRequest>, MergeQueueError> {
        let mut changes = self.changes();
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut requests = self.list()?;
        requests.sort_by_key(|request| (request.updated_at, request.seq));
        *self.inner.model_fit_sink.lock().unwrap_or_else(|e| e.into_inner()) = Some(sender);
        for request in requests {
            if request.terminal.is_some() || !request.saved_verdicts.is_empty() {
                changes.push(Pending::ModelFit(Box::new(request)));
            }
        }
        Ok(receiver)
    }

    fn emit_model_fit(&self, changes: &mut ChangeGuard<'_>, request: &LandRequest) {
        if self.inner.model_fit_sink.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            changes.push(Pending::ModelFit(Box::new(request.clone())));
        }
    }

    fn emit_terminal(&self, changes: &mut ChangeGuard<'_>, request: &LandRequest) {
        self.account_auto_end(request);
        if self.inner.terminal_sink.lock().unwrap_or_else(|e| e.into_inner()).is_some()
            && let Some(result) = request.terminal_result()
        {
            changes.push(Pending::Terminal(result));
        }
        self.emit_model_fit(changes, request);
    }

    /// Only the elected drainer calls callbacks. Concurrent and reentrant
    /// mutations append to its FIFO and return without waiting for delivery.
    fn deliver(&self) {
        loop {
            let item = {
                let mut changes = self.inner.changes.lock().unwrap_or_else(|e| e.into_inner());
                match changes.pending.pop_front() {
                    Some(item) => item,
                    None => {
                        changes.draining = false;
                        return;
                    }
                }
            };
            // A callback panic must not strand later notifications or prevent
            // the landing watcher from seeing a committed landing.
            let delivered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                || match &item {
                    Pending::Terminal(result) => {
                        let sink = self
                            .inner
                            .terminal_sink
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone();
                        if let Some(sink) = sink {
                            let started = std::time::Instant::now();
                            sink.record(result);
                            if started.elapsed() > SLOW_SINK {
                                tracing::warn!(
                                    attempt = %result.attempt_id,
                                    elapsed_ms = started.elapsed().as_millis() as u64,
                                    "merge queue: the terminal sink is slow; it delays notification delivery"
                                );
                            }
                        }
                    }
                    Pending::ModelFit(request) => {
                        let sender = self.inner.model_fit_sink.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(sender) = sender.as_ref()
                            && sender.send(request.as_ref().clone()).is_err()
                        {
                            tracing::warn!(attempt = %request.id, "model-fit queue receiver closed");
                        }
                    }
                    Pending::Landed(landing) => {
                        let hook = self
                            .inner
                            .land_hook
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone();
                        if let Some(hook) = hook {
                            hook(&landing.0, &landing.1);
                        }
                        if landing.0.auto
                            && let Some(policy) = self.policy()
                        {
                            policy.landed(&landing.0, &landing.1);
                        }
                    }
                },
            ));
            if delivered.is_err() {
                tracing::error!("merge queue: a notification callback panicked");
            }
            if matches!(item, Pending::Landed(_)) {
                self.inner.landings.send_modify(|count| *count += 1);
            }
        }
    }

    fn changes(&self) -> ChangeGuard<'_> {
        ChangeGuard {
            queue: self,
            lock: Some(self.inner.changes.lock().unwrap_or_else(|e| e.into_inner())),
        }
    }

    /// Record a land request after the early conflict check. A repeat of an
    /// unfinished, landed or rejected request returns that request; one that
    /// conflicted, failed or was cancelled may be submitted again.
    pub fn submit(&self, new: NewLandRequest) -> Result<LandRequest, MergeQueueError> {
        self.submit_attempt(new, None, None, false)
    }

    fn submit_attempt(
        &self,
        new: NewLandRequest,
        completion: Option<&completion::CompletionSubmission<'_>>,
        reviewer: Option<ReviewerChoice>,
        auto: bool,
    ) -> Result<LandRequest, MergeQueueError> {
        if !safe_id(&new.work_item_id) {
            return Err(invalid("workItemId must be letters, digits, '-' or '_'"));
        }
        let target_ref = normalize_target_ref(&new.target_ref)?;
        let sha = new.tested_sha.trim().to_ascii_lowercase();
        if !(7..=64).contains(&sha.len()) || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(invalid("testedSha must be 7 to 64 hex digits"));
        }
        if new.build.argv.is_empty() {
            return Err(invalid("a land request needs a build command"));
        }
        let fragment = new.changelog_fragment.filter(|f| !f.trim().is_empty());
        if fragment
            .as_ref()
            .is_some_and(|f| f.len() > changelog::MAX_FRAGMENT_BYTES)
        {
            return Err(invalid("the changelog fragment is too large"));
        }
        if new.doc_deltas.len() > MAX_DOC_DELTAS
            || new
                .doc_deltas
                .iter()
                .any(|d| d.path.len() > MAX_NOTE_BYTES || d.note.len() > MAX_NOTE_BYTES)
        {
            return Err(invalid("the doc deltas are too large"));
        }
        let repo = git::common_dir(&new.repo)?;
        let tested = git::commit_id(&repo, &sha)?
            .ok_or_else(|| invalid(format!("testedSha {sha} is not a commit here")))?;
        if !tested.starts_with(&sha) {
            return Err(invalid(format!(
                "testedSha {sha} does not name a commit id"
            )));
        }
        let repo_key = repo.to_string_lossy().into_owned();

        let mut changes = self.changes();
        let pin_lock = completion
            .map(|_| lock_pin_intents(&self.inner.root))
            .transpose()?;
        let mut retry = None;
        let existing = if let Some(completion) = completion {
            // Another report could have bound this operation during resolution.
            if let Some(bound) = self.inner.store.for_completion(completion.operation_id)? {
                return completion.commit(|| Ok(bound));
            }
            self.inner.store.completion_origin(
                &repo_key, &target_ref, &new.work_item_id, &tested,
            )?
        } else {
            let previous = self.inner.store.latest_matching(
                &repo_key,
                &target_ref,
                &new.work_item_id,
                &tested,
            )?;
            previous.filter(|request| {
                let new_attempt = matches!(
                    request.state,
                    LandState::Conflicted | LandState::Failed | LandState::Cancelled
                );
                if new_attempt && request.owner == new.owner {
                    let cause = match request.terminal.as_ref().map(|terminal| terminal.outcome) {
                        Some(TerminalOutcome::GateFailed) => Some(RetryCause::GateFailure),
                        Some(TerminalOutcome::Infra(_)) => Some(RetryCause::Infrastructure),
                        _ => None,
                    };
                    retry = cause.map(|cause| SavedRetry {
                        attempt_id: request.id.clone(),
                        cause,
                    });
                }
                !new_attempt
            })
        };
        if let Some(existing) = existing {
            let same_inputs = existing.project_id == new.project_id
                && existing.branch == new.branch
                && existing.base_ref == new.base_ref
                && existing.changelog_fragment == fragment
                && existing.doc_deltas == new.doc_deltas
                && existing.build == new.build;
            let same_owner = completion.is_none()
                || (existing.owner == new.owner
                    && existing.routing.as_ref().is_none_or(|routing| {
                        new.routing.as_ref() == Some(routing)
                    }));
            if !same_inputs || !same_owner {
                return Err(invalid(format!(
                    "land request {} ({}) already covers this commit with different inputs",
                    existing.id,
                    existing.state.as_str()
                )));
            }
            if let Some(completion) = completion {
                completion.commit(|| {
                    self.inner.store.adopt_completion(completion.operation_id, &existing.id)
                })?;
            }
            return Ok(existing);
        }
        let existed = self.inner.store.has_landed(&repo_key, &target_ref)?;
        let (target_sha, creates) = current_target(&repo, &target_ref, &new.base_ref, existed)?;
        let check = ConflictCheck {
            paths: git::merge_tree_conflicts(&repo, &target_sha, &tested)?,
            target_sha,
        };
        let now = now_ms();
        let reviewer = if check.is_clean() { reviewer } else { None };
        let mut request = LandRequest {
            id: crate::new_id(),
            seq: 0,
            repo: repo_key,
            project_id: new.project_id,
            work_item_id: new.work_item_id,
            branch: new.branch,
            tested_sha: tested,
            base_ref: new.base_ref,
            target_ref,
            changelog_fragment: fragment,
            doc_deltas: new.doc_deltas,
            build: new.build,
            owner: new.owner,
            routing: new.routing,
            target_existed: !creates,
            state: if check.is_clean() {
                LandState::Queued
            } else {
                LandState::Conflicted
            },
            reason: (!check.is_clean()).then(|| conflict_reason(&check.paths)),
            conflict_check: Some(check),
            expected_target: None,
            creates_target: false,
            candidate_sha: None,
            build_job_id: None,
            generation: 0,
            discarding: false,
            reviewer,
            verdict: None,
            terminal: None,
            saved_verdicts: Vec::new(),
            completion_operation_id: completion
                .map(|submission| submission.operation_id.to_owned()),
            retry,
            auto: auto && completion.is_some(),
            attempts: 0,
            created_at: now,
            updated_at: now,
        };
        if request.state == LandState::Conflicted {
            request.save_terminal(TerminalOutcome::Conflicted, None);
        }
        if let Some(completion) = completion {
            let accept = |request: &mut LandRequest| {
                completion.commit(|| self.inner.store.insert(request, Some(completion.operation_id)))
            };
            if request.state == LandState::Queued {
                // The intent survives an exit before the request does. Keep
                // Git outside the registry lock and publish the accepted row
                // and binding only once the tested commit has a ref.
                let intent = record_pin_intent(&self.inner.root, &request)?;
                let pin_lock = pin_lock.as_ref().expect("automatic submission holds the pin lock");
                let accepted = git::pin_before_acceptance(
                    &repo,
                    &pin(&request.id, "tested"),
                    &request.tested_sha,
                    pin_lock,
                )
                .and_then(|()| accept(&mut request));
                if let Err(error) =
                    settle_pin_intent(&self.inner.store, &request.id, &intent, pin_lock)
                {
                    tracing::warn!(request = %request.id, %error, "merge queue: will recover tested pin intent on reopen");
                }
                accepted?;
            } else {
                accept(&mut request)?;
            }
        } else {
            if request.state == LandState::Queued {
                pin_tested_commit(&repo, &request)?;
            }
            self.inner.store.insert(&mut request, None)?;
        }
        if request.state == LandState::Conflicted {
            self.emit_terminal(&mut changes, &request);
        }
        Ok(request)
    }

    pub fn get(&self, id: &str) -> Result<LandRequest, MergeQueueError> {
        self.inner
            .store
            .get(id)?
            .ok_or_else(|| MergeQueueError::NotFound(id.to_owned()))
    }

    /// Every request, oldest first.
    pub fn list(&self) -> Result<Vec<LandRequest>, MergeQueueError> {
        self.inner.store.all()
    }

    /// The latest landing of a work item: the "landed" signal. A caller that
    /// needs a particular target ref checks `target_ref` (or uses
    /// [`Self::landings`]).
    pub fn landed(&self, work_item_id: &str) -> Result<Option<LandedRecord>, MergeQueueError> {
        Ok(self.landings(work_item_id)?.into_iter().next())
    }

    /// Whether `work_item_id` landed on a target that counts for the work queue
    /// of `project_id` (see [`lands_for_project`]). One indexed read of the
    /// store per call; the work queue asks once per queued item and prerequisite
    /// per pass, which is cheap enough not to cache.
    pub fn landed_for_project(
        &self,
        work_item_id: &str,
        project_id: &str,
    ) -> Result<bool, MergeQueueError> {
        Ok(self
            .landings(work_item_id)?
            .iter()
            .any(|landing| lands_for_project(&landing.target_ref, project_id)))
    }

    /// Every landing of a work item, newest first.
    pub fn landings(&self, work_item_id: &str) -> Result<Vec<LandedRecord>, MergeQueueError> {
        self.inner.store.landings(work_item_id)
    }

    /// Record which reviewer was chosen, including why it shares the
    /// implementer's model family when it does.
    pub fn assign_reviewer(
        &self,
        id: &str,
        reviewer: ReviewerChoice,
    ) -> Result<LandRequest, MergeQueueError> {
        let _changes = self.changes();
        let mut request = self.open_request(id)?;
        request.reviewer = Some(reviewer);
        self.save(&mut request)?;
        Ok(request)
    }

    /// Record a review. An approval of the tested commit stands if the request
    /// is requeued; an approval of one merge commit does not. A rejection ends
    /// the request and leaves the target ref alone.
    pub fn record_verdict(
        &self,
        id: &str,
        mut verdict: ReviewVerdict,
    ) -> Result<LandRequest, MergeQueueError> {
        let mut changes = self.changes();
        let mut request = self.open_request(id)?;
        if self.recover_landed(&mut changes, &mut request)? {
            return Err(invalid(format!("land request {id} already landed")));
        }
        let reviewed = verdict.reviewed_sha.trim().to_ascii_lowercase();
        let matches = |sha: &str| reviewed.len() >= 7 && sha.starts_with(&reviewed);
        let full = if matches(&request.tested_sha) {
            request.tested_sha.clone()
        } else if let Some(candidate) = request.candidate_sha.as_ref().filter(|c| matches(c)) {
            candidate.clone()
        } else {
            return Err(invalid(format!(
                "the review is for {reviewed:?}, which is neither the tested commit nor the \
                 current merge commit of this request"
            )));
        };
        verdict.reviewed_sha = full;
        verdict.summary = cut(&verdict.summary, MAX_NOTE_BYTES);
        let approved = verdict.approved;
        let summary = verdict.summary.clone();
        request.save_verdict(&verdict);
        request.verdict = Some(verdict);
        if approved {
            self.save(&mut request)?;
            self.emit_model_fit(&mut changes, &request);
        } else {
            self.cancel_build(&mut request);
            self.finish(
                &mut changes,
                &mut request,
                LandState::Rejected,
                format!("review rejected: {summary}"),
                TerminalOutcome::ReviewRejected,
            )?;
        }
        Ok(request)
    }

    /// Withdraw an unfinished request, freeing its lane. A request whose merge
    /// commit is already in the target is recorded as landed instead.
    pub fn cancel(&self, id: &str, reason: &str) -> Result<LandRequest, MergeQueueError> {
        let mut changes = self.changes();
        let mut request = self.open_request(id)?;
        // A crash may have left the ref advanced and the row not yet updated.
        if self.recover_landed(&mut changes, &mut request)? {
            return Ok(request);
        }
        self.cancel_build(&mut request);
        self.finish(
            &mut changes,
            &mut request,
            LandState::Cancelled,
            cut(reason, MAX_NOTE_BYTES),
            TerminalOutcome::Cancelled,
        )?;
        Ok(request)
    }

    /// [`Self::cancel`] that reports a request already in the target as a typed outcome: the
    /// request and the ref stay unchanged, and a replay returns the same outcome.
    pub fn cancel_checked(&self, id: &str, reason: &str) -> Result<CancelOutcome, MergeQueueError> {
        let existing = self.get(id)?;
        if existing.state == LandState::Landed {
            return Ok(CancelOutcome::AlreadyLanded(existing));
        }
        match self.cancel(id, reason) {
            Ok(request) if request.state == LandState::Landed => Ok(CancelOutcome::AlreadyLanded(request)),
            Ok(request) => Ok(CancelOutcome::Cancelled(request)),
            Err(error) => match self.get(id) {
                // Landed between the read and the cancel.
                Ok(request) if request.state == LandState::Landed => Ok(CancelOutcome::AlreadyLanded(request)),
                _ => Err(error),
            },
        }
    }

    /// [`Self::cancel`] for a lane that is stuck because the repository cannot
    /// be read (moved or deleted). When whether the change landed cannot be
    /// checked, the request is cancelled and its reason says so. Any other
    /// error, such as one saving a landing that was found, is returned.
    pub fn force_cancel(&self, id: &str, reason: &str) -> Result<LandRequest, MergeQueueError> {
        let mut changes = self.changes();
        let mut request = self.open_request(id)?;
        let reason = match self.recover_landed(&mut changes, &mut request) {
            Ok(true) => return Ok(request),
            Ok(false) => reason.to_owned(),
            Err(error @ MergeQueueError::Git(_)) => {
                format!("landing status unverifiable ({error}); {reason}")
            }
            Err(error) => return Err(error),
        };
        self.cancel_build(&mut request);
        self.finish(
            &mut changes,
            &mut request,
            LandState::Cancelled,
            cut(&reason, MAX_NOTE_BYTES),
            TerminalOutcome::Cancelled,
        )?;
        self.disarm_after_force_cancel(&request);
        Ok(request)
    }

    /// Advance every lane as far as it can go now.
    ///
    /// Single-flight: a tick that starts while another runs returns at once with no outcomes.
    pub fn tick(&self) -> Vec<StepOutcome> {
        use std::sync::atomic::Ordering;
        if self.inner.ticking.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
            return Vec::new();
        }
        struct Release<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _release = Release(&self.inner.ticking);
        self.sweep_worktrees();
        let lanes = match self.inner.store.open_lanes() {
            Ok(lanes) => lanes,
            Err(error) => {
                tracing::warn!(%error, "merge queue: could not list lanes");
                return Vec::new();
            }
        };
        let mut outcomes = Vec::new();
        for (repo, target_ref) in lanes {
            for _ in 0..MAX_STEPS_PER_TICK {
                match self.step(&repo, &target_ref) {
                    Ok(StepOutcome::Idle) => break,
                    Ok(outcome) => {
                        let stop = matches!(
                            outcome,
                            StepOutcome::Waiting { .. }
                                // A requeued request is merged again next tick.
                                | StepOutcome::Advanced { state: LandState::Queued, .. }
                        );
                        outcomes.push(outcome);
                        if stop {
                            break;
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%repo, %target_ref, %error, "merge queue: step failed");
                        break;
                    }
                }
            }
        }
        outcomes
    }

    /// Make at most one transition on the lane of `target_ref` in `repo` (the
    /// repository key stored on a request).
    pub fn step(&self, repo: &str, target_ref: &str) -> Result<StepOutcome, MergeQueueError> {
        let mut changes = self.changes();
        let Some(mut request) = self.inner.store.lane_head(repo, target_ref)? else {
            return Ok(StepOutcome::Idle);
        };
        if let Err(error) = retry_pin_intent(&self.inner.root, &self.inner.store, &request.id) {
            return self.wait(&mut request, format!("tested pin recovery blocked: {error}"));
        }
        match request.state {
            LandState::Queued => self.prepare(&mut changes, &mut request),
            LandState::Building => self.check_build(&mut changes, &mut request),
            LandState::AwaitingReview => self.try_land(&mut changes, &mut request),
            _ => Ok(StepOutcome::Idle),
        }
    }

    /// [`Self::step`] for the auto-landing driver: works on the oldest
    /// unfinished `auto` request of the lane. A lane whose active request is
    /// not `auto` is left to whoever drives that request.
    pub(crate) fn step_auto(&self, repo: &str, target_ref: &str) -> Result<StepOutcome, MergeQueueError> {
        let mut changes = self.changes();
        let Some(head) = self.inner.store.lane_head(repo, target_ref)? else {
            return Ok(StepOutcome::Idle);
        };
        if head.state != LandState::Queued && !head.auto {
            return Ok(StepOutcome::Idle);
        }
        let Some(mut request) = self.inner.store.first_auto(repo, target_ref)? else {
            return Ok(StepOutcome::Idle);
        };
        if let Err(error) = retry_pin_intent(&self.inner.root, &self.inner.store, &request.id) {
            return self.wait(&mut request, format!("tested pin recovery blocked: {error}"));
        }
        match request.state {
            LandState::Queued => self.prepare(&mut changes, &mut request),
            LandState::Building => self.check_build(&mut changes, &mut request),
            LandState::AwaitingReview => self.try_land(&mut changes, &mut request),
            _ => Ok(StepOutcome::Idle),
        }
    }

    fn open_request(&self, id: &str) -> Result<LandRequest, MergeQueueError> {
        let request = self.get(id)?;
        if request.state.is_terminal() {
            return Err(invalid(format!(
                "land request {id} already ended ({})",
                request.state.as_str()
            )));
        }
        Ok(request)
    }

    fn save(&self, request: &mut LandRequest) -> Result<(), MergeQueueError> {
        request.updated_at = now_ms();
        self.inner.store.save(request)
    }

    fn advanced(request: &LandRequest) -> StepOutcome {
        StepOutcome::Advanced {
            request_id: request.id.clone(),
            state: request.state,
        }
    }

    /// Record why the request waits; its state does not change.
    fn wait(
        &self,
        request: &mut LandRequest,
        reason: String,
    ) -> Result<StepOutcome, MergeQueueError> {
        if request.reason.as_deref() != Some(reason.as_str()) {
            request.reason = Some(reason.clone());
            self.save(request)?;
        }
        Ok(StepOutcome::Waiting {
            request_id: request.id.clone(),
            reason,
        })
    }

    /// End a request without landing it, and report how.
    fn finish(
        &self,
        changes: &mut ChangeGuard<'_>,
        request: &mut LandRequest,
        state: LandState,
        reason: String,
        outcome: TerminalOutcome,
    ) -> Result<StepOutcome, MergeQueueError> {
        request.state = state;
        request.reason = Some(reason);
        request.save_terminal(outcome, None);
        self.save(request)?;
        self.emit_terminal(changes, request);
        self.clean_up(request);
        Ok(Self::advanced(request))
    }

    /// Send a request whose target moved back to the queue, in its old place.
    fn requeue(
        &self,
        changes: &mut ChangeGuard<'_>,
        request: &mut LandRequest,
        why: String,
    ) -> Result<StepOutcome, MergeQueueError> {
        self.cancel_build(request);
        request.attempts += 1;
        if request.attempts >= MAX_ATTEMPTS {
            let reason = format!("gave up after {} attempts: {why}", request.attempts);
            let outcome = TerminalOutcome::Infra(InfraKind::Contention);
            return self.finish(changes, request, LandState::Failed, reason, outcome);
        }
        self.remove_worktree(request);
        request.state = LandState::Queued;
        request.reason = Some(why);
        forget_candidate(request);
        self.save(request)?;
        Ok(Self::advanced(request))
    }

    fn scratch_path(&self, request: &LandRequest) -> PathBuf {
        self.inner.root.join(SCRATCH_DIR).join(&request.id)
    }

    /// Remove a request's scratch worktree and only its registration.
    fn remove_worktree(&self, request: &LandRequest) {
        let path = self.scratch_path(request);
        let repo = Path::new(&request.repo);
        let path_text = path.to_string_lossy();
        let remove = ["worktree", "remove", "--force", &path_text];
        let removed = git::run(repo, &remove);
        if let Err(error) = removed
            && path.exists()
        {
            tracing::warn!(%error, "merge queue: removing a scratch worktree by hand");
            // The path is the queue's own, under its root.
            if let Err(error) = std::fs::remove_dir_all(&path) {
                tracing::warn!(%error, "merge queue: scratch worktree left behind");
            }
            // With the folder gone this drops just this registration.
            let _ = git::run(repo, &remove);
        }
    }

    /// Whether the request's build can no longer write to its worktree.
    fn build_ended(&self, request: &LandRequest) -> bool {
        let Some(job_id) = &request.build_job_id else {
            return true;
        };
        match self.inner.builds.get(job_id) {
            Ok(job) => job.state.is_terminal(),
            Err(BuildJobError::NotFound(_)) => true,
            Err(_) => false,
        }
    }

    /// Remove the worktrees of ended requests whose cancelled build has now
    /// stopped.
    fn sweep_worktrees(&self) {
        let Ok(entries) = std::fs::read_dir(self.inner.root.join(SCRATCH_DIR)) else {
            return;
        };
        let _changes = self.changes();
        for entry in entries.flatten() {
            let id = entry.file_name().to_string_lossy().into_owned();
            if let Ok(Some(request)) = self.inner.store.get(&id)
                && request.state.is_terminal()
                && self.build_ended(&request)
            {
                self.remove_worktree(&request);
            }
        }
    }

    fn clean_up(&self, request: &LandRequest) {
        // A build asked to stop may still be writing; the sweep comes back.
        if self.build_ended(request) {
            self.remove_worktree(request);
        }
        let repo = Path::new(&request.repo);
        // A blocked request can be withdrawn while its tested pin belongs to
        // another writer. Delete only the pin that still has our tested OID.
        let _ = git::discard_tested_pin(repo, &pin(&request.id, "tested"), &request.tested_sha);
        let _ = git::run(repo, &["update-ref", "-d", &pin(&request.id, "candidate")]);
    }

    /// The build of the request's merge commit. Replaying the same operation
    /// returns the same job.
    fn build_job(&self, request: &LandRequest, candidate: &str) -> NewJob {
        let worktree = self.scratch_path(request).to_string_lossy().into_owned();
        NewJob {
            op_id: format!(
                "merge-queue:{}:{}:{candidate}",
                request.id, request.generation
            ),
            chat_id: request.owner.chat_id.clone(),
            space_id: request.owner.space_id.clone(),
            device_id: request.owner.device_id.clone(),
            worktree_key: worktree.clone(),
            cwd: worktree,
            branch: Some(request.target_ref.clone()),
            head_sha: Some(candidate.to_owned()),
            argv: request.build.argv.clone(),
            label: Some(format!("merge queue: {}", request.work_item_id)),
            // The queue polls the job itself.
            wake: false,
            timeout_secs: request.build.timeout_secs,
            integration: true,
            awaiting_approval: request.build.awaiting_approval,
            ..NewJob::default()
        }
    }

    /// Learn the id of a build that may have been enqueued just before a crash,
    /// by replaying its operation. If none had been, the replay makes one, which
    /// the caller then cancels. An error means it is unknown whether one exists.
    fn adopt_job(&self, request: &mut LandRequest) -> Result<(), BuildJobError> {
        if request.state != LandState::Queued || request.build_job_id.is_some() {
            return Ok(());
        }
        let Some(candidate) = request.candidate_sha.clone() else {
            return Ok(());
        };
        match self
            .inner
            .builds
            .enqueue(self.build_job(request, &candidate))
        {
            Ok(enqueued) => {
                request.build_job_id = Some(enqueued.job.id);
                Ok(())
            }
            // A replay is answered before the limits, so no job exists.
            Err(BuildJobError::Limit(_)) => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn cancel_build(&self, request: &mut LandRequest) {
        if let Err(error) = self.adopt_job(request) {
            tracing::warn!(%error, "merge queue: could not look for an earlier build");
        }
        let Some(job_id) = &request.build_job_id else {
            return;
        };
        if !self.build_ended(request)
            && let Err(error) = self.inner.builds.cancel(job_id, None)
        {
            tracing::warn!(%error, job = %job_id, "merge queue: could not cancel a build");
        }
    }

    fn prepare(
        &self,
        changes: &mut ChangeGuard<'_>,
        request: &mut LandRequest,
    ) -> Result<StepOutcome, MergeQueueError> {
        // A merge commit saved by an earlier try (a full build queue, or a
        // crash around the enqueue) is used again while the target is where it
        // was.
        if let Some(candidate) = request.candidate_sha.clone() {
            let repo = PathBuf::from(&request.repo);
            let current = self.target_for(&repo, request);
            let unmoved = matches!(
                &current,
                Ok((head, creates)) if Some(head) == request.expected_target.as_ref()
                    && *creates == request.creates_target
            );
            if unmoved && !request.discarding {
                if let Err(error) = self.ensure_worktree(request, &candidate) {
                    self.cancel_build(request);
                    let reason = format!("could not restore the merge: {error}");
                    let outcome = TerminalOutcome::Infra(InfraKind::Git);
                    return self.finish(changes, request, LandState::Failed, reason, outcome);
                }
                return self.enqueue_build(changes, request, &candidate);
            }
            // The old build must have stopped before its folder is used again.
            if let Err(error) = self.adopt_job(request) {
                return self.wait(request, format!("an earlier build is unknown: {error}"));
            }
            // Saved before the cancel, so a crash cannot bring the job back.
            request.discarding = true;
            self.save(request)?;
            self.cancel_build(request);
            if !self.build_ended(request) {
                return self.wait(
                    request,
                    "waiting for the build of an outdated merge to stop".into(),
                );
            }
            self.remove_worktree(request);
            forget_candidate(request);
            self.save(request)?;
        }
        match self.merge_candidate(request) {
            Ok(None) => {}
            Ok(Some((state, reason, outcome))) => {
                return self.finish(changes, request, state, reason, outcome);
            }
            Err(error) => {
                let reason = format!("could not prepare the merge: {error}");
                let outcome = TerminalOutcome::Infra(InfraKind::Git);
                return self.finish(changes, request, LandState::Failed, reason, outcome);
            }
        }
        let candidate = request
            .candidate_sha
            .clone()
            .ok_or_else(|| invalid("the merge produced no commit"))?;
        // Saved before the enqueue, so a crash after it finds the same job.
        self.save(request)?;
        self.enqueue_build(changes, request, &candidate)
    }

    fn enqueue_build(
        &self,
        changes: &mut ChangeGuard<'_>,
        request: &mut LandRequest,
        candidate: &str,
    ) -> Result<StepOutcome, MergeQueueError> {
        match self
            .inner
            .builds
            .enqueue(self.build_job(request, candidate))
        {
            Ok(enqueued) => {
                request.build_job_id = Some(enqueued.job.id);
                request.state = LandState::Building;
                request.reason = None;
                self.save(request)?;
                Ok(Self::advanced(request))
            }
            // The queue is full or its store is unwell: try again later.
            Err(error @ (BuildJobError::Limit(_) | BuildJobError::Store(_))) => {
                self.wait(request, format!("the build could not be queued: {error}"))
            }
            Err(error) => {
                let reason = format!("the build was refused: {error}");
                let outcome = TerminalOutcome::Infra(InfraKind::BuildHost);
                self.finish(changes, request, LandState::Failed, reason, outcome)
            }
        }
    }

    fn target_for(
        &self,
        repo: &Path,
        request: &LandRequest,
    ) -> Result<(String, bool), MergeQueueError> {
        let existed = request.target_existed
            || self
                .inner
                .store
                .has_landed(&request.repo, &request.target_ref)?;
        current_target(repo, &request.target_ref, &request.base_ref, existed)
    }

    /// The scratch worktree at `candidate`, made again if it is gone.
    fn ensure_worktree(
        &self,
        request: &LandRequest,
        candidate: &str,
    ) -> Result<(), MergeQueueError> {
        let path = self.scratch_path(request);
        if path.exists() && git::commit_id(&path, "HEAD")?.as_deref() == Some(candidate) {
            return Ok(());
        }
        self.remove_worktree(request);
        self.add_worktree(request, candidate)
    }

    fn add_worktree(&self, request: &LandRequest, commit: &str) -> Result<(), MergeQueueError> {
        let worktree = self.scratch_path(request);
        if let Some(parent) = worktree.parent() {
            std::fs::create_dir_all(parent).map_err(|e| MergeQueueError::Git(e.to_string()))?;
        }
        let worktree = worktree.to_string_lossy();
        // `--force`: a crash can leave the path registered with its folder gone.
        git::run(
            Path::new(&request.repo),
            &["worktree", "add", "--force", "--detach", &worktree, commit],
        )?;
        Ok(())
    }

    /// Make the merge commit in a fresh scratch worktree and note it on the
    /// request. `Some` is a reason the request cannot land.
    fn merge_candidate(
        &self,
        request: &mut LandRequest,
    ) -> Result<Option<(LandState, String, TerminalOutcome)>, MergeQueueError> {
        let repo = PathBuf::from(&request.repo);
        let (target, creates) = self.target_for(&repo, request)?;
        request.target_existed |= !creates;
        let paths = git::merge_tree_conflicts(&repo, &target, &request.tested_sha)?;
        let conflicted = !paths.is_empty();
        let reason = conflicted.then(|| conflict_reason(&paths));
        request.conflict_check = Some(ConflictCheck {
            target_sha: target.clone(),
            paths,
        });
        if let Some(reason) = reason {
            return Ok(Some((
                LandState::Conflicted,
                reason,
                TerminalOutcome::Conflicted,
            )));
        }
        if git::is_ancestor(&repo, &request.tested_sha, &target)? {
            // Nothing to land, and nothing wrong with the work.
            return Ok(Some((
                LandState::Failed,
                "the tested commit is already in the target".into(),
                TerminalOutcome::Cancelled,
            )));
        }
        // A crash may have left an earlier attempt's worktree behind.
        self.remove_worktree(request);
        self.add_worktree(request, &target)?;
        let worktree = self.scratch_path(request);
        let merge = git::output(
            &worktree,
            &["merge", "--no-ff", "--no-commit", &request.tested_sha],
        )?;
        if !merge.status.success() {
            let paths = git::unmerged_paths(&worktree)?;
            if paths.is_empty() {
                return Err(MergeQueueError::Git(format!(
                    "git merge failed: {}",
                    String::from_utf8_lossy(&merge.stderr).trim()
                )));
            }
            let reason = conflict_reason(&paths);
            request.conflict_check = Some(ConflictCheck {
                target_sha: target,
                paths,
            });
            return Ok(Some((
                LandState::Conflicted,
                reason,
                TerminalOutcome::Conflicted,
            )));
        }
        for path in changelog::fold(
            &worktree,
            &request.work_item_id,
            request.changelog_fragment.as_deref(),
        )? {
            let path = path.to_string_lossy();
            // `-f`: an ignored changelog path must still be part of the commit.
            git::run(&worktree, &["add", "-A", "-f", "--", &path])?;
        }
        let message = format!(
            "Land {} ({})\n\nMast-Work-Item: {}\nMast-Tested-Commit: {}",
            request.work_item_id, request.branch, request.work_item_id, request.tested_sha
        );
        git::run(&worktree, &["commit", "--no-verify", "-m", &message])?;
        let candidate = git::run(&worktree, &["rev-parse", "HEAD"])?;
        git::run(
            &repo,
            &["update-ref", &pin(&request.id, "candidate"), &candidate],
        )?;
        request.candidate_sha = Some(candidate);
        request.expected_target = Some(target);
        request.creates_target = creates;
        Ok(None)
    }

    fn check_build(
        &self,
        changes: &mut ChangeGuard<'_>,
        request: &mut LandRequest,
    ) -> Result<StepOutcome, MergeQueueError> {
        let Some(job_id) = request.build_job_id.clone() else {
            return self.finish(
                changes,
                request,
                LandState::Failed,
                "the build job is unknown".into(),
                TerminalOutcome::Infra(InfraKind::Store),
            );
        };
        let job = match self.inner.builds.get(&job_id) {
            Ok(job) => job,
            Err(error @ BuildJobError::NotFound(_)) => {
                let outcome = TerminalOutcome::Infra(InfraKind::BuildHost);
                return self.finish(
                    changes,
                    request,
                    LandState::Failed,
                    error.to_string(),
                    outcome,
                );
            }
            Err(error) => return self.wait(request, error.to_string()),
        };
        if !job.state.is_terminal() {
            return self.wait(
                request,
                format!("build job {job_id} is {}", job.state.as_str()),
            );
        }
        if job.state != JobState::Succeeded {
            let mut reason = format!("build job {job_id} ended {}", job.state.as_str());
            let ambiguous = job.exit_code.is_some_and(|code| {
                matches!(code, 126 | 127) && !self.inner.builds.confirmed_local_exit(&job, code)
            });
            if let Some(code) = job.exit_code {
                if ambiguous {
                    reason.push_str(&format!(" (exit {code}, ambiguous shell launch status)"));
                } else {
                    reason.push_str(&format!(" (exit {code})"));
                }
            }
            if let Some(why) = &job.reason {
                reason.push_str(&format!(": {why}"));
            }
            // The change failed its tests only when its build ran and exited
            // with a code the engine did not ask for. A job that never started
            // (no code, or an older executor recorded ambiguous shell codes 126/127),
            // one the engine stopped, a timeout, a lost host or a cancel
            // say nothing about whether the change passed its tests.
            let build_failed = job.state == JobState::Failed
                && job.exit_code.is_some()
                && !ambiguous
                && job.stop_reason.is_none();
            let outcome = if build_failed {
                TerminalOutcome::GateFailed
            } else {
                TerminalOutcome::Infra(InfraKind::BuildHost)
            };
            return self.finish(changes, request, LandState::Failed, reason, outcome);
        }
        // The merge commit stays pinned; the files are no longer needed.
        self.remove_worktree(request);
        request.state = LandState::AwaitingReview;
        request.reason = None;
        self.save(request)?;
        Ok(Self::advanced(request))
    }

    /// Finish a request whose ref already holds its merge commit (a crash
    /// between the ref update and the store write).
    fn recover_landed(
        &self,
        changes: &mut ChangeGuard<'_>,
        request: &mut LandRequest,
    ) -> Result<bool, MergeQueueError> {
        if request.state != LandState::AwaitingReview || !approved(request) {
            return Ok(false);
        }
        let Some(candidate) = request.candidate_sha.clone() else {
            return Ok(false);
        };
        let repo = PathBuf::from(&request.repo);
        let contains = match git::commit_id(&repo, &request.target_ref)? {
            Some(head) => git::is_ancestor(&repo, &candidate, &head)?,
            None => false,
        };
        if contains {
            self.mark_landed(changes, request, candidate)?;
        }
        Ok(contains)
    }

    fn mark_landed(
        &self,
        changes: &mut ChangeGuard<'_>,
        request: &mut LandRequest,
        landed_sha: String,
    ) -> Result<(), MergeQueueError> {
        request.state = LandState::Landed;
        request.reason = None;
        request.updated_at = now_ms();
        let landing = LandedRecord {
            request_id: request.id.clone(),
            project_id: request.project_id.clone(),
            work_item_id: request.work_item_id.clone(),
            repo: request.repo.clone(),
            target_ref: request.target_ref.clone(),
            tested_sha: request.tested_sha.clone(),
            landed_sha,
            doc_deltas: request.doc_deltas.clone(),
            landed_at: request.updated_at,
        };
        request.save_terminal(TerminalOutcome::Landed, Some(landing.landed_sha.clone()));
        let marker = self
            .inner
            .land_marker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(marker) = &marker {
            marker.mark(&landing);
        }
        if let Err(error) = self.inner.store.save_landed(request, &landing) {
            if let Some(marker) = &marker {
                marker.unmark(&landing);
            }
            return Err(error);
        }
        self.emit_terminal(changes, request);
        changes.push(Pending::Landed(Box::new((request.clone(), landing))));
        self.clean_up(request);
        Ok(())
    }

    fn try_land(
        &self,
        changes: &mut ChangeGuard<'_>,
        request: &mut LandRequest,
    ) -> Result<StepOutcome, MergeQueueError> {
        if !approved(request) {
            return self.wait(request, "waiting for a review verdict".into());
        }
        if self.recover_landed(changes, request)? {
            return Ok(Self::advanced(request));
        }
        let (Some(candidate), Some(expected)) = (
            request.candidate_sha.clone(),
            request.expected_target.clone(),
        ) else {
            return self.finish(
                changes,
                request,
                LandState::Failed,
                "the merge commit is unknown".into(),
                TerminalOutcome::Infra(InfraKind::Store),
            );
        };
        if request.auto
            && let Err(refusal) = self.auto_guard(request)
        {
            return match refusal {
                autoland::Refusal::Hold(reason) => self.wait(request, reason),
                autoland::Refusal::Fail(reason, outcome) => {
                    self.finish(changes, request, LandState::Failed, reason, outcome)
                }
            };
        }
        let repo = PathBuf::from(&request.repo);
        if let Some(user) = git::branch_in_use(&repo, &request.target_ref)? {
            let reason = format!(
                "{} is {user}; moving it would leave that worktree stale",
                request.target_ref
            );
            return self.wait(request, reason);
        }
        // All zeros, as long as this repository's ids: "must not exist yet".
        let absent = "0".repeat(candidate.len());
        let old = if request.creates_target {
            &absent
        } else {
            &expected
        };
        let log = format!("mast merge-queue: land {}", request.work_item_id);
        match git::compare_and_swap(&repo, &request.target_ref, &candidate, old, &log)? {
            Ok(()) => {
                self.mark_landed(changes, request, candidate)?;
                Ok(Self::advanced(request))
            }
            Err(refusal) => {
                let now = git::commit_id(&repo, &request.target_ref)?;
                let unmoved = match &now {
                    Some(head) => !request.creates_target && *head == expected,
                    None => request.creates_target,
                };
                if unmoved {
                    // For example a stale ref lock: nothing to merge again.
                    self.wait(request, format!("the ref could not be updated: {refusal}"))
                } else {
                    let why = format!(
                        "{} moved from {expected} to {}; merging again",
                        request.target_ref,
                        now.as_deref().unwrap_or("nothing")
                    );
                    self.requeue(changes, request, why)
                }
            }
        }
    }
}

fn pin_intent_error(error: impl std::fmt::Display) -> MergeQueueError {
    MergeQueueError::Store(format!("tested pin intent: {error}"))
}

/// Serializes publication, pinning, acceptance and reconciliation per root.
fn lock_pin_intents(root: &Path) -> Result<fs::File, MergeQueueError> {
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join(PIN_LOCK_FILE))
        .map_err(pin_intent_error)?;
    lock.lock().map_err(pin_intent_error)?;
    Ok(lock)
}

#[derive(Deserialize, Serialize)]
struct TestedPinIntent {
    repo: String,
    tested_sha: String,
}

fn tested_pin_intent_path(root: &Path, id: &str) -> PathBuf {
    root.join(format!("{PIN_INTENT_PREFIX}{id}"))
}

fn pin_intent_exists(path: &Path) -> Result<bool, MergeQueueError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(pin_intent_error("expected a regular file")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(pin_intent_error(error)),
    }
}

fn retry_pin_intent(root: &Path, store: &store::Store, id: &str) -> Result<(), MergeQueueError> {
    let path = tested_pin_intent_path(root, id);
    if pin_intent_exists(&path)? {
        let lock = lock_pin_intents(root)?;
        settle_pin_intent(store, id, &path, &lock)?;
    }
    Ok(())
}

/// Publish the recovery intent before writing any Git ref.
fn record_pin_intent(
    root: &Path,
    request: &LandRequest,
) -> Result<PathBuf, MergeQueueError> {
    let path = tested_pin_intent_path(root, &request.id);
    let intent = TestedPinIntent {
        repo: request.repo.clone(),
        tested_sha: request.tested_sha.clone(),
    };
    let mut file = tempfile::NamedTempFile::new_in(root).map_err(pin_intent_error)?;
    serde_json::to_writer(&mut file, &intent).map_err(pin_intent_error)?;
    file.as_file().sync_all().map_err(pin_intent_error)?;
    file.persist_noclobber(&path).map_err(pin_intent_error)?;
    fs::File::open(root)
        .and_then(|dir| dir.sync_all())
        .map_err(pin_intent_error)?;
    Ok(path)
}

fn settle_pin_intent(
    store: &store::Store,
    id: &str,
    path: &Path,
    pin_lock: &fs::File,
) -> Result<(), MergeQueueError> {
    // Another opener can settle the intent before we acquire the root lock.
    if !pin_intent_exists(path)? {
        return Ok(());
    }
    let bytes = fs::read(path).map_err(pin_intent_error)?;
    let intent: TestedPinIntent = serde_json::from_slice(&bytes).map_err(pin_intent_error)?;
    let repo = Path::new(&intent.repo);
    if !repo.is_absolute()
        || !matches!(intent.tested_sha.len(), 40 | 64)
        || !intent.tested_sha.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(pin_intent_error("invalid repo or tested SHA"));
    }
    let request = store.get(id)?;
    if let Some(request) = &request
        && (request.id != id || request.repo != intent.repo || request.tested_sha != intent.tested_sha)
    {
        return Err(pin_intent_error("intent does not match the stored request"));
    }
    let reference = pin(id, "tested");
    let sha = &intent.tested_sha;
    if request.is_none_or(|request| request.state.is_terminal()) {
        git::discard_tested_pin(repo, &reference, sha)?;
    } else {
        match git::tested_pin_oid(repo, &reference)? {
            None => git::pin_before_acceptance(repo, &reference, sha, pin_lock)?,
            Some(oid) if &oid == sha && git::commit_id(repo, &reference)?.as_ref() == Some(sha) => {
                git::sync_tested_pin_publication(repo, &reference)?;
            }
            Some(_) => {
                return Err(pin_intent_error(
                    "the tested pin does not resolve to the expected commit",
                ));
            }
        }
    }
    fs::remove_file(path).map_err(pin_intent_error)
}

fn recover_pin_intents(root: &Path, store: &store::Store) -> Result<(), MergeQueueError> {
    let pin_lock = lock_pin_intents(root)?;
    let entries = fs::read_dir(root).map_err(|error| MergeQueueError::Store(error.to_string()))?;
    for entry in entries {
        let entry = entry.map_err(|error| MergeQueueError::Store(error.to_string()))?;
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_prefix(PIN_INTENT_PREFIX))
        else {
            continue;
        };
        if uuid::Uuid::parse_str(id).is_ok()
            && let Err(error) = settle_pin_intent(store, id, &entry.path(), &pin_lock)
        {
            tracing::warn!(request = id, %error, "merge queue: could not recover tested pin intent");
        }
    }
    Ok(())
}

/// Keep the tested commit alive even if its branch is deleted.
fn pin_tested_commit(repo: &Path, request: &LandRequest) -> Result<(), MergeQueueError> {
    git::run(repo, &["update-ref", &pin(&request.id, "tested"), &request.tested_sha])?;
    Ok(())
}

fn pin(request_id: &str, name: &str) -> String {
    format!("{REF_PREFIX}/{request_id}/{name}")
}

/// Whether an approval covers what would land now: the tested commit, or the
/// current merge commit.
fn approved(request: &LandRequest) -> bool {
    request.verdict.as_ref().is_some_and(|v| {
        v.approved
            && (v.reviewed_sha == request.tested_sha
                || Some(&v.reviewed_sha) == request.candidate_sha.as_ref())
    })
}

/// Give up the merge commit, along with a review of that commit alone.
fn forget_candidate(request: &mut LandRequest) {
    if request
        .verdict
        .as_ref()
        .is_some_and(|v| v.reviewed_sha != request.tested_sha)
    {
        request.verdict = None;
    }
    request.generation += 1;
    request.discarding = false;
    request.candidate_sha = None;
    request.expected_target = None;
    request.creates_target = false;
    request.build_job_id = None;
}

/// The commit a land would build on, and whether the target ref has to be
/// created. Only a `mast/int/...` branch that never `existed` may be created:
/// recreating a deleted one from a base could drop changes recorded as landed.
fn current_target(
    repo: &Path,
    target_ref: &str,
    base_ref: &str,
    existed: bool,
) -> Result<(String, bool), MergeQueueError> {
    if let Some(head) = git::commit_id(repo, target_ref)? {
        return Ok((head, false));
    }
    if existed {
        return Err(invalid(format!(
            "target ref {target_ref} was deleted; restore it before landing on it"
        )));
    }
    if !target_ref.starts_with("refs/heads/mast/int/") {
        return Err(invalid(format!("target ref {target_ref} does not exist")));
    }
    let base = git::commit_id(repo, base_ref)?
        .ok_or_else(|| invalid(format!("baseRef {base_ref:?} is not a commit here")))?;
    Ok((base, true))
}

fn conflict_reason(paths: &[String]) -> String {
    let shown: Vec<&str> = paths.iter().take(10).map(String::as_str).collect();
    let more = paths.len().saturating_sub(shown.len());
    let suffix = if more > 0 {
        format!(" and {more} more")
    } else {
        String::new()
    };
    format!("merge conflicts in {}{suffix}", shown.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_recovery_retries_failed_publication_with_the_ref_already_present() {
        use crate::build_jobs::{BuildJobsConfig, HostProfile, ListFilter};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let repo = root.join("repo");
        fs::create_dir(&repo).unwrap();
        git::run(&repo, &["init", "-q", "-b", "main"]).unwrap();
        git::run(&repo, &["commit", "--allow-empty", "-qm", "base"]).unwrap();
        let base = git::run(&repo, &["rev-parse", "HEAD"]).unwrap();
        git::run(&repo, &["checkout", "-qb", "worker"]).unwrap();
        fs::write(repo.join("worker.txt"), "tested change\n").unwrap();
        git::run(&repo, &["add", "worker.txt"]).unwrap();
        git::run(&repo, &["commit", "-qm", "worker"]).unwrap();
        let tested = git::run(&repo, &["rev-parse", "HEAD"]).unwrap();
        git::run(&repo, &["checkout", "-q", "main"]).unwrap();

        let builds = BuildJobs::builder(BuildJobsConfig::new(
            root.join("builds"),
            vec![HostProfile::local(root.to_path_buf())],
        ))
        .open()
        .unwrap();
        let queue_dir = root.join("queue");
        let queue = MergeQueue::open(&queue_dir, builds.clone()).unwrap();
        let accepted = queue
            .submit(NewLandRequest {
                repo: repo.clone(),
                project_id: "proj".into(),
                work_item_id: "item".into(),
                branch: "worker".into(),
                tested_sha: tested.clone(),
                base_ref: base,
                target_ref: "mast/int/proj/lead".into(),
                changelog_fragment: None,
                doc_deltas: Vec::new(),
                build: BuildSpec {
                    argv: vec!["true".into()],
                    timeout_secs: None,
                    awaiting_approval: false,
                },
                owner: BuildOwner {
                    chat_id: "chat".into(),
                    space_id: "space".into(),
                    device_id: "device".into(),
                },
                routing: None,
            })
            .unwrap();
        let intent = record_pin_intent(&queue.inner.root, &accepted).unwrap();
        let reference = pin(&accepted.id, "tested");
        let git_dir = Path::new(&accepted.repo);
        git::run(git_dir, &["update-ref", "-d", &reference, &tested]).unwrap();
        assert_eq!(git::tested_pin_oid(git_dir, &reference).unwrap(), None);
        drop(queue);

        // Recovery creates the ref, then the publication flush fails. On the
        // next step the ref already exists and the flush must still succeed.
        git::FAIL_PIN_DIRECTORY_SYNC.set(true);
        let queue = MergeQueue::open(&queue_dir, builds.clone()).unwrap();
        assert_eq!(
            git::tested_pin_oid(git_dir, &reference).unwrap(),
            Some(tested.clone())
        );
        assert!(intent.exists());
        let outcome = queue.step(&accepted.repo, &accepted.target_ref).unwrap();
        let StepOutcome::Waiting { request_id, reason } = outcome else {
            panic!("the request must wait for the publication sync: {outcome:?}");
        };
        assert_eq!(request_id, accepted.id);
        assert!(reason.contains("injected pin directory sync failure"), "{reason}");
        assert!(intent.exists());
        assert!(builds.list(&ListFilter::default()).unwrap().is_empty());

        git::FAIL_PIN_DIRECTORY_SYNC.set(false);
        assert_eq!(
            queue.step(&accepted.repo, &accepted.target_ref).unwrap(),
            StepOutcome::Advanced {
                request_id: accepted.id,
                state: LandState::Building,
            },
        );
        assert!(!intent.exists());
        assert_eq!(git::tested_pin_oid(git_dir, &reference).unwrap(), Some(tested));
    }

    #[test]
    fn only_main_and_integration_branches_may_be_targets() {
        for (given, full) in [
            ("main", "refs/heads/main"),
            ("refs/heads/main", "refs/heads/main"),
            ("mast/int/proj/lead-1", "refs/heads/mast/int/proj/lead-1"),
        ] {
            assert_eq!(normalize_target_ref(given).unwrap(), full);
        }
        for bad in [
            "",
            "master",
            "/main",
            "refs/tags/main",
            "mast/int/proj",
            "mast/int/proj/lead/extra",
            "mast/int/../main",
            "mast/int/proj/-x",
            "mast/int/proj/x.lock",
            "mast/int/proj/a b",
        ] {
            assert!(normalize_target_ref(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_landing_counts_for_main_and_the_projects_own_integration_branches() {
        for (target, project, counts) in [
            ("refs/heads/main", "proj", true),
            ("main", "proj", true),
            ("refs/heads/mast/int/proj/lead", "proj", true),
            ("mast/int/proj/lead-2", "proj", true),
            ("refs/heads/mast/int/other/lead", "proj", false),
            ("refs/heads/mast/int/proj", "proj", false),
            ("refs/heads/mast/int/proj/", "proj", false),
            ("refs/heads/mast/int/pro/lead", "proj", false),
            ("refs/heads/feature", "proj", false),
        ] {
            assert_eq!(
                lands_for_project(target, project),
                counts,
                "{target} {project}"
            );
        }
    }

    #[test]
    fn work_item_ids_must_be_safe_file_names() {
        assert!(safe_id("cadfc6b3-bfed_1"));
        for bad in ["", "../x", "a/b", "a.md", &"a".repeat(129)] {
            assert!(!safe_id(bad), "{bad}");
        }
    }
}
