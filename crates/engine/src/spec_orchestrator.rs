//! The spec loop: one Manager takes a spec from `S0` to a single "Ready to
//! merge" hand-off, and any successor Manager resumes it where it stopped.
//!
//! ```text
//! S0 ingest (pin specSha256) -> S1 clarify (at most 1 decision sheet)
//!   -> S2 decompose + trace (SpecTraceabilityMatrix) -> S3 execute <-> S4 lead merge
//!   -> S5 integrate (multi-target doc re-sync) -> S6 spec audit (<= 3 remediation loops)
//!   -> S7 closeout (archive chats, prune worktrees, raise 1 hand-off)
//! ```
//!
//! The loop owns *order and gates*. What each stage does in the world (launch
//! Leads and workers, land through the merge queue, start the auditor, archive)
//! sits behind [`SpecWorld`], so the machine is tested end to end with a mock
//! and the engine supplies the landed pieces it is built from: the merge queue
//! with the living-docs land hook, [`crate::review_dispatch`]'s `SpecAudit`,
//! [`crate::project_resync`]'s multi-target patches and
//! [`crate::archivable::plan_closeout`].
//!
//! State is saved after every stage, through [`StateStore`] (the registry kind
//! `KIND_ORCHESTRATION_STATES` in the engine). A stage that was interrupted runs
//! again, so every [`SpecWorld`] method must be safe to repeat.

use std::sync::Arc;

use async_trait::async_trait;
use mast_proto::plan::Plan;
use mast_proto::{
    ExecutionScale, LivingDocRow, MAX_AUDIT_REMEDIATIONS, OrchestrationState, SpecStage,
    artifacts::content_hash,
};

use crate::context_slice::PacketTier;
use crate::project_resync::{DocCheck, DocPatch, DocTarget, PatchOutcome, PatchReport, ResyncService};
use crate::archivable::{WorktreeState, closeout_guard};
use crate::review_dispatch::AuditVerdict;
use crate::build_jobs::BuildJobs;
use crate::living_docs::LivingDocStore;
use crate::living_docs::land::merge_queue_hook;
use crate::merge_queue::{MergeQueue, MergeQueueError};
use crate::workspace_host::WorkspaceHost;

/// `S3` and `S4` may alternate this many times before the loop stops.
pub const MAX_EXECUTION_ROUNDS: u32 = 8;

/// The packet cap of a ticket's declared tier, from the engine's own
/// [`PacketTier`]. The plan validator keeps its own copies of these numbers
/// (`mast_proto::plan`); a test pins the two together.
pub fn tier_cap_tokens(tier: u8) -> Option<u32> {
    match tier {
        1 => Some(PacketTier::Tier1.packet_cap_tokens()),
        2 => Some(PacketTier::Tier2.packet_cap_tokens()),
        3 => Some(PacketTier::Tier3.packet_cap_tokens()),
        _ => None,
    }
}

/// The traced plan, checked: valid, with a matrix, and every ticket's context
/// packet within its tier's cap. Returns the `REQ-1..N` ids.
pub fn check_trace(plan: &Plan) -> Result<Vec<String>, String> {
    plan.validate()?;
    let requirements = plan
        .requirements
        .as_deref()
        .filter(|r| !r.is_empty())
        .ok_or("the plan has no requirements matrix (REQ-1..N)")?;
    for ticket in plan.tickets.iter().flatten() {
        let Some(packet) = &ticket.context_packet else { continue };
        let cap = tier_cap_tokens(packet.tier)
            .ok_or_else(|| format!("{}: unknown context packet tier {}", ticket.id, packet.tier))?;
        if packet.estimated_tokens > cap {
            return Err(format!(
                "{}: context packet of {} tokens exceeds the tier {} cap of {cap}",
                ticket.id, packet.estimated_tokens, packet.tier
            ));
        }
    }
    Ok(requirements.iter().map(|r| r.id.clone()).collect())
}

