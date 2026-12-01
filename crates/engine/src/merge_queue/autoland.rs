//! Auto-landing onto local integration refs.
//!
//! A Manager arms one lane, `(project, lead)`. While it is armed, requests that
//! a completion submitted (they carry [`LandRequest::auto`]) are stepped by the
//! driver and may land on that lane's local `mast/int/<project>/<lead>` ref.
//! Nothing here pushes, and nothing here names `origin`, `v0.3.0` or
//! `david-rolling`: promotion past the local integration ref stays a manual
//! fast-forward. `main` is never an auto target.
//!
//! The pieces:
//!
//! - [`ArmRecord`]: the durable arm state, with a generation that a hand-off
//!   or a disarm bumps, and the consecutive-strike counter ([`STRIKE_LIMIT`]).
//! - [`MergeQueue::arm`], [`MergeQueue::disarm`]: the only writers. Who may
//!   call them is decided by the host (a Manager chat); the queue records who
//!   did.
//! - Land guards ([`MergeQueue::auto_guard`]): checked in `try_land`, under the
//!   change lock, right before the ref moves.
//! - [`MergeQueue::tick_auto`] and [`spawn_driver`]: step the armed lanes only.
//! - [`AutolandPolicy`]: the checks that need the registry (is the arming
//!   Manager still the Manager, is a Required Action open on the item) and
//!   the Manager notice for a landing.

use super::{
    BuildSpec, LandRequest, LandState, LandedRecord, MergeQueue, MergeQueueError, StepOutcome,
    git, invalid, normalize_target_ref, now_ms,
};
use super::terminal::{InfraKind, TerminalOutcome};
use crate::build_jobs::JobState;
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, sync::Arc, time::Duration};

/// Consecutive failed auto attempts that disarm a lane.
pub const STRIKE_LIMIT: u32 = 3;
/// How long the driver sleeps between passes while a lane is armed.
const DRIVER_PERIOD: Duration = Duration::from_secs(15);

/// The durable state of one lane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArmRecord {
    pub project_id: String,
    pub lead: String,
    /// The repository's canonical common git directory.
    pub repo: String,
    /// Full ref: `refs/heads/mast/int/<project>/<lead>`.
    pub integration_ref: String,
    pub build: BuildSpec,
    pub armed: bool,
    /// The Manager chat that armed the lane. When it is no longer the
    /// Manager, the lane reads unarmed until the successor arms it again.
    pub armer_chat_id: String,
    /// The Manager accepts a reviewer of the implementer's own model family.
    #[serde(default)]
    pub accept_same_family_reviewer: bool,
    /// Bumped by every arm, disarm and automatic disarm.
    pub arm_generation: u64,
    /// Consecutive failed auto attempts since the last landing or arm.
    #[serde(default)]
    pub strikes: u32,
    pub armed_at: i64,
    #[serde(default)]
    pub disarm_reason: Option<String>,
    pub updated_at: i64,
}

/// What a Manager asks for when arming a lane.
#[derive(Debug, Clone)]
pub struct ArmRequest {
    pub project_id: String,
    pub lead: String,
    /// Any checkout of the repository.
    pub repo: PathBuf,
    pub build: BuildSpec,
    pub armer_chat_id: String,
    pub accept_same_family_reviewer: bool,
    /// The generation the caller last saw: 0 for a lane never armed. Arming
    /// succeeds only from that generation; the replay of an arm that already
    /// took is a no-op, and a replay after a later disarm is refused.
    pub expected_generation: u64,
}

/// The integration branch of `(project, lead)` if `target_ref` is exactly one,
/// with or without `refs/heads/`. `main` and every other ref are `None`.
pub fn auto_lead(target_ref: &str, project_id: &str) -> Option<String> {
    let short = target_ref.strip_prefix("refs/heads/").unwrap_or(target_ref);
    let (project, lead) = short.strip_prefix("mast/int/")?.split_once('/')?;
    (project == project_id && !lead.is_empty() && !lead.contains('/')).then(|| lead.to_owned())
}

/// The checks that need more than the queue knows.
pub trait AutolandPolicy: Send + Sync {
    /// The arming Manager still holds the project's Manager role.
    fn manager_current(&self, arm: &ArmRecord) -> bool;
    /// A Required Action is open on the item.
    fn action_open(&self, request: &LandRequest) -> bool;
    /// `chat` is a reviewer dispatched for the request's item. A verdict from
    /// any other chat is not accepted.
    fn is_reviewer(&self, request: &LandRequest, chat: &str) -> bool;
    /// An auto request landed. Called after the change lock is released, at
    /// least once per landing; it must be idempotent per `request.id`.
    fn landed(&self, request: &LandRequest, landing: &LandedRecord);
}

