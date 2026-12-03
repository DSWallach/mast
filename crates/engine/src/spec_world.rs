//! The spec loop's real [`SpecWorld`].
//!
//! It owns no policy: order, gates and the three-loop remediation counter
//! stay in [`crate::spec_orchestrator`]. This file maps each effect onto what
//! the engine already has, through three small ports so the engine wiring is
//! in one place and tests can stand in for each:
//!
//! - [`SpecSource`]: the spec text and the traced plan (planning artifacts).
//! - [`SpecAuditPort`] (from [`crate::spec_audit`]): S6. Owned by Lead-Audit
//!   (auditor dispatch, verdict, independent-family choice). The world only
//!   builds the request ([`audit_request`]) and forwards to it.
//! - [`ProjectPort`]: what the project's Manager, Leads and merge queue do.
//!   The driver observes them; it does not launch workers.
//!
//! The living-docs ledger is read directly.

use std::sync::Arc;

use async_trait::async_trait;
use mast_proto::plan::Plan;
use mast_proto::{ExecutionScale, LivingDocRow};

use crate::archivable::WorktreeState;
use crate::living_docs::LivingDocStore;
use crate::project_resync::DocTarget;
use crate::review_dispatch::SpecAuditRequest;
pub use crate::spec_audit::SpecAuditPort;
use crate::spec_orchestrator::{AuditResult, Closeout, Executed, Integrated, LeadMerge, SpecWorld};

/// Where the spec and the plan come from.
#[async_trait]
pub trait SpecSource: Send + Sync {
    /// The spec artifact's text, verbatim.
    async fn read_spec(&self, spec_artifact_id: &str) -> Result<String, String>;
    /// The project's pinned plan, parsed. The Manager writes it; the driver
    /// never invents one.
    async fn traced_plan(&self, project_id: &str) -> Result<Plan, String>;
}

/// The audit port used until the production one is wired (ticket 431c6def):
/// never passes.
pub struct UnwiredAudit;

#[async_trait]
impl SpecAuditPort for UnwiredAudit {
    async fn audit(&self, _: SpecAuditRequest) -> Result<AuditResult, String> {
        Ok(AuditResult::NoIndependentAuditor("the spec audit port is not wired on this engine".into()))
    }
}

/// The audit request this world can fill: project, verbatim spec, REQ ids and
/// integrated commit. The Manager chat, implementer, auditor candidates,
/// diff range, `pr-review` evidence and packet (matrix, manifest, logs, model
/// window) are filled by the production wiring (ticket 431c6def). Until then
/// the request fails closed: no candidates means no independent auditor, and
/// a zero window refuses the packet.
pub fn audit_request(project_id: &str, spec: &str, req_ids: &[String], integrated: &Integrated) -> SpecAuditRequest {
    SpecAuditRequest {
        project_item_id: project_id.to_owned(),
        manager_chat_id: String::new(),
        integrated_sha: integrated.sha.clone(),
        spec_text: spec.to_owned(),
        req_ids: req_ids.to_vec(),
        diff_range: String::new(),
        updated_docs: Vec::new(),
        pr_review_evidence: String::new(),
        implementer_harness: mast_proto::HarnessId::Mock,
        implementer_model: None,
        candidates: Vec::new(),
        packet: Default::default(),
    }
}

/// What the project's people and queues are doing, and the effects only they own.
#[async_trait]
pub trait ProjectPort: Send + Sync {
    /// Whether every ticket (and open gap) of the traced plan is done.
    async fn execution(&self, project_id: &str, req_ids: &[String], gaps: &[String], scale: ExecutionScale)
    -> Result<Executed, String>;
    async fn merge_leads(&self, project_id: &str) -> Result<LeadMerge, String>;
    /// The integrated commit and the documents to re-sync against it.
    async fn integrate(&self, project_id: &str) -> Result<Integrated, String>;
    async fn consolidate_docs(&self, project_id: &str, integrated: &Integrated) -> Result<(), String>;
    async fn worktrees(&self, project_id: &str) -> Result<Vec<WorktreeState>, String>;
    async fn closeout(&self, project_id: &str) -> Result<Closeout, String>;
    /// One request per key: a repeat returns the same id.
    async fn raise_required_action(&self, project_id: &str, key: &str, text: &str) -> Result<String, String>;
    async fn raise_ready_to_merge(&self, project_id: &str, key: &str, summary: &str) -> Result<String, String>;
}

/// The loop's effects for one project.
pub struct RealSpecWorld {
    pub project_id: String,
    pub source: Arc<dyn SpecSource>,
    pub audit: Arc<dyn SpecAuditPort>,
    pub project: Arc<dyn ProjectPort>,
    pub ledger: Arc<LivingDocStore>,
}

#[async_trait]
impl SpecWorld for RealSpecWorld {
    async fn read_spec(&self, spec_artifact_id: &str) -> Result<String, String> {
        self.source.read_spec(spec_artifact_id).await
    }