/// Pick the execution scale (plan P5) from the traced plan's tickets.
///
/// - more than 6 tickets, or 2+ subsystems (the first two path components of
///   a ticket's `where`; root files count for none): `HierarchicalSwarm`,
///   up to 4 Leads;
/// - one ticket touching at most 2 files and at most 150 lines:
///   `DirectSingleAgent`, one worker and no Lead;
/// - otherwise `FlatSwarm`: up to 4 workers, no Lead, and `S4` is skipped.
pub fn classify_scale(plan: &Plan) -> ExecutionScale {
    let tickets = plan.tickets.as_deref().unwrap_or_default();
    let mut files = std::collections::BTreeSet::new();
    let mut subsystems = std::collections::BTreeSet::new();
    let mut lines = 0u64;
    for ticket in tickets {
        lines += ticket.size.lines[1];
        for location in &ticket.r#where {
            files.insert(location.path.as_str());
            // A file at the repository root belongs to no subsystem: a plan that
            // touches `Cargo.toml` and `README.md` is not a two-subsystem plan.
            if location.path.contains('/') {
                subsystems.insert(location.path.split('/').take(2).collect::<Vec<_>>().join("/"));
            }
        }
    }
    if tickets.len() > 6 || subsystems.len() >= 2 {
        ExecutionScale::HierarchicalSwarm
    } else if tickets.len() == 1 && files.len() <= 2 && lines <= 150 {
        ExecutionScale::DirectSingleAgent
    } else {
        ExecutionScale::FlatSwarm
    }
}

/// Rows that block the audit and closeout: documentation still owed or drifted.
pub fn blocking_doc_rows(rows: &[LivingDocRow]) -> Vec<&LivingDocRow> {
    crate::living_docs::debt_gate::blocking_rows(rows)
}

/// Where the state lives between steps.
pub trait StateStore: Send + Sync {
    /// `Ok(None)` only when the project has no saved state. A saved state that
    /// cannot be read is an error: the loop must never start over on top of it.
    fn load(&self, project_id: &str) -> Result<Option<OrchestrationState>, String>;
    fn save(&self, state: &OrchestrationState) -> Result<(), String>;
}

/// The synced registry row of each project.
impl StateStore for WorkspaceHost {
    fn load(&self, project_id: &str) -> Result<Option<OrchestrationState>, String> {
        self.orchestration_state(project_id)
    }

    fn save(&self, state: &OrchestrationState) -> Result<(), String> {
        self.put_orchestration_state(state).map(|_| ())
    }
}

/// The engine's merge queue: opened under `<data_dir>/merge-queue`, with the
/// living-docs land hook installed so every landing updates `ledger`'s rows.
/// The spec loop's `S4` (Lead subtree) and `S5` (project integrate) land
/// through this queue.
pub fn open_merge_queue(
    data_dir: &std::path::Path,
    builds: BuildJobs,
    ledger: Arc<LivingDocStore>,
) -> Result<MergeQueue, MergeQueueError> {
    let queue = MergeQueue::open(&data_dir.join("merge-queue"), builds)?;
    let hook = merge_queue_hook(&queue, ledger);
    queue.set_land_hook(hook);
    Ok(queue)
}

/// How an execution round ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Executed {
    /// Every ticket (and open gap) is done and reported.
    Complete,
    /// Work is waiting on something outside the loop.
    Waiting(String),
}

/// How a Lead-subtree merge pass ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeadMerge {
    /// Every Lead subtree is merged into the project's integration branch.
    Merged,
    /// A subtree needs more work; run another execution round.
    MoreWork(String),
    /// The subtrees are done but not merged yet (a Lead's integration branch is
    /// not on `main`): the stage waits, with the reason.
    Waiting(String),
}

/// What `S5` produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Integrated {
    /// The integrated commit the audit reads.
    pub sha: String,
    /// Architecture and subsystem documents to re-sync against it.
    pub doc_targets: Vec<DocTarget>,
}

