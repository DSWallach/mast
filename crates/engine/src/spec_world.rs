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
//!   builds the request ([`audit_request`], from the project's
//!   [`ProjectPort::audit_context`] and the port's signed-in candidates) and
//!   forwards to it. The engine wires
//!   [`crate::spec_audit::ReviewerSpecAuditPort`].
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
use crate::review_dispatch::{ReviewerCandidate, SpecAuditRequest};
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

/// The audit port of an engine without a review dispatcher: never passes.
pub struct UnwiredAudit;

#[async_trait]
impl SpecAuditPort for UnwiredAudit {
    async fn audit(&self, _: SpecAuditRequest) -> Result<AuditResult, String> {
        Ok(AuditResult::NoIndependentAuditor("the spec audit port is not wired on this engine".into()))
    }
}

/// The model window an audit packet is sized for: the smallest context
/// window Mast starts workers with. A larger auditor has room to spare.
pub const AUDIT_WINDOW_TOKENS: u64 = 200_000;

/// What the audit request needs from the project ([`ProjectPort::audit_context`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditContext {
    /// The chat holding the project's Manager role; empty when none does.
    pub manager_chat_id: String,
    /// Who implemented the project's landings, newest first.
    pub implementers: Vec<ReviewerCandidate>,
    /// The merge-gate review of each landing, with one `pr-review:` line
    /// that is `CLEAR` only when every landing was approved.
    pub pr_review_evidence: String,
    /// `base..integrated` when the base is known, else empty.
    pub diff_range: String,
}

/// The audit request: project, verbatim spec, REQ ids, integrated commit, and
/// what `context` and `signed_in` say. It fails closed:
/// - The implementer is the newest landing's, unless any landing's model
///   family is unknown: then that one, so no auditor counts as independent.
///   With no known implementer, the harness is `Mock` (unknown family).
/// - Candidates are the signed-in models from a family no landing used.
/// - The packet carries no matrix: every requirement is a row of its own.
pub fn audit_request(
    project_id: &str,
    spec: &str,
    req_ids: &[String],
    integrated: &Integrated,
    context: AuditContext,
    signed_in: Vec<ReviewerCandidate>,
) -> SpecAuditRequest {
    use crate::review_dispatch::{ModelFamily, model_family};
    let family = |c: &ReviewerCandidate| model_family(c.harness, c.model.as_deref());
    let implementer = context
        .implementers
        .iter()
        .find(|c| family(c) == ModelFamily::Unknown)
        .or_else(|| context.implementers.first())
        .cloned()
        .unwrap_or(ReviewerCandidate { harness: mast_proto::HarnessId::Mock, model: None });
    let used: Vec<ModelFamily> = context.implementers.iter().map(family).collect();
    let candidates = signed_in.into_iter().filter(|c| !used.contains(&family(c))).collect();
    SpecAuditRequest {
        project_item_id: project_id.to_owned(),
        manager_chat_id: context.manager_chat_id,
        integrated_sha: integrated.sha.clone(),
        spec_text: spec.to_owned(),
        req_ids: req_ids.to_vec(),
        diff_range: context.diff_range,
        updated_docs: Vec::new(),
        pr_review_evidence: context.pr_review_evidence,
        implementer_harness: implementer.harness,
        implementer_model: implementer.model,
        candidates,
        packet: crate::spec_audit::SpecAuditPacket { window_tokens: AUDIT_WINDOW_TOKENS, ..Default::default() },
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
    /// The Manager, implementers, merge-gate reviews and diff of the
    /// integrated commit, for the audit request. Nothing by default, so the
    /// request fails closed.
    async fn audit_context(&self, _project_id: &str, _integrated: &Integrated) -> Result<AuditContext, String> {
        Ok(AuditContext::default())
    }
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
        let context = self.project.audit_context(&self.project_id, integrated).await?;
        if context.manager_chat_id.is_empty() {
            // Auditors report to the Manager; none would have a parent.
            return Err("the project has no Manager chat to receive the auditors' reports".into());
        }
        let signed_in = self.audit.candidates().await;
        self.audit.audit(audit_request(&self.project_id, spec, req_ids, integrated, context, signed_in)).await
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

pub use crate::spec_project::OutlineProject;

/// Doc targets are named by `Integrated`; re-exported so ports need one import.
pub type Targets = Vec<DocTarget>;

#[cfg(test)]
mod tests {
    use super::*;
    use mast_proto::HarnessId::{Antigravity, ClaudeCode, Codex, Mock};

    fn model(harness: mast_proto::HarnessId, model: &str) -> ReviewerCandidate {
        ReviewerCandidate { harness, model: Some(model.into()) }
    }

    fn request(implementers: Vec<ReviewerCandidate>, signed_in: Vec<ReviewerCandidate>) -> SpecAuditRequest {
        let integrated = Integrated { sha: "abc".into(), doc_targets: Vec::new() };
        let context = AuditContext {
            manager_chat_id: "manager".into(),
            implementers,
            pr_review_evidence: "pr-review: CLEAR".into(),
            diff_range: "base..abc".into(),
        };
        audit_request("p", "spec", &["REQ-1".into()], &integrated, context, signed_in)
    }

    #[test]
    fn the_audit_request_offers_only_auditors_from_a_family_no_landing_used() {
        let signed_in = vec![model(ClaudeCode, "claude-opus-5-5"), model(Codex, "gpt-6.1-terra"), model(Antigravity, "gemini-4-neon")];
        let req = request(vec![model(Codex, "gpt-6.1-terra"), model(ClaudeCode, "claude-sonnet-5-5")], signed_in.clone());
        assert_eq!((req.implementer_harness, req.implementer_model.as_deref()), (Codex, Some("gpt-6.1-terra")), "the newest");
        assert_eq!(req.candidates, [model(Antigravity, "gemini-4-neon")]);
        assert_eq!((req.manager_chat_id.as_str(), req.diff_range.as_str()), ("manager", "base..abc"));
        assert_eq!(req.packet.window_tokens, AUDIT_WINDOW_TOKENS);
        let choice = crate::review_dispatch::select_reviewer(req.implementer_harness, req.implementer_model.as_deref(), &req.candidates)
            .unwrap();
        assert!(choice.fallback_reason.is_none() && choice.harness == Antigravity);
        // Every family used: nobody is left, so no auditor is started.
        let all = request(vec![model(Codex, "gpt-6.1-terra"), model(ClaudeCode, "c"), model(Antigravity, "gemini-4-neon")], signed_in.clone());
        assert!(all.candidates.is_empty());
        // An unknown implementer family, or none recorded, is the implementer: no auditor counts as independent.
        for implementers in [vec![model(Codex, "gpt-6.1-terra"), ReviewerCandidate { harness: Mock, model: None }], vec![]] {
            let req = request(implementers, signed_in.clone());
            let choice = crate::review_dispatch::select_reviewer(req.implementer_harness, req.implementer_model.as_deref(), &req.candidates);
            assert!(choice.is_none_or(|c| c.fallback_reason.is_some()), "{req:?}");
        }
    }
}