    /// The Manager raises its own decision sheet while it writes the spec, so
    /// the driver finds nothing to ask.
    async fn blockers(&self, _spec: &str) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }

    async fn raise_decision_sheet(&self, _questions: &[String]) -> Result<(), String> {
        Ok(())
    }

    async fn decisions_answered(&self) -> Result<bool, String> {
        Ok(true)
    }

    async fn decompose(&self, _spec: &str) -> Result<Plan, String> {
        self.source.traced_plan(&self.project_id).await
    }

    async fn execute(&self, req_ids: &[String], gaps: &[String], scale: ExecutionScale) -> Result<Executed, String> {
        self.project.execution(&self.project_id, req_ids, gaps, scale).await
    }

    async fn merge_leads(&self) -> Result<LeadMerge, String> {
        self.project.merge_leads(&self.project_id).await
    }

    async fn integrate(&self) -> Result<Integrated, String> {
        self.project.integrate(&self.project_id).await
    }

    async fn consolidate_docs(&self, integrated: &Integrated) -> Result<(), String> {
        self.project.consolidate_docs(&self.project_id, integrated).await
    }

    async fn living_docs(&self) -> Result<Vec<LivingDocRow>, String> {
        Ok(self.ledger.ledger(&self.project_id).rows)
    }

    async fn doc_apply_block(&self, action: &str) -> Result<Option<String>, String> {
        Ok(crate::living_docs::debt_gate::pending_refusal(action, &self.ledger, &self.project_id))
    }

    async fn audit(&self, spec: &str, req_ids: &[String], integrated: &Integrated) -> Result<AuditResult, String> {
        self.audit.audit(audit_request(&self.project_id, spec, req_ids, integrated)).await
    }

    async fn raise_required_action(&self, key: &str, text: &str) -> Result<String, String> {
        self.project.raise_required_action(&self.project_id, key, text).await
    }

    async fn worktrees(&self) -> Result<Vec<WorktreeState>, String> {
        self.project.worktrees(&self.project_id).await
    }

    async fn closeout(&self) -> Result<Closeout, String> {
        self.project.closeout(&self.project_id).await
    }

    async fn raise_ready_to_merge(&self, key: &str, summary: &str) -> Result<String, String> {
        self.project.raise_ready_to_merge(&self.project_id, key, summary).await
    }
}

/// The engine's [`SpecSource`]: planning artifacts.
pub struct EngineSpecSource {
    pub artifacts: crate::artifacts::ArtifactsService,
    pub space_id: String,
}

impl EngineSpecSource {
    fn text(&self, artifact_id: &str) -> Result<String, String> {
        let params = mast_proto::ArtifactContentParams { artifact_id: artifact_id.to_owned(), ..Default::default() };
        self.artifacts.content(&params).map(|reply| reply.content).map_err(|e| e.to_string())
    }
}

#[async_trait]
impl SpecSource for EngineSpecSource {
    async fn read_spec(&self, spec_artifact_id: &str) -> Result<String, String> {
        self.text(spec_artifact_id)
    }

    async fn traced_plan(&self, project_id: &str) -> Result<Plan, String> {
        let pinned = self
            .artifacts
            .workspace()
            .artifacts_of_space(&self.space_id)
            .into_iter()
            .find(|a| a.pinned_as_plan && a.archived_at.is_none() && a.work_item_id.as_deref() == Some(project_id))
            .ok_or("the project has no pinned plan; pin the traced plan (plan.json) on the project item")?;
        Plan::parse(&self.text(&pinned.id)?)
    }
}

/// The part of [`ProjectPort`] the engine can answer from the work outline:
/// execution is complete when every live descendant of the project is
/// completed. The other effects (integrate, worktrees, closeout, hand-off) are
/// the Manager's today; until each has an engine implementation they report
/// that plainly, so the loop blocks with a reason instead of guessing.
pub struct OutlineProject {
    pub work_outline: Arc<crate::work_outline::WorkOutlineService>,
    pub space_id: String,
}

fn not_wired(what: &str) -> String {
    format!("{what} is not wired to the engine yet; the Manager does it and records it, then the loop continues")
}

#[async_trait]
impl ProjectPort for OutlineProject {
    async fn execution(&self, project_id: &str, _: &[String], _: &[String], _: ExecutionScale) -> Result<Executed, String> {
        let snapshot = self.work_outline.snapshot(&self.space_id);
        let root = snapshot.item(project_id).ok_or("the project is not in the work outline")?;
        let mut open = 0usize;
        let mut stack = vec![root.id.as_str()];
        let mut seen = 0usize;
        while let Some(parent) = stack.pop() {
            for item in snapshot.items.iter().filter(|i| i.parent_work_item_id.as_deref() == Some(parent)) {
                seen += 1;
                if item.archived_at.is_some() {
                    continue;
                }
                if item.status != mast_proto::WorkItemStatus::Completed {
                    open += 1;
                }
                stack.push(item.id.as_str());
            }
        }
        Ok(match (seen, open) {
            (0, _) => Executed::Waiting("the project has no work items yet".into()),
            (_, 0) => Executed::Complete,
            (_, n) => Executed::Waiting(format!("{n} work item(s) are not completed")),
        })
    }

    async fn merge_leads(&self, _: &str) -> Result<LeadMerge, String> {
        Err(not_wired("merging the Lead subtrees"))
    }

    async fn integrate(&self, _: &str) -> Result<Integrated, String> {
        Err(not_wired("reading the integrated commit"))
    }

    async fn consolidate_docs(&self, _: &str, _: &Integrated) -> Result<(), String> {
        Ok(())
    }

    async fn worktrees(&self, _: &str) -> Result<Vec<WorktreeState>, String> {
        Err(not_wired("reading the project's worktrees"))
    }

    async fn closeout(&self, _: &str) -> Result<Closeout, String> {
        Err(not_wired("closeout"))
    }

    async fn raise_required_action(&self, _: &str, _: &str, _: &str) -> Result<String, String> {
        Err(not_wired("raising a Required Action"))
    }

    async fn raise_ready_to_merge(&self, _: &str, _: &str, _: &str) -> Result<String, String> {
        Err(not_wired("raising Ready to merge"))
    }
}

/// Doc targets are named by `Integrated`; re-exported so ports need one import.
pub type Targets = Vec<DocTarget>;