/// Why a guard stops an auto land.
#[derive(Debug)]
pub(super) enum Refusal {
    /// Not now: the request stays where it is with this reason.
    Hold(String),
    /// Never: the request ends failed with this outcome.
    Fail(String, TerminalOutcome),
}

/// Test totals in a build's summary: every `test result:` line is added up.
pub(super) fn test_counts(summary_json: Option<&str>) -> Option<(u64, u64)> {
    let summary = summary_json?;
    let report = serde_json::from_str::<serde_json::Value>(summary)
        .ok()
        .and_then(|value| value.get("report").and_then(|r| r.as_str()).map(str::to_owned))
        .unwrap_or_else(|| summary.to_owned());
    let (mut passed, mut failed, mut seen) = (0u64, 0u64, false);
    for line in report.lines().filter(|line| line.contains("test result:")) {
        seen = true;
        for (number, word) in line.split(';').filter_map(|part| {
            let mut words = part.split_whitespace().rev();
            let word = words.next()?;
            let number = words.next()?.parse::<u64>().ok()?;
            Some((number, word))
        }) {
            match word {
                "passed" => passed += number,
                "failed" => failed += number,
                _ => {}
            }
        }
    }
    seen.then_some((passed, failed))
}

/// Whether any commit message in `range` carries an AI attribution trailer.
fn ai_trailer(repo: &std::path::Path, range: &str) -> Result<Option<String>, MergeQueueError> {
    let messages = git::run(repo, &["log", "--format=%B%x00", range])?;
    for message in messages.split('\0') {
        for line in message.lines() {
            let lower = line.trim().to_ascii_lowercase();
            let names_a_model = ["claude", "anthropic", "codex", "openai", "gpt", "gemini", "copilot"]
                .iter()
                .any(|name| lower.contains(name));
            if (lower.starts_with("co-authored-by:") && names_a_model)
                || lower.contains("generated with [claude")
                || lower.contains("generated with claude")
            {
                return Ok(Some(line.trim().to_owned()));
            }
        }
    }
    Ok(None)
}

impl MergeQueue {
    /// The installed policy.
    pub fn set_autoland_policy(&self, policy: Arc<dyn AutolandPolicy>) {
        *self.inner.policy.lock().unwrap_or_else(|e| e.into_inner()) = Some(policy);
        self.inner.arm_wake.notify_one();
    }