/// What the audit came back with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditResult {
    Verdict(AuditVerdict),
    /// No auditor from another model family could be started. The stage waits
    /// and the user is told; a same-family audit is never accepted.
    NoIndependentAuditor(String),
    /// The auditors are running and have not all reported. The stage keeps
    /// S6 and the next step asks again; dispatch is idempotent.
    Pending(String),
}

/// What closeout did with the project's chats and worktrees.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Closeout {
    pub archived_chats: Vec<String>,
    pub kept_chats: Vec<(String, String)>,
    pub pruned_worktrees: Vec<String>,
    /// Worktrees closeout meant to remove but could not, with the reason.
    pub kept_worktrees: Vec<(String, String)>,
}

/// The loop's effects. Each call may be repeated after a restart.
#[async_trait]
pub trait SpecWorld: Send + Sync {
    /// The spec, verbatim.
    async fn read_spec(&self, spec_artifact_id: &str) -> Result<String, String>;
    /// Questions only the user can answer, found before any work starts.
    async fn blockers(&self, spec: &str) -> Result<Vec<String>, String>;
    /// Raise the one upfront decision sheet for `questions`.
    async fn raise_decision_sheet(&self, questions: &[String]) -> Result<(), String>;
    async fn decisions_answered(&self) -> Result<bool, String>;
    /// Decompose the spec into a plan with the `REQ` matrix.
    async fn decompose(&self, spec: &str) -> Result<Plan, String>;
    /// Run tickets (and remediate `gaps`) through Leads and workers.
    /// `scale` bounds the machinery: no Lead is created unless it has a lead merge.
    async fn execute(&self, req_ids: &[String], gaps: &[String], scale: ExecutionScale) -> Result<Executed, String>;
    /// Merge each Lead's subtree through the merge queue. Only called for a
    /// `HierarchicalSwarm`.
    async fn merge_leads(&self) -> Result<LeadMerge, String>;
    /// Land the project's work on its integration branch.
    async fn integrate(&self) -> Result<Integrated, String>;
    /// The wave-boundary "Dreaming" consolidation of the project's docs and
    /// memory (W4-T4), run once the work is integrated and before the docs are
    /// settled and audited.
    async fn consolidate_docs(&self, integrated: &Integrated) -> Result<(), String>;
    async fn living_docs(&self) -> Result<Vec<LivingDocRow>, String>;
    /// The refusal for `action` while a land is still being checked for doc
    /// debt (or its check failed), so `living_docs` may not show everything
    /// it owes yet; `None` when no land is pending.
    async fn doc_apply_block(&self, action: &str) -> Result<Option<String>, String>;
    /// Run the cross-family auditor on `integrated` against `spec`.
    async fn audit(&self, spec: &str, req_ids: &[String], integrated: &Integrated) -> Result<AuditResult, String>;
    /// Tell the user something blocks the loop and only they can fix it.
    /// The key makes a repeat return the same request.
    async fn raise_required_action(&self, key: &str, text: &str) -> Result<String, String>;
    /// The project's worktrees as they are now, read from git.
    async fn worktrees(&self) -> Result<Vec<WorktreeState>, String>;
    /// Archive finished chats (not Work Items) and prune worktrees. Called only
    /// after [`closeout_guard`] passed on [`SpecWorld::worktrees`].
    async fn closeout(&self) -> Result<Closeout, String>;
    /// Raise "Ready to merge"; the key makes a repeat return the same id.
    async fn raise_ready_to_merge(&self, key: &str, summary: &str) -> Result<String, String>;
}

/// Multi-target documentation re-sync (`ResyncService`, or a fake).
#[async_trait]
pub trait DocResync: Send + Sync {
    async fn check(&self, targets: &[DocTarget]) -> Result<DocCheck, String>;
    fn apply(&self, patches: &[DocPatch]) -> Result<Vec<PatchReport>, String>;
}

