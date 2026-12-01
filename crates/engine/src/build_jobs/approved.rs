//! Approved builds: an approving review verdict recorded durably, turned into exactly one build
//! job by a sweep that needs no chat. The design, the failure matrix and the reviewer's points
//! are in `docs/internal/approved-build-recovery-matrix.md`; rows are cited here as R1 to R14.
//!
//! The SQL is in `store/approved.rs`. The engine supplies what only it can know (rule matching,
//! approval cards, repository reads, chat liveness) through [`ApprovedBuildHost`].

use super::{BuildJobError, BuildJobs, HostKind, Job, JobState, NewJob, store::InsertExtras};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Refused intake calls kept per caller chat, and in all (matrix V2).
pub const REFUSAL_KEEP_PER_CALLER: i64 = 20;
pub const REFUSAL_KEEP_TOTAL: i64 = 500;

/// How long a commit that did not resolve is left alone before the sweep asks git again.
const SHA_RECHECK_MS: i64 = 30_000;

fn lock_map<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// How long after a job is cancelled the sweep still makes sure its approval card is closed.
const CARD_CLOSE_WINDOW_MS: i64 = 60 * 60 * 1000;

/// The command a Manager froze for an item's approved builds. It has no env field, so an env
/// suite cannot be expressed. `head_sha` is the approved commit, supplied per approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrozenSpec {
    pub argv: Vec<String>,
    pub cwd: String,
    pub worktree_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub device_id: String,
}