    pub(super) fn policy(&self) -> Option<Arc<dyn AutolandPolicy>> {
        self.inner.policy.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The arm record of a lane, if it was ever armed.
    pub fn arm_record(&self, project_id: &str, lead: &str) -> Result<Option<ArmRecord>, MergeQueueError> {
        self.inner.store.arm(project_id, lead)
    }

    /// Every lane ever armed.
    pub fn arm_records(&self) -> Result<Vec<ArmRecord>, MergeQueueError> {
        self.inner.store.arms()
    }

    /// Whether the arm store can be read. The completion hook and the driver
    /// are installed only when it can: an unreadable or newer store fails closed.
    pub fn arm_store_readable(&self) -> bool {
        self.inner.store.arms().is_ok()
    }

    /// Arm (or re-arm) a lane from the generation the caller saw. The integration ref must already exist: arming
    /// never creates it, and never accepts `main`.
    pub fn arm(&self, request: ArmRequest) -> Result<ArmRecord, MergeQueueError> {
        let integration_ref =
            normalize_target_ref(&format!("mast/int/{}/{}", request.project_id, request.lead))?;
        if auto_lead(&integration_ref, &request.project_id).as_deref() != Some(request.lead.as_str()) {
            return Err(invalid("only mast/int/<project>/<lead> can be armed"));
        }
        if request.build.argv.is_empty() || request.build.awaiting_approval {
            return Err(invalid("arming needs a build command an approval rule already allows"));
        }
        let repo = git::common_dir(&request.repo)?;
        if git::commit_id(&repo, &integration_ref)?.is_none() {
            return Err(invalid(format!("{integration_ref} does not exist; create it before arming")));
        }
        let _changes = self.changes();
        let current = self.inner.store.arm(&request.project_id, &request.lead)?;
        let seen = current.as_ref().map_or(0, |arm| arm.arm_generation);
        if seen != request.expected_generation {
            if let Some(arm) = &current
                && arm.armed
                && arm.arm_generation == request.expected_generation + 1
                && arm.armer_chat_id == request.armer_chat_id
                && arm.build == request.build
                && arm.accept_same_family_reviewer == request.accept_same_family_reviewer
            {
                return Ok(arm.clone());
            }
            return Err(invalid(format!(
                "the lane is at generation {seen}, not {}; read it and arm again",
                request.expected_generation
            )));
        }
        let now = now_ms();
        let record = ArmRecord {
            project_id: request.project_id,
            lead: request.lead,
            repo: repo.to_string_lossy().into_owned(),
            integration_ref,
            build: request.build,
            armed: true,
            armer_chat_id: request.armer_chat_id,
            accept_same_family_reviewer: request.accept_same_family_reviewer,
            arm_generation: seen + 1,
            strikes: 0,
            armed_at: now,
            disarm_reason: None,
            updated_at: now,
        };
        if !self.inner.store.save_arm(&record, current.map(|arm| arm.arm_generation))? {
            return Err(invalid("the lane changed while arming; try again"));
        }
        self.inner.arm_wake.notify_one();
        Ok(record)
    }

    /// Disarm a lane. Idempotent: a lane never armed or already disarmed
    /// returns as it is.
    pub fn disarm(
        &self,
        project_id: &str,
        lead: &str,
        reason: &str,
    ) -> Result<Option<ArmRecord>, MergeQueueError> {
        let _changes = self.changes();
        self.disarm_locked(project_id, lead, reason)
    }

    fn disarm_locked(
        &self,
        project_id: &str,
        lead: &str,
        reason: &str,
    ) -> Result<Option<ArmRecord>, MergeQueueError> {
        let Some(mut arm) = self.inner.store.arm(project_id, lead)? else {
            return Ok(None);
        };
        if !arm.armed {
            return Ok(Some(arm));
        }
        let expected = arm.arm_generation;
        arm.armed = false;
        arm.arm_generation += 1;
        arm.disarm_reason = Some(super::cut(reason, 512));
        arm.updated_at = now_ms();
        if !self.inner.store.save_arm(&arm, Some(expected))? {
            return Err(invalid("the lane changed while disarming; try again"));
        }
        Ok(Some(arm))
    }

    /// The arm record of the lane a request lands on, if it is armed and its
    /// Manager still holds the role.
    fn live_arm(&self, request: &LandRequest) -> Result<Option<ArmRecord>, MergeQueueError> {
        let Some(lead) = auto_lead(&request.target_ref, &request.project_id) else {
            return Ok(None);
        };
        let Some(arm) = self.inner.store.arm(&request.project_id, &lead)? else {
            return Ok(None);
        };
        let current = arm.armed
            && arm.repo == request.repo
            && arm.integration_ref == request.target_ref
            && self.policy().is_some_and(|policy| policy.manager_current(&arm));
        Ok(current.then_some(arm))
    }

    /// Everything an auto land needs, checked under the change lock right
    /// before the ref moves. A request that is not `auto` is never guarded.
    pub(super) fn auto_guard(&self, request: &LandRequest) -> Result<(), Refusal> {
        let store_error = |error: MergeQueueError| Refusal::Hold(format!("auto-land guard: {error}"));
        let Some(lead) = auto_lead(&request.target_ref, &request.project_id) else {
            return Err(Refusal::Fail(
                format!(
                    "auto-landing lands only on mast/int/<project>/<lead>, not {}",
                    request.target_ref
                ),
                TerminalOutcome::Infra(InfraKind::Store),
            ));
        };
        let Some(policy) = self.policy() else {
            return Err(Refusal::Hold("auto-landing is not enabled on this engine".into()));
        };
        let Some(arm) = self.live_arm(request).map_err(store_error)? else {
            let why = match self.inner.store.arm(&request.project_id, &lead).map_err(store_error)? {
                Some(arm) if arm.armed => "the arming Manager no longer holds the role; the successor must arm the lane again",
                _ => "the lane is not armed",
            };
            return Err(Refusal::Hold(why.into()));
        };
        let repo = std::path::Path::new(&request.repo);
        let Some(job_id) = request.build_job_id.as_deref() else {
            return Err(Refusal::Hold("no build job is recorded".into()));
        };
        let job = self
            .inner
            .builds
            .get(job_id)
            .map_err(|error| Refusal::Hold(format!("build job unreadable: {error}")))?;
        if job.state != JobState::Succeeded {
            return Err(Refusal::Hold(format!("build job {job_id} is {}", job.state.as_str())));
        }
        match test_counts(job.summary_json.as_deref()) {
            Some((passed, 0)) if passed > 0 => {}
            Some((passed, failed)) => {
                return Err(Refusal::Hold(format!(
                    "the build recorded {passed} passed and {failed} failed tests; auto-landing needs at least one pass and no failure"
                )));
            }
            None => {
                return Err(Refusal::Hold(
                    "the build recorded no test counts; auto-landing needs them".into(),
                ));
            }
        }
        let verdict_by = request.verdict.as_ref().map(|v| v.reviewer_chat_id.as_str());
        if verdict_by.is_none_or(|reviewer| reviewer == request.owner.chat_id) {
            return Err(Refusal::Hold("the reviewer must be a different chat from the implementer".into()));
        }
        match &request.reviewer {
            Some(choice) if choice.is_cross_family() => {}
            Some(choice) if arm.accept_same_family_reviewer && choice.fallback_reason.is_some() => {}
            Some(_) => {
                return Err(Refusal::Hold(
                    "the reviewer shares the implementer's model family and the Manager has not accepted that".into(),
                ));
            }
            None => return Err(Refusal::Hold("no reviewer is recorded".into())),
        }
        let branch_tip = git::commit_id(repo, &format!("refs/heads/{}", request.branch))
            .map_err(store_error)?;
        if branch_tip.as_deref() != Some(request.tested_sha.as_str()) {
            return Err(Refusal::Fail(
                "the worker branch moved after the commit was tested".into(),
                TerminalOutcome::Infra(InfraKind::Contention),
            ));
        }
        if let Some(expected) = request.expected_target.as_deref()
            && let Some(candidate) = request.candidate_sha.as_deref()
            && let Some(line) = ai_trailer(repo, &format!("{expected}..{candidate}")).map_err(store_error)?
        {
            return Err(Refusal::Fail(
                format!("the change carries an AI attribution trailer: {line}"),
                TerminalOutcome::GateFailed,
            ));
        }
        if policy.action_open(request) {
            return Err(Refusal::Hold("a Required Action is open on the item".into()));
        }
        Ok(())
    }

    /// Count the strike or the clear an auto request's end earns its lane.
    /// Only auto attempts count; a replay of the same attempt counts once.
    pub(super) fn account_auto_end(&self, request: &LandRequest) {
        use TerminalOutcome::*;
        if !request.auto {
            return;
        }
        let Some(lead) = auto_lead(&request.target_ref, &request.project_id) else {
            return;
        };
        let outcome = request.terminal.as_ref().map(|terminal| terminal.outcome);
        let result = match outcome {
            Some(Landed) => self.inner.store.clear_strikes(&request.project_id, &lead),
            Some(GateFailed | ReviewRejected | Conflicted) => self
                .inner
                .store
                .add_strike(&request.id, &request.project_id, &lead, STRIKE_LIMIT)
                .map(|_| ()),
            _ => Ok(()),
        };
        if let Err(error) = result {
            tracing::warn!(request = %request.id, %error, "merge queue: could not account an auto-land result");
        }
    }

    /// A forced cancel of an auto request means something is wrong with the
    /// lane: it disarms until a Manager looks.
    pub(super) fn disarm_after_force_cancel(&self, request: &LandRequest) {
        if !request.auto {
            return;
        }
        if let Some(lead) = auto_lead(&request.target_ref, &request.project_id)
            && let Err(error) = self.disarm_locked(
                &request.project_id,
                &lead,
                &format!("auto request {} was force-cancelled", request.id),
            )
        {
            tracing::warn!(request = %request.id, %error, "merge queue: could not disarm after a forced cancel");
        }
    }

    /// Notify the policy of landings of auto requests, once each. Run at
    /// startup so a landing whose notice was lost in a crash is still told.
    pub fn replay_auto_notices(&self) {
        let Some(policy) = self.policy() else { return };
        let Ok(requests) = self.list() else { return };
        for request in requests.into_iter().filter(|r| r.auto && r.state == LandState::Landed) {
            if let Ok(landing) = self.landings(&request.work_item_id).map(|all| {
                all.into_iter().find(|record| record.request_id == request.id)
            }) && let Some(landing) = landing
            {
                policy.landed(&request, &landing);
            }
        }
    }

    /// Step the armed lanes only, and in each the oldest unfinished `auto`
    /// request: an unflagged request at the head never starves it. A lane
    /// whose active request is not `auto` waits for that one to finish.
    pub fn tick_auto(&self) -> Vec<StepOutcome> {
        use std::sync::atomic::Ordering;
        if self
            .inner
            .ticking
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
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
        let arms = match self.inner.store.arms() {
            Ok(arms) => arms,
            Err(error) => {
                tracing::warn!(%error, "merge queue: could not read the arm store");
                return Vec::new();
            }
        };
        let mut outcomes = Vec::new();
        for arm in arms.into_iter().filter(|arm| arm.armed) {
            for _ in 0..super::MAX_STEPS_PER_TICK {
                match self.step_auto(&arm.repo, &arm.integration_ref) {
                    Ok(StepOutcome::Idle) => break,
                    Ok(outcome) => {
                        let stop = matches!(
                            outcome,
                            StepOutcome::Waiting { .. }
                                | StepOutcome::Advanced { state: LandState::Queued, .. }
                        );
                        outcomes.push(outcome);
                        if stop {
                            break;
                        }
                    }
                    Err(error) => {
                        tracing::warn!(repo = %arm.repo, target = %arm.integration_ref, %error, "merge queue: auto step failed");
                        break;
                    }
                }
            }
        }
        outcomes
    }

    /// Whether any armed lane has unfinished auto work.
    pub fn auto_work_pending(&self) -> bool {
        self.inner.store.arms().is_ok_and(|arms| {
            arms.iter().filter(|arm| arm.armed).any(|arm| {
                self.inner
                    .store
                    .first_auto(&arm.repo, &arm.integration_ref)
                    .is_ok_and(|request| request.is_some())
            })
        })
    }

    /// Feed a published review into the auto request it is for. Only an auto
    /// request still awaiting review whose tested commit the review names
    /// takes it, and only the first verdict counts, and only a chat dispatched as the item's
    /// reviewer is heard, so a replayed publish, a
    /// review of a moved commit and a cancelled request are all ignored. A
    /// hint that is neither an approval nor a rejection records nothing.
    pub fn feed_review(&self, reviewer_chat_id: &str, review: &mast_proto::ReviewSidecar) {
        let approved = match review.verdict_hint.as_deref().map(|h| h.trim().to_ascii_lowercase()) {
            Some(h) if matches!(h.as_str(), "approve" | "approved") => true,
            Some(h) if matches!(h.as_str(), "reject" | "rejected" | "request_changes" | "changes_requested") => false,
            _ => return,
        };
        let reviewed = match &review.target {
            Some(mast_proto::ReviewTarget::Branch { head_sha, .. } | mast_proto::ReviewTarget::PullRequest { head_sha, .. }) => head_sha.clone(),
            None => review.pr.head_sha.clone(),
        };
        let reviewed = reviewed.trim().to_ascii_lowercase();
        if reviewed.len() < 7 {
            return;
        }
        let Some(policy) = self.policy() else { return };
        let Ok(all) = self.list() else { return };
        for request in all {
            if !request.auto
                || request.state != LandState::AwaitingReview
                || request.verdict.is_some()
                || !request.tested_sha.starts_with(&reviewed)
                || !policy.is_reviewer(&request, reviewer_chat_id)
            {
                continue;
            }
            let verdict = super::ReviewVerdict {
                approved,
                reviewed_sha: request.tested_sha.clone(),
                reviewer_chat_id: reviewer_chat_id.to_owned(),
                summary: super::cut(&review.summary, 2000),
            };
            let _ = self.record_verdict(&request.id, verdict);
        }
    }

    /// Whether any lane is armed.
    pub fn any_armed(&self) -> bool {
        self.inner.store.arms().is_ok_and(|arms| arms.iter().any(|arm| arm.armed))
    }
}

/// Run [`MergeQueue::tick_auto`] on a task until `cancel` fires. With no lane
/// armed it sleeps until an arm; with one armed it wakes on a landing, an arm,
/// or the slow period.
pub fn spawn_driver(
    queue: MergeQueue,
    cancel: tokio_util::sync::CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut landings = queue.watch_landings();
        let replay = queue.clone();
        drop(tokio::task::spawn_blocking(move || replay.replay_auto_notices()).await);
        loop {
            if cancel.is_cancelled() {
                return;
            }
            let worker = queue.clone();
            let armed = tokio::task::spawn_blocking(move || {
                worker.tick_auto();
                worker.any_armed()
            })
            .await
            .unwrap_or(false);
            let wake = queue.inner.arm_wake.notified();
            tokio::pin!(wake);
            if armed {
                tokio::select! {
                    () = cancel.cancelled() => return,
                    () = &mut wake => {}
                    _ = landings.changed() => {}
                    () = tokio::time::sleep(DRIVER_PERIOD) => {}
                }
            } else {
                tokio::select! {
                    () = cancel.cancelled() => return,
                    () = &mut wake => {}
                }
            }
        }
    })
}