/// `ResyncService` for one project.
pub struct ProjectDocResync {
    pub service: Arc<ResyncService>,
    pub space_id: String,
    pub project_id: String,
}

#[async_trait]
impl DocResync for ProjectDocResync {
    async fn check(&self, targets: &[DocTarget]) -> Result<DocCheck, String> {
        self.service.resync_docs(&self.space_id, &self.project_id, targets).await
    }

    fn apply(&self, patches: &[DocPatch]) -> Result<Vec<PatchReport>, String> {
        self.service.apply_doc_patches(&self.space_id, &self.project_id, patches)
    }
}

/// What one call to [`SpecOrchestrator::step`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// The stage finished; `state.stage` is the next one.
    Advanced(SpecStage),
    /// The loop cannot go on until something outside changes.
    Blocked(String),
    /// The stage started work that finishes by itself (the spec auditors are
    /// running). The stage is kept; a running driver asks again after a pause.
    Pending(String),
    /// Closeout is complete.
    Finished,
}

pub struct SpecOrchestrator {
    store: Arc<dyn StateStore>,
    world: Arc<dyn SpecWorld>,
    resync: Arc<dyn DocResync>,
    now_ms: fn() -> i64,
}

fn system_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

impl SpecOrchestrator {
    pub fn new(store: Arc<dyn StateStore>, world: Arc<dyn SpecWorld>, resync: Arc<dyn DocResync>) -> Self {
        Self { store, world, resync, now_ms: system_now_ms }
    }

    /// Start a project's loop, or return the saved state of one already begun.
    pub fn begin(&self, space_id: &str, project_id: &str, spec_artifact_id: &str) -> Result<OrchestrationState, String> {
        if let Some(saved) = self.store.load(project_id)? {
            return Ok(saved);
        }
        let state = OrchestrationState {
            space_id: space_id.to_owned(),
            project_id: project_id.to_owned(),
            spec_artifact_id: spec_artifact_id.to_owned(),
            updated_at: (self.now_ms)(),
            ..Default::default()
        };
        self.store.save(&state)?;
        Ok(state)
    }

    /// Run stages until the loop finishes or blocks. A blocked loop is saved
    /// as blocked; calling `run` again retries the stage it stopped at.
    pub async fn run(&self, project_id: &str) -> Result<Step, String> {
        loop {
            match self.step(project_id).await? {
                Step::Advanced(_) => continue,
                other => return Ok(other),
            }
        }
    }

    /// Run the project's current stage once and save the result.
    pub async fn step(&self, project_id: &str) -> Result<Step, String> {
        let mut state = self
            .store
            .load(project_id)?
            .ok_or_else(|| format!("{project_id} has no orchestration state; begin it first"))?;
        match state.stage {
            SpecStage::Done => return Ok(Step::Finished),
            // Written by a newer build. Saving would overwrite its stage with
            // `Unknown`, so stop without touching the row.
            SpecStage::Unknown => {
                return Ok(Step::Blocked(
                    "the saved stage is not known to this version; update Mast to continue this run".into(),
                ));
            }
            _ => {}
        }
        if state.halted {
            return Ok(Step::Blocked("the loop was stopped; call spec_loop start to resume it".into()));
        }
        let outcome = self.run_stage(&mut state).await;
        state.updated_at = (self.now_ms)();
        match &outcome {
            Ok(Step::Blocked(reason) | Step::Pending(reason)) => state.blocked = Some(reason.clone()),
            Ok(_) => state.blocked = None,
            // A failed effect is not a decision: keep the stage, say why.
            Err(error) => state.blocked = Some(error.clone()),
        }
        self.store.save(&state)?;
        outcome
    }