impl FrozenSpec {
    /// Covers what the build does and nothing about where it was frozen: the command, the host
    /// and the timeout. A successor Manager that freezes the same command from another directory,
    /// branch or device gets the same hash, so it blocks no approval. A changed command, host or
    /// timeout is a new suite.
    pub fn hash(&self) -> String {
        let identity = serde_json::json!([self.argv, self.host, self.timeout_secs]);
        format!("{:x}", Sha256::digest(identity.to_string().as_bytes()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrozenSuite {
    pub item: String,
    pub space_id: String,
    pub suite_id: String,
    pub argv_hash: String,
    pub spec: FrozenSpec,
    pub frozen_by: String,
    pub frozen_at: i64,
}

impl FrozenSuite {
    pub fn new(item: &str, space_id: &str, suite_id: &str, spec: FrozenSpec, frozen_by: &str) -> Self {
        Self {
            item: item.to_owned(),
            space_id: space_id.to_owned(),
            suite_id: suite_id.to_owned(),
            argv_hash: spec.hash(),
            spec,
            frozen_by: frozen_by.to_owned(),
            frozen_at: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovedState {
    Pending,
    Enqueued,
    Blocked,
    Withdrawn,
    Superseded,
}

impl ApprovedState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Enqueued => "enqueued",
            Self::Blocked => "blocked",
            Self::Withdrawn => "withdrawn",
            Self::Superseded => "superseded",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "pending" => Self::Pending,
            "enqueued" => Self::Enqueued,
            "blocked" => Self::Blocked,
            "withdrawn" => Self::Withdrawn,
            "superseded" => Self::Superseded,
            _ => return None,
        })
    }
}

/// One accepted approval: K plus generation (matrix, Identity).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedBuild {
    pub id: String,
    pub item: String,
    pub space_id: String,
    pub sha: String,
    pub suite_id: String,
    pub argv_hash: String,
    pub generation: i64,
    pub spec: Option<FrozenSpec>,
    pub repo_dir: String,
    pub decided_by: Option<String>,
    pub rule_id: Option<String>,
    pub needs_card: bool,
    pub owner_chat: String,
    pub wake_target: String,
    pub job_id: Option<String>,
    pub state: ApprovedState,
    pub reason: Option<String>,
    /// `(order_started_at, order_op)` orders the dispatches that approved this item (R7). It sits
    /// on the row, so a withdrawn row still orders.
    pub order_started_at: i64,
    pub order_op: String,
    pub flagged: Option<String>,
    pub cancelled_by_withdraw: bool,
    pub created_at: i64,
    pub updated_at: i64,
    /// The branch the approved commit was the head of when it was reviewed; empty when unknown.
    /// The sweep supersedes the row if the branch has moved on (R7).
    pub branch: String,
}

impl ApprovedBuild {
    /// The idempotency key of this row's job. Stable for a K and generation.
    pub fn op_id(&self) -> String {
        let text = format!(
            "approved-build\0{}\0{}\0{}\0{}\0{}",
            self.item, self.sha, self.suite_id, self.argv_hash, self.generation
        );
        format!("approved-build:{:x}", Sha256::digest(text.as_bytes()))
    }

    /// What the row reads as, derived from its job where there is one (R11).
    pub fn view_state(&self, job: Option<&Job>) -> &'static str {
        match (self.state, job) {
            // A start the host refused, such as a checkout of a commit it does not have, ends the
            // job `failed` before any process existed. It reads `blocked`, because the next step
            // is the Manager's `retry` once the commit is on the host (R6, matrix "Host cannot
            // fetch the commit"). Structured evidence only: no pid, exit code or signal.
            (ApprovedState::Enqueued, Some(job)) if job.failed_before_start() => "blocked",
            (ApprovedState::Enqueued, Some(job)) => match job.state {
                JobState::Cancelled => "cancelled",
                JobState::AwaitingApproval => "awaiting_approval",
                JobState::Queued => "queued",
                JobState::Running => "running",
                JobState::Succeeded => "succeeded",
                JobState::Failed => "failed",
                JobState::TimedOut => "timed_out",
                JobState::Lost => "lost",
            },
            (state, _) => state.as_str(),
        }
    }

    /// Why the row reads as it does, when the job says more than the row's own reason.
    pub fn view_reason(&self, job: Option<&Job>) -> Option<String> {
        match (self.state, job) {
            (ApprovedState::Enqueued, Some(job)) if job.failed_before_start() => Some(
                "the build host could not start it, for example because it does not have the commit; \
                 push the commit to the host's repository, then retry"
                    .to_owned(),
            ),
            _ => self.reason.clone(),
        }
    }
}

impl Job {
    /// The job ended `failed` before any process existed on the host: no pid, exit code or signal.
    pub fn failed_before_start(&self) -> bool {
        self.state == JobState::Failed && self.pid.is_none() && self.exit_code.is_none() && self.signal.is_none()
    }
}

/// What intake knows about the approving dispatch, copied from the engine's own records.
#[derive(Debug, Clone)]
pub struct Binding {
    pub item: String,
    pub space_id: String,
    /// The full 40-hex commit, lower case.
    pub sha: String,
    pub repo_dir: String,
    pub reviewer_chat: String,
    pub dispatch_op_id: String,
    pub dispatch_started_at: i64,
    pub owner_chat: String,
    /// The implementer's branch whose head the commit was; empty when unknown.
    pub branch: String,
}

/// The coordinator's rule-or-card decision for a row (P5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub decided_by: String,
    /// The matching Space approval rule ids; `None` means the row raises an approval card.
    pub rule_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntakeKind {
    Recorded,
    Refused,
    Withdrawn,
    NoChange,
    /// The suite the caller read is no longer the frozen one; read it again and retry.
    SuiteChanged,
}

#[derive(Debug, Clone)]
pub struct Intake {
    pub kind: IntakeKind,
    pub row: Option<ApprovedBuild>,
    pub reason: Option<String>,
    pub job_id: Option<String>,
    pub replay: bool,
    /// Jobs this call cancelled (a superseded or withdrawn queued build); their cards are closed.
    pub cancelled: Vec<Job>,
}

impl Intake {
    pub(crate) fn of(kind: IntakeKind) -> Self {
        Self { kind, row: None, reason: None, job_id: None, replay: false, cancelled: Vec::new() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    /// This chat's waiter left; another chat still waits on the job.
    Detached,
    /// The sole waiter left a job that had not started, and the job ended `cancelled`.
    Cancelled,
    /// The job is running; nothing changed.
    Running,
    /// The job is already terminal or gone.
    Finished,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShaCheck {
    Resolved,
    Missing,
    Unreadable(String),
}

/// Where an implementer's branch stands in the repository (R7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadCheck {
    At(String),
    Missing,
    Unreadable(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerCheck {
    Live,
    MovedTo(String),
    Gone,
}

/// What the sweep needs from the engine: everything that is not SQLite.
pub trait ApprovedBuildHost: Send + Sync {
    /// Whether the full `sha` is a commit in `repo_dir` (R9).
    fn resolve_sha(&self, repo_dir: &str, sha: &str) -> ShaCheck;
    /// The chat whose Space rules decide a no-suite row at bind time: the chat that froze the
    /// suite, or the item's current Manager when it is gone (P5).
    fn deciding_chat(&self, frozen_by: &str, space_id: &str, item: &str) -> Option<String>;
    /// The matching Space approval rule ids for the frozen command, if any, as the chat that
    /// froze it would be allowed (used when a row is bound at intake).
    fn decide(&self, chat: &str, spec: &FrozenSpec) -> Option<String>;
    /// The matching Space approval rule ids for the frozen command, matched with no chat. The
    /// sweep re-reads the decision with this just before a job is created, so no chat has to be
    /// live; no match means the build goes to an approval card.
    fn decide_in_space(&self, space_id: &str, spec: &FrozenSpec) -> Option<String>;
    /// Whether the owner chat is still live (P4).
    fn owner_check(&self, chat: &str) -> OwnerCheck;
    /// The owner moved: move the open approval cards that follow the work.
    fn owner_moved(&self, from: &str, to: &str);
    /// The full commit `branch` points at in `repo_dir` (R7).
    fn branch_head(&self, repo_dir: &str, branch: &str) -> HeadCheck;
    /// Make sure the approval card of an `awaiting_approval` job exists and is open, through its
    /// idempotent dedupe key (R2). The engine raises it under the item's live Manager chat, and
    /// only from inside the sweep.
    fn ensure_card(&self, row: &ApprovedBuild, job: &Job) -> Result<(), String>;
    /// Close the card of a cancelled job, if one is open.
    fn close_card(&self, job: &Job);
    fn record_rule_use(&self, owner: &str, rule_ids: &str, command: &str);
}

impl BuildJobs {
    pub fn freeze_suite(&self, suite: &FrozenSuite) -> Result<(), BuildJobError> {
        self.inner.store.freeze_suite(suite, self.now())
    }

    pub fn frozen_suite(&self, item: &str) -> Result<Option<FrozenSuite>, BuildJobError> {
        self.inner.store.frozen_suite(item)
    }

    pub fn record_approval(
        &self,
        binding: &Binding,
        suite: Option<&FrozenSuite>,
        decision: Option<&Decision>,
    ) -> Result<Intake, BuildJobError> {
        let out = self.inner.store.approve_verdict(binding, suite, decision, self.now())?;
        self.inner.notify.notify_one();
        Ok(out)
    }

    pub fn record_rejection(&self, binding: &Binding) -> Result<Intake, BuildJobError> {
        self.inner.store.reject_verdict(binding, self.now())
    }

    pub fn record_refusal(&self, caller: &str, reason: &str, detail: &str) -> Result<(), BuildJobError> {
        self.inner.store.record_refusal(caller, reason, detail, self.now())
    }

    pub fn approved_build(&self, id: &str) -> Result<Option<ApprovedBuild>, BuildJobError> {
        self.inner.store.approved_build(id)
    }

    pub fn approved_builds_for_item(&self, item: &str) -> Result<Vec<ApprovedBuild>, BuildJobError> {
        self.inner.store.approved_builds_for_item(item)
    }

    pub fn approvers_of(&self, row_id: &str) -> Result<Vec<String>, BuildJobError> {
        self.inner.store.approvers_of(row_id)
    }

    pub fn refusals_of(&self, caller: &str) -> Result<Vec<(String, String)>, BuildJobError> {
        self.inner.store.refusals_of(caller)
    }

    /// Leave a job's waiter, cancelling the job only when this chat is its sole waiter and it has
    /// not started (P3).
    pub fn cancel_if_sole_waiter(&self, job_id: &str, chat_id: &str) -> Result<CancelOutcome, BuildJobError> {
        self.inner.store.cancel_if_sole_waiter(job_id, chat_id, self.now())
    }

    /// The Manager withdraws the requests for a commit that have not started building. Returns how
    /// many it withdrew and the queued jobs it cancelled; a running build is cancelled with
    /// `build_cancel`.
    pub fn withdraw_approved(&self, item: &str, sha: &str) -> Result<(usize, Vec<Job>), BuildJobError> {
        self.inner.store.withdraw_by_manager(item, sha, self.now())
    }

    /// The coordinator's explicit retry (R10).
    pub fn retry_approved(
        &self,
        item: &str,
        sha: &str,
        suite_id: &str,
        coordinator: &str,
        operation: &str,
    ) -> Result<Result<(ApprovedBuild, Vec<Job>), String>, BuildJobError> {
        let Some(current) = self.inner.store.frozen_suite(item)? else {
            return Ok(Err("this item has no frozen suite".to_owned()));
        };
        self.inner
            .store
            .retry_build(item, sha, suite_id, coordinator, &current, operation, self.now())
    }

    /// Check a frozen spec against the build-jobs host profiles, as `enqueue` would (R13, P6).
    /// The reason is what a coordinator or the sweep reads.
    pub fn check_spec(&self, spec: &FrozenSpec) -> Result<(), String> {
        let host_id = spec.host.clone().unwrap_or_else(|| self.inner.cfg.default_host.clone());
        let Some(profile) = self.inner.cfg.host(&host_id) else {
            return Err(format!("unknown build host {host_id}"));
        };
        match &profile.kind {
            HostKind::Remote(_) => {
                if spec.argv.first().map(String::as_str) != Some("cargo") {
                    return Err("only cargo commands run on a remote build host".to_owned());
                }
                Ok(())
            }
            HostKind::Local { .. } => {
                Err("an approved build needs a remote build host that can fence a lost start".to_owned())
            }
        }
    }

    /// One sweep over the approved builds (R2 to R14). It needs no chat; every step is a
    /// transaction or an idempotent call, so a crash anywhere leaves the next sweep to finish.
    pub fn sweep_approved(&self, host: &dyn ApprovedBuildHost) {
        let since = self.now() - CARD_CLOSE_WINDOW_MS;
        let rows = match self.inner.store.sweep_rows(since) {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, "approved build sweep could not read its rows");
                return;
            }
        };
        for row in rows {
            if self.stopping() {
                return;
            }
            if let Err(error) = self.sweep_row(host, row.clone()) {
                tracing::warn!(row = %row.id, %error, "approved build sweep step failed");
            }
        }
    }

    fn sweep_row(&self, host: &dyn ApprovedBuildHost, mut row: ApprovedBuild) -> Result<(), BuildJobError> {
        let store = &self.inner.store;
        let now = self.now();
        // P4: a retired owner hands the row, its waiter and its card to the successor.
        if let OwnerCheck::MovedTo(next) = host.owner_check(&row.owner_chat) {
            // The card moves first and is idempotent: a crash before the row moves leaves the
            // retired owner still retired, so the next sweep moves both again.
            host.owner_moved(&row.owner_chat, &next);
            if store.repoint_owner(&row.id, &row.owner_chat, &next, now)? {
                row.owner_chat = next;
                row.wake_target = row.owner_chat.clone();
            }
        }
        match row.state {
            ApprovedState::Enqueued => self.sweep_linked(host, &row),
            ApprovedState::Pending | ApprovedState::Blocked if row.spec.is_none() => {
                self.bind_row(host, &row, now)
            }
            ApprovedState::Pending | ApprovedState::Blocked => self.start_row(host, &row, now),
            ApprovedState::Withdrawn | ApprovedState::Superseded => {
                // A crash after a withdraw cancelled its job and before the card closed.
                if let Some(job) = row.job_id.as_deref().and_then(|id| self.get(id).ok())
                    && job.state == JobState::Cancelled
                {
                    host.close_card(&job);
                }
                Ok(())
            }
        }
    }

    /// A row that has its job: keep its card in step with the job (R2, R3).
    fn sweep_linked(&self, host: &dyn ApprovedBuildHost, row: &ApprovedBuild) -> Result<(), BuildJobError> {
        let Some(job) = row.job_id.as_deref().and_then(|id| self.get(id).ok()) else {
            return Ok(());
        };
        match job.state {
            JobState::AwaitingApproval if row.needs_card => {
                if let Err(error) = host.ensure_card(row, &job) {
                    tracing::warn!(job = %job.id, %error, "approval card could not be raised; the sweep retries");
                }
            }
            JobState::Cancelled => host.close_card(&job),
            _ => {}
        }
        Ok(())
    }

    /// A no-suite row binds to the item's frozen suite and gets its rule-or-card decision (V2).
    fn bind_row(&self, host: &dyn ApprovedBuildHost, row: &ApprovedBuild, now: i64) -> Result<(), BuildJobError> {
        let Some(frozen) = self.inner.store.frozen_suite(&row.item)? else { return Ok(()) };
        let Some(chat) = host.deciding_chat(&frozen.frozen_by, &row.space_id, &row.item) else { return Ok(()) };
        let decision = Decision { decided_by: chat.clone(), rule_id: host.decide(&chat, &frozen.spec) };
        match self.inner.store.bind_no_suite(&row.id, &frozen, &decision, now) {
            Ok(cancelled) => {
                for job in &cancelled {
                    host.close_card(job);
                }
                Ok(())
            }
            // The suite changed since the match, or the row moved on: the next sweep tries again.
            Err(BuildJobError::NotFound(_)) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// A waiting row: validate, then enqueue (or replay, or adopt) in one transaction (R2, R9, R12).
    fn start_row(&self, host: &dyn ApprovedBuildHost, row: &ApprovedBuild, now: i64) -> Result<(), BuildJobError> {
        let store = &self.inner.store;
        let Some(spec) = row.spec.clone() else { return Ok(()) };
        let block = |reason: &str| store.set_blocked(&row.id, reason, now);
        match store.frozen_suite(&row.item)? {
            Some(frozen) if frozen.suite_id == row.suite_id && frozen.argv_hash == row.argv_hash => {}
            _ => return block("the frozen suite changed since this approval"),
        }
        if let Err(reason) = self.check_spec(&spec) {
            return block(&reason);
        }
        // A commit or branch that did not check out is asked about again only every so often, so a
        // stale ref does not cost a git spawn per row every sweep.
        let key = format!("approved-sha:{}", row.id);
        let recheck_at = lock_map(&self.inner.probe_backoff).get(&key).copied().unwrap_or(0);
        if row.state == ApprovedState::Blocked && now < recheck_at {
            return Ok(());
        }
        let blocker = match host.resolve_sha(&row.repo_dir, &row.sha) {
            ShaCheck::Resolved => None,
            ShaCheck::Missing => Some(format!("commit {} does not resolve in the repository", row.sha)),
            ShaCheck::Unreadable(error) => Some(format!("the repository could not be read: {error}")),
        };
        if let Some(reason) = blocker {
            lock_map(&self.inner.probe_backoff).insert(key, now + SHA_RECHECK_MS);
            return block(&reason);
        }
        // R7: the commit was the head of the implementer's branch when it was reviewed. A branch
        // that has moved on supersedes the row before it has a job; one that cannot be read blocks it.
        if !row.branch.is_empty() {
            match host.branch_head(&row.repo_dir, &row.branch) {
                HeadCheck::At(head) if head == row.sha => {}
                HeadCheck::At(head) => {
                    lock_map(&self.inner.probe_backoff).remove(&key);
                    store.set_superseded(&row.id, &format!("branch {} moved to {head}", row.branch), now)?;
                    return Ok(());
                }
                HeadCheck::Missing => {
                    lock_map(&self.inner.probe_backoff).insert(key, now + SHA_RECHECK_MS);
                    return block(&format!("branch {} does not exist in the repository", row.branch));
                }
                HeadCheck::Unreadable(error) => {
                    lock_map(&self.inner.probe_backoff).insert(key, now + SHA_RECHECK_MS);
                    return block(&format!("the branch {} could not be read: {error}", row.branch));
                }
            }
        }
        lock_map(&self.inner.probe_backoff).remove(&key);
        if row.state == ApprovedState::Blocked {
            store.set_pending(&row.id, now)?;
        }
        // P5, R12: a rule that no longer matches at dispatch sends the build to a card, never to
        // `blocked`. The decision is kept on the row so a restart raises the same card.
        let (rule_id, needs_card) = match &row.rule_id {
            Some(_) => match host.decide_in_space(&row.space_id, &spec) {
                Some(rule) => (Some(rule), false),
                None => (None, true),
            },
            None => (None, true),
        };
        if rule_id != row.rule_id {
            store.set_decision(&row.id, rule_id.as_deref(), now)?;
        }
        let new = NewJob {
            op_id: row.op_id(),
            chat_id: row.owner_chat.clone(),
            run_id: None,
            space_id: row.space_id.clone(),
            device_id: spec.device_id.clone(),
            host: spec.host.clone(),
            worktree_key: spec.worktree_key.clone(),
            cwd: spec.cwd.clone(),
            branch: spec.branch.clone(),
            head_sha: Some(row.sha.clone()),
            argv: spec.argv.clone(),
            label: Some(format!("approved build {}", &row.sha[..row.sha.len().min(12)])),
            wake: true,
            timeout_secs: spec.timeout_secs,
            awaiting_approval: needs_card,
            ..Default::default()
        };
        let extras = InsertExtras { link_row: Some(&row.id), adopt_running: true };
        let queued = match self.enqueue_with(new, &extras) {
            Ok(queued) => queued,
            // R12: a limit leaves the row pending; the sweep tries again.
            Err(BuildJobError::Limit(_)) => return Ok(()),
            // The row was withdrawn or linked meanwhile.
            Err(BuildJobError::NotFound(_)) => return Ok(()),
            Err(BuildJobError::OperationConflict(_)) => {
                return block("this approval's job key was used for a different command");
            }
            Err(BuildJobError::Invalid(reason)) => return block(&reason),
            Err(error) => return Err(error),
        };
        // A replay or an adopted twin is a link: no second rule-use record, no second job.
        if !queued.replay
            && !queued.coalesced
            && let Some(rule) = &rule_id
        {
            host.record_rule_use(&row.owner_chat, rule, &shell_words::join(&spec.argv));
        }
        if queued.job.state == JobState::AwaitingApproval
            && let Err(error) = host.ensure_card(row, &queued.job)
        {
            tracing::warn!(job = %queued.job.id, %error, "approval card could not be raised; the sweep retries");
        }
        Ok(())
    }
}
