//! Minimal-fit model selection with a persistent record of which models fail at
//! which kinds of task (design plan v3 §6.1 and §6.2). See
//! `docs/internal/model-fit.md`.
//!
//! - [`classify_domain`] derives a task's domain from the paths it owns or changed.
//! - [`FailureKind`] and [`attribute`] decide whether a result says anything
//!   about the model: infrastructure failures never do, and a failure in an
//!   overfull context is blamed on the brief.
//! - [`ModelFitLedger`] stores outcomes, demotions and per-task-class tier
//!   floors in `<profile_store>/model-fit.sqlite3`.
//! - [`ModelRouter`] picks the cheapest model that is allowed to take a task.
//!
//! The task and tier types are the wire types in [`mast_proto`]:
//! [`ModelTier::Small`], [`ModelTier::Medium`] and [`ModelTier::Large`] are the
//! design's Tier 1, 2 and 3. Nothing here is wired into launch or `swap_worker`
//! yet, and floors are not synced between devices.

mod capture;
mod classify;
mod failure;
mod recommend_role;
mod router;
mod runs;
mod stats;
mod store;
#[cfg(test)]
mod tests;
mod within_margin;

pub use classify::{classify_domain, task_class};
pub use failure::{
    Attribution, FailureKind, TaskResult, attribute, context_ceiling, context_overloaded,
};
pub use router::{
    CANARY_MAX_USAGE, CANARY_PROBABILITY, Candidate, Clock, Headroom, ModelRouter, Rejected,
    Rejection, RouteError, RouteRequest, SeededRng, Selection, SystemClock, UniformRng,
};
pub(crate) use recommend_role::{Effective, Inputs, recommend};
pub use runs::{AttemptEnd, RunLink, RunLinkKind, RunRecord, RunUsage};
pub(crate) use runs::{capture_task_run, pending_task_usage, settle_task_usage};
pub use stats::{
    AcceptanceReceipt, LandingReceipt, Metered, ModelStats, OutcomeProjection, RetryEvidence,
    StatsRecommendations, TerminalMetering, Unknown, read_model_stats,
};
pub use store::{
    CANARY_PASSES_TO_DEESCALATE, DEMOTE_CONSECUTIVE, DEMOTE_FAIL_RATE, DEMOTE_MIN_TRIALS,
    DEMOTION_BASE_MS, DEMOTION_MAX_MS, EWMA_ALPHA, FitState, FloorState, HALF_LIFE_MS,
    ModelFitLedger, ModelKey, Outcome, Recorded,
};

pub use mast_proto::{ComplexityTier, ModelTier, TaskClass, TaskDomain, TaskRole};
use mast_proto::HarnessId;

/// The tier of `model` on an established provider ladder, or `None` for an
/// id off the ladder. Statistics never teach a floor from an unknown id, and
/// quota failover maps a model to the same tier on another provider by it.
pub(crate) fn known_tier(harness: HarnessId, model: &str) -> Option<ModelTier> {
    match harness {
        HarnessId::ClaudeCode => {
            if model.starts_with("claude-haiku-") {
                Some(ModelTier::Small)
            } else if model.starts_with("claude-sonnet-") {
                Some(ModelTier::Medium)
            } else if model.starts_with("claude-opus-") || model.starts_with("claude-fable-") {
                Some(ModelTier::Large)
            } else {
                None
            }
        }
        HarnessId::Codex if model.ends_with("-luna") => Some(ModelTier::Small),
        HarnessId::Codex if model.ends_with("-sol") || model.ends_with("-terra") => {
            Some(ModelTier::Medium)
        }
        HarnessId::Codex if model.ends_with("-astra") => Some(ModelTier::Large),
        _ => None,
    }
}

/// The tier above `tier`; [`ModelTier::Large`] is the highest.
pub fn tier_above(tier: ModelTier) -> ModelTier {
    match tier {
        ModelTier::Small => ModelTier::Medium,
        ModelTier::Medium | ModelTier::Large => ModelTier::Large,
    }
}

/// The tier below `tier`, if there is one.
pub fn tier_below(tier: ModelTier) -> Option<ModelTier> {
    match tier {
        ModelTier::Small => None,
        ModelTier::Medium => Some(ModelTier::Small),
        ModelTier::Large => Some(ModelTier::Medium),
    }
}

fn fail(error: impl std::fmt::Display) -> crate::EngineError {
    crate::EngineError::Other(format!("Model fit: {error}"))
}