    async fn run_stage(&self, state: &mut OrchestrationState) -> Result<Step, String> {
        match state.stage {
            SpecStage::S0IngestSpec => self.ingest(state).await,
            SpecStage::S1ClarifyBlockers => self.clarify(state).await,
            SpecStage::S2DecomposeAndTrace => self.decompose(state).await,
            SpecStage::S3ExecuteAndTrack => self.execute(state).await,
            SpecStage::S4LeadSubtreeMerge => self.merge_leads(state).await,
            SpecStage::S5ProjectIntegrate => self.integrate(state).await,
            SpecStage::S6SpecAudit => self.audit(state).await,
            SpecStage::S7CloseoutArchive => self.closeout(state).await,
            SpecStage::Done => Ok(Step::Finished),
            SpecStage::Unknown => Ok(Step::Blocked("unknown stage".into())),
        }
    }

    fn advance(state: &mut OrchestrationState, next: SpecStage) -> Result<Step, String> {
        state.stage = next;
        Ok(Step::Advanced(next))
    }

    /// The spec text, checked against the hash pinned at `S0`.
    async fn pinned_spec(&self, state: &OrchestrationState) -> Result<String, String> {
        let spec = self.world.read_spec(&state.spec_artifact_id).await?;
        let hash = content_hash(spec.as_bytes());
        if hash != state.spec_sha256 {
            return Err(format!(
                "the spec changed since it was pinned (specSha256 {} now {hash}); start a new run for the new spec",
                state.spec_sha256
            ));
        }
        Ok(spec)
    }

    async fn ingest(&self, state: &mut OrchestrationState) -> Result<Step, String> {
        let spec = self.world.read_spec(&state.spec_artifact_id).await?;
        if spec.trim().is_empty() {
            return Ok(Step::Blocked("the spec is empty".into()));
        }
        state.spec_sha256 = content_hash(spec.as_bytes());
        Self::advance(state, SpecStage::S1ClarifyBlockers)
    }

    async fn clarify(&self, state: &mut OrchestrationState) -> Result<Step, String> {
        let spec = self.pinned_spec(state).await?;
        if !state.decision_sheet_raised {
            let questions = self.world.blockers(&spec).await?;
            if !questions.is_empty() {
                self.world.raise_decision_sheet(&questions).await?;
                state.decision_sheet_raised = true;
                return Ok(Step::Blocked("waiting for the decision sheet to be answered".into()));
            }
        } else if !self.world.decisions_answered().await? {
            return Ok(Step::Blocked("waiting for the decision sheet to be answered".into()));
        }
        Self::advance(state, SpecStage::S2DecomposeAndTrace)
    }

    async fn decompose(&self, state: &mut OrchestrationState) -> Result<Step, String> {
        let spec = self.pinned_spec(state).await?;
        let plan = self.world.decompose(&spec).await?;
        state.req_ids = check_trace(&plan).map_err(|e| format!("the traced plan was rejected: {e}"))?;
        state.execution_scale = classify_scale(&plan);
        Self::advance(state, SpecStage::S3ExecuteAndTrack)
    }

    async fn execute(&self, state: &mut OrchestrationState) -> Result<Step, String> {
        state.execution_rounds += 1;
        if state.execution_rounds > MAX_EXECUTION_ROUNDS + u32::from(state.audit_loops) * MAX_EXECUTION_ROUNDS {
            return Ok(Step::Blocked(format!("execution did not settle after {} rounds", state.execution_rounds - 1)));
        }
        let executed = self.world.execute(&state.req_ids, &state.open_gaps, state.execution_scale).await;
        match executed {
            Ok(Executed::Complete) if state.execution_scale.has_lead_merge() => {
                Self::advance(state, SpecStage::S4LeadSubtreeMerge)
            }
            // No Leads were created, so there is no subtree to merge.
            Ok(Executed::Complete) => Self::advance(state, SpecStage::S5ProjectIntegrate),
            Ok(Executed::Waiting(reason)) => {
                // Not a new round: the same round resumes when it is unblocked.
                state.execution_rounds -= 1;
                Ok(Step::Blocked(reason))
            }
            Err(error) => {
                state.execution_rounds -= 1;
                Err(error)
            }
        }
    }

