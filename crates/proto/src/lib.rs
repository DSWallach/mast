//! mast-proto — wire types shared by engine, UI, and RPC.
//!
//! Ported from zeron's `packages/control/src/wire.ts` + `packages/harness/src/types.ts`.
//! Context occupancy is replicated per chat; billing `Usage` remains a harness passthrough.

pub mod admin;
pub mod stable_json;
pub mod agent;
pub mod build_jobs;
/// Daily Briefing rows (reached by path; not glob re-exported).
pub mod briefing;
pub mod model_fit;
pub mod quota_policy;
pub mod token_usage;
pub mod artifacts;
pub mod project_document_inventory;
pub mod chat_diff_target;
pub mod context_profile;
pub mod context_slice;
pub mod code_ref;
pub mod approval_ledger;
pub mod commit_provenance;
pub mod diff_review;
pub mod orchestration;
pub mod plan;
pub mod plan_render;
pub mod decision_sheet;
pub mod decision_sheet_render;
pub mod directives;
pub mod directives_render;
pub mod entities;
pub mod external_run_state;
pub mod external_runs;
mod outline_sidebar;
pub use outline_sidebar::{OUTLINE_SIDEBAR_SECTION_PREFIX, outline_sidebar_sections};
pub mod env;
pub mod friction;
pub mod linear;
pub mod motion;
pub mod orchestrator_wakes;
pub mod peer_link;
pub mod personal_assistant;
pub mod pr_dash;
pub mod pr_review;
pub mod pr_review_sync;
pub mod preview;
pub mod review_dispatch;
pub mod review_sidecar;
pub mod side_chat;
pub mod session_link;
pub mod review_submit;
pub mod sidebar_pins;
pub mod scheduled_tasks;
pub mod manager_controls;
pub mod manager_status;
pub mod model_defaults;
pub mod space_manager;
pub mod standing_role;
pub mod view;
pub mod visualize;
pub mod work_outline;
pub mod work_outline_container_templates;
pub mod work_outline_execution;
pub mod work_outline_instructions;
pub mod work_outline_launch;
pub mod work_outline_order;
pub mod work_outline_templates;
pub mod work_outline_user_actions;
pub mod work_queue;
pub mod work_status;
pub mod workflow_pack;
pub mod message_source;
pub mod workspace;

pub use admin::*;
pub use agent::*;
pub use build_jobs::*;
pub use model_fit::*;
pub use project_document_inventory::{
    CheckLivingDocDriftParams, CheckLivingDocDriftReply, DocDeltaRef, DocDriftStatus, DocLedgerSummary,
    ExemptLivingDocCommitParams, ExemptLivingDocCommitReply, GetLivingDocsReply, LivingDocClass, LivingDocDetail,
    LivingDocEvent, LivingDocEventKind, LivingDocExemption, LivingDocFinding, LivingDocLedgerStatus, LivingDocRow,
    LivingDocSince, LivingDocStatusChange, RegisterLivingDocParams, RegisterLivingDocReply,
};
pub use quota_policy::*;
pub use artifacts::{
    ArtifactAddCommentParams, ArtifactAddCommentReply, ArtifactAnswerQuestionParams,
    ArtifactAnswerQuestionReply, ArtifactComment, ArtifactContentEncoding, ArtifactContentParams,
    ArtifactContentReply, ArtifactDriftParams, ArtifactDriftReply, ArtifactError,
    ArtifactErrorCode, ArtifactKind, ArtifactLayoutWarning, ArtifactOptionPick,
    ArtifactPickOptionParams, ArtifactPickOptionReply, ArtifactPinParams, ArtifactPinReply,
    ArtifactPromoteParams, ArtifactPromoteReply, ArtifactWriteContentParams, ArtifactPublishReply, ArtifactQuestionAnswer,
    ArtifactRegisterParams, ArtifactRenderCheckResult, ArtifactRenderCompanion,
    ArtifactRenderRequest, ArtifactRenderResultParams, ArtifactRenderResultReply,
    ArtifactRenderScreenshot, ArtifactRenderTheme, ArtifactRenderViewport,
    ArtifactResolveCommentParams, ArtifactResolveCommentReply, ArtifactRevision, ArtifactView,
    ArtifactViewport, ArtifactsSnapshot, CommentAnchor, CommentStatus, PlanQuestion,
    PlanQuestionStatus, WatchArtifactRenderRequestsParams, WatchArtifactsParams, extract_questions,
    pick_message,
};
pub use chat_diff_target::*;
pub use code_ref::*;
pub use approval_ledger::*;
pub use commit_provenance::*;
pub use diff_review::*;
pub use entities::*;
pub use friction::*;
pub use linear::*;
pub use orchestrator_wakes::*;
pub use personal_assistant::*;
pub use pr_dash::*;
pub use pr_review::*;
pub use pr_review_sync::*;
pub use orchestration::{ExecutionScale, MAX_AUDIT_REMEDIATIONS, OrchestrationState, SpecStage};
pub use review_dispatch::*;
pub use preview::*;
pub use review_sidecar::*;
pub use side_chat::{AbsorbSideChatReply, SideChatDelivery, SideExchange};
pub use review_submit::*;
pub use sidebar_pins::*;
pub use scheduled_tasks::*;
pub use manager_status::*;
pub use model_defaults::*;
pub use manager_controls::*;
pub use space_manager::*;
pub use standing_role::*;
pub use work_outline::*;
pub use work_outline_container_templates::*;
pub use work_outline_execution::*;
pub use work_outline_instructions::*;
pub use work_outline_launch::*;
pub use work_outline_order::*;
pub use work_outline_templates::*;
pub use work_outline_user_actions::*;
pub use external_run_state::{
    BoxFact, Capacity, Derived, DeriveInput, ExternalRunSettings, ExternalRunsObserved,
    ExternalRunsObservedParams, GhHealth, Probe, ProbeFact, RunObservation, RunState,
    SetExternalRunSettingsParams, derive_run_state, format_age,
};
pub use external_runs::{
    ExternalRunOutcome, ExternalRunView, UpsertExternalRunParams, external_run_id,
};
pub use work_queue::*;
pub use workspace::*;

/// Parse "0.2.12" (tolerating a `-suffix`/`+build` tail on the last part)
/// into a comparable triple — the fleet feature-gate primitive (device rows
/// stamp `Device::version` at boot). `None` for anything that doesn't lead
/// with three dotted integers, and gates treat `None` as "too old".
pub fn version_triple(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.trim().splitn(3, '.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next()?.parse().ok()?;
    let patch = parts.next()?;
    let patch: u64 = patch
        .split(['-', '+'])
        .next()
        .unwrap_or(patch)
        .parse()
        .ok()?;
    Some((major, minor, patch))
}

#[cfg(test)]
#[path = "../../../test_support/isolation.rs"]
mod test_isolation;

/// Discoverable management surface for the user-designated assistant.
pub mod mast_management;