    async fn merge_leads(&self, state: &mut OrchestrationState) -> Result<Step, String> {
        match self.world.merge_leads().await? {
            LeadMerge::Merged => Self::advance(state, SpecStage::S5ProjectIntegrate),
            LeadMerge::MoreWork(_) => Self::advance(state, SpecStage::S3ExecuteAndTrack),
            LeadMerge::Waiting(why) => Ok(Step::Blocked(why)),
        }
    }

    /// Re-sync `targets` until nothing is owed. Returns why the documents are
    /// still not clear, or `None` when they are.
    async fn settle_docs(&self, targets: &[DocTarget]) -> Result<Option<String>, String> {
        if !targets.is_empty()
            && let DocCheck::Proposed(set) = self.resync.check(targets).await?
        {
            let reports = self.resync.apply(&set.patches)?;
            let stuck: Vec<String> = reports
                .iter()
                .filter_map(|r| match &r.outcome {
                    PatchOutcome::Applied { .. } => None,
                    PatchOutcome::Stale(why) | PatchOutcome::Failed(why) => Some(format!("{}: {why}", r.doc_id)),
                })
                .collect();
            if !stuck.is_empty() {
                return Ok(Some(format!("documentation patches did not apply: {}", stuck.join("; "))));
            }
        }
        if let Some(block) = self.world.doc_apply_block("the spec audit").await? {
            return Ok(Some(block));
        }
        let rows = self.world.living_docs().await?;
        Ok(crate::living_docs::debt_gate::refusal("the spec audit", &rows))
    }

    async fn integrate(&self, state: &mut OrchestrationState) -> Result<Step, String> {
        let integrated = self.world.integrate().await?;
        self.world.consolidate_docs(&integrated).await?;
        if let Some(reason) = self.settle_docs(&integrated.doc_targets).await? {
            return Ok(Step::Blocked(reason));
        }
        Self::advance(state, SpecStage::S6SpecAudit)
    }

    async fn audit(&self, state: &mut OrchestrationState) -> Result<Step, String> {
        let spec = self.pinned_spec(state).await?;
        let integrated = self.world.integrate().await?;
        // Hard block: nothing is audited while documentation is owed or drifted.
        if let Some(reason) = self.settle_docs(&integrated.doc_targets).await? {
            return Ok(Step::Blocked(reason));
        }
        let verdict = match self.world.audit(&spec, &state.req_ids, &integrated).await? {
            AuditResult::Verdict(verdict) => verdict,
            // Not a remediation loop: the same audit is asked again.
            AuditResult::Pending(why) => return Ok(Step::Pending(format!("spec audit in progress: {why}"))),
            AuditResult::NoIndependentAuditor(reason) => {
                let key = format!("spec-audit-independent:{}:{}", state.project_id, integrated.sha);
                let text = format!(
                    "The spec audit needs a model from another family than the implementer, and none is available: {reason} \
                     Sign one in or free its quota; the run retries the audit."
                );
                self.world.raise_required_action(&key, &text).await?;
                return Ok(Step::Blocked(format!("no independent auditor: {reason}")));
            }
        };
        if verdict.clear {
            state.open_gaps.clear();
            return Self::advance(state, SpecStage::S7CloseoutArchive);
        }
        if state.audit_loops >= MAX_AUDIT_REMEDIATIONS {
            state.open_gaps = verdict.gaps.clone();
            return Ok(Step::Blocked(format!(
                "the spec audit still found gaps after {MAX_AUDIT_REMEDIATIONS} remediation loops: {}",
                verdict.gaps.join("; ")
            )));
        }
        state.audit_loops += 1;
        state.open_gaps = verdict.gaps;
        Self::advance(state, SpecStage::S3ExecuteAndTrack)
    }

    async fn closeout(&self, state: &mut OrchestrationState) -> Result<Step, String> {
        let spec = self.pinned_spec(state).await?;
        let integrated = self.world.integrate().await?;
        if let Some(block) = self.world.doc_apply_block("project closeout").await? {
            return Ok(Step::Blocked(block));
        }
        let rows = self.world.living_docs().await?;
        if let Some(refusal) = crate::living_docs::debt_gate::refusal("project closeout", &rows) {
            return Ok(Step::Blocked(refusal));
        }
        // Never prune a worktree that still holds work: unlanded commits or
        // uncommitted files. This runs in the engine, ahead of the world's
        // archive and prune.
        let worktrees = match self.world.worktrees().await {
            Ok(worktrees) => worktrees,
            Err(error) => {
                // A worktree git cannot read (a stale gitdir) never resolves by
                // retrying: tell the user once, and keep the stage.
                let key = format!("closeout-worktrees:{}", state.project_id);
                let text = format!(
                    "Closeout cannot read a worktree of this project: {error} \
                     Repair or remove it (`git worktree prune` clears a stale one); the run retries closeout."
                );
                self.world.raise_required_action(&key, &text).await?;
                return Ok(Step::Blocked(format!("closeout is held: a worktree cannot be read: {error}")));
            }
        };
        if let Err(reason) = closeout_guard(&worktrees) {
            return Ok(Step::Blocked(format!("closeout is held: {reason}")));
        }
        let closed = self.world.closeout().await?;
        if state.ready_handoff_id.is_none() {
            // The key names the run and the audited commit, so a repeat after a
            // restart or a rotation returns the hand-off it already raised.
            let key = format!("ready-to-merge:{}:{}:{}", state.project_id, content_hash(spec.as_bytes()), integrated.sha);
            let summary = format!(
                "Spec audit CLEAR at {} after {} remediation loop(s); {} chat(s) archived, {} kept; {} worktree(s) removed, {} left in place; {} requirement(s) traced.",
                integrated.sha,
                state.audit_loops,
                closed.archived_chats.len(),
                closed.kept_chats.len(),
                closed.pruned_worktrees.len(),
                closed.kept_worktrees.len(),
                state.req_ids.len()
            );
            state.ready_handoff_id = Some(self.world.raise_ready_to_merge(&key, &summary).await?);
        }
        state.stage = SpecStage::Done;
        Ok(Step::Finished)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mast_proto::plan::{TIER1_PACKET_CAP_TOKENS, TIER23_PACKET_CAP_TOKENS};

    #[test]
    fn tier_caps_equal_the_packet_tier_caps() {
        assert_eq!(TIER1_PACKET_CAP_TOKENS, PacketTier::Tier1.packet_cap_tokens());
        assert_eq!(TIER23_PACKET_CAP_TOKENS, PacketTier::Tier2.packet_cap_tokens());
        assert_eq!(TIER23_PACKET_CAP_TOKENS, PacketTier::Tier3.packet_cap_tokens());
        assert_eq!(tier_cap_tokens(1), Some(TIER1_PACKET_CAP_TOKENS));
        assert_eq!(tier_cap_tokens(2), Some(TIER23_PACKET_CAP_TOKENS));
        assert_eq!(tier_cap_tokens(3), Some(TIER23_PACKET_CAP_TOKENS));
        assert_eq!(tier_cap_tokens(0), None);
        assert_eq!(tier_cap_tokens(4), None);
    }

    #[test]
    fn only_owed_or_drifted_rows_block() {
        use mast_proto::DocDriftStatus;
        let row = |status| LivingDocRow { doc_id: "d".into(), drift_status: status, ..Default::default() };
        let rows = [
            row(DocDriftStatus::Fresh),
            row(DocDriftStatus::PendingReview),
            row(DocDriftStatus::OwedUpdate),
            row(DocDriftStatus::DriftDetected),
        ];
        assert_eq!(blocking_doc_rows(&rows).len(), 2);
    }
}
