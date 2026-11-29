//! The typed result of a land attempt: what the verified terminal gate tells
//! the rest of the engine (W3-T5b, consumed by W5-T11 model statistics).
//!
//! A land request is one attempt by one implementing chat. When it reaches a
//! terminal state ([`LandState::is_terminal`](super::LandState::is_terminal)),
//! the queue builds one [`TerminalResult`] and hands it to the installed
//! [`TerminalSink`]. This module only produces the result. It writes no ledger
//! and keeps no statistics.
//!
//! # Contract for a sink
//!
//! - Called exactly once per land request, at the transition into a terminal
//!   state: a landing, a failed build, a conflict, a rejection or a
//!   cancellation. A requeue (the target moved) is not terminal and emits
//!   nothing. A crash recovered by the next step (the ref moved before the row
//!   was saved) emits once, when the landing is recorded. Submitting the same
//!   commit again after a failure, conflict or cancellation is a new request,
//!   so a new attempt with a new [`TerminalResult::attempt_id`].
//! - Called **after the queue's change lock is released**, on the thread of the
//!   call that made the transition (`submit`, `record_verdict`, `cancel`,
//!   `force_cancel` or `tick`), before that call returns. A sink may call back
//!   into the queue without deadlocking, but it still delays that caller, so
//!   [`TerminalSink::record`] must be cheap and must not block: no file,
//!   database or network I/O and no waiting on other locks. Hand the result to
//!   a channel ([`ChannelSink`]) and write the ledger from the receiving task.
//!   The queue logs a warning when a call takes longer than [`SLOW_SINK`].
//! - It cannot fail the land. The land, or the failure, has already been saved.
//! - [`TerminalResult::attempt_id`] is the idempotency key. A sink that
//!   persists results must treat a repeat of the same id as a no-op, because
//!   the in-memory hand-off is not durable: a result is lost if the engine
//!   stops between saving the request and the call, and is not replayed.

use mast_proto::{HarnessId, ReasoningLevel};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// A sink call longer than this is logged as a contract violation.
pub const SLOW_SINK: Duration = Duration::from_millis(50);

/// Which model and settings did the work, as the submitter resolved them.
/// Carried on the request from [`NewLandRequest`](super::NewLandRequest).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutingProvenance {
    pub harness: HarnessId,
    pub model: Option<String>,
    /// The implementer's reasoning level, when it had one.
    #[serde(default)]
    pub effort: Option<ReasoningLevel>,
    /// The item's model was pinned for an experiment, so the outcome says
    /// nothing about how well the router chose.
    #[serde(default)]
    pub experiment_pinned: bool,
}

/// The reviewer of an attempt, if one was assigned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewerProvenance {
    pub harness: HarnessId,
    pub model: Option<String>,
    /// `None` until [`ReviewerChoice`](crate::review_dispatch::ReviewerChoice)
    /// carries an effort.
    pub effort: Option<ReasoningLevel>,
    /// A different model family than the implementer's, known to be.
    pub cross_family: bool,
    /// The chat that reported the verdict, when one did.
    pub chat_id: Option<String>,
}

/// Why an attempt failed for a reason that is not about the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InfraKind {
    /// The build job was cancelled, timed out, was lost, or was refused.
    BuildHost,
    /// A git operation of the queue failed (merge, worktree, ref update).
    Git,
    /// The queue's own store or an internal invariant failed.
    Store,
    /// The target moved under the request more often than the queue allows.
    Contention,
}

/// How a land attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", content = "kind")]
pub enum TerminalOutcome {
    /// Built, approved and advanced the target ref.
    Landed,
    /// A reviewer rejected the change.
    ReviewRejected,
    /// The merge commit was built and the build or tests failed.
    GateFailed,
    /// The tested commit does not merge into the target.
    Conflicted,
    /// Failed for a reason outside the model's work.
    Infra(InfraKind),
    /// Withdrawn before it ended, or made moot: the request ends in
    /// [`LandState::Failed`](super::LandState::Failed) with the reason "the
    /// tested commit is already in the target", yet its outcome is `Cancelled`,
    /// because there was nothing left to land and nothing wrong with the work.
    /// A sink tells the two apart by `reason`.
    Cancelled,
}

/// The one record of a land attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalResult {
    /// The land request's id: unique per attempt, and the sink's idempotency
    /// key.
    pub attempt_id: String,
    /// The chat that did the work: the request's build owner.
    pub implementing_chat_id: String,
    pub work_item_id: String,
    pub project_id: String,
    /// The commit the worker tested and the build and review covered.
    pub tested_sha: String,
    /// The commit that reached the target, for a landing only.
    pub landed_sha: Option<String>,
    pub outcome: TerminalOutcome,
    /// Why it ended, as saved on the request.
    pub reason: Option<String>,
    /// Who did the work. `None` when the submitter gave none.
    pub routing: Option<RoutingProvenance>,
    pub reviewer: Option<ReviewerProvenance>,
}

impl TerminalResult {
    /// Whether the outcome says something about the model that did the work.
    /// A sink for model statistics records an unscoreable result as an attempt
    /// that is excluded, not as a success or a failure.
    ///
    /// - `Landed` counts: the model's work passed the gate and the review.
    /// - `GateFailed` counts: its change failed the build or tests.
    /// - `ReviewRejected` counts: a reviewer rejected it on its merits.
    /// - `Infra` is excluded: a lost host, a git or store failure or queue
    ///   contention is not the model's doing.
    /// - `Conflicted` is excluded: whether it conflicts depends on what else
    ///   landed first, not on the quality of the change.
    /// - `Cancelled` is excluded: the attempt was withdrawn before a verdict.
    /// - `experiment_pinned` is excluded: the model was fixed by hand, so the
    ///   result is not evidence about routing.
    /// - A result without `routing` is excluded: it cannot be attributed to a
    ///   model.
    pub fn scoreable(&self) -> bool {
        let counts = matches!(
            self.outcome,
            TerminalOutcome::Landed | TerminalOutcome::GateFailed | TerminalOutcome::ReviewRejected
        );
        counts
            && self
                .routing
                .as_ref()
                .is_some_and(|routing| !routing.experiment_pinned)
    }
}

/// Where terminal results go. See the [module contract](self): `record` runs
/// after the queue's change lock is released (on the thread that made the
/// change), so it must be cheap and non-blocking.
pub trait TerminalSink: Send + Sync {
    fn record(&self, result: &TerminalResult);
}

/// The recommended sink: an unbounded channel send, which never blocks. The
/// receiver does the real work off the lock. A closed receiver drops results
/// (logged once per drop).
pub struct ChannelSink(pub tokio::sync::mpsc::UnboundedSender<TerminalResult>);

impl TerminalSink for ChannelSink {
    fn record(&self, result: &TerminalResult) {
        if self.0.send(result.clone()).is_err() {
            tracing::warn!(attempt = %result.attempt_id, "merge queue: terminal sink receiver is closed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(outcome: TerminalOutcome, pinned: bool, routed: bool) -> TerminalResult {
        TerminalResult {
            attempt_id: "r1".into(),
            implementing_chat_id: "chat".into(),
            work_item_id: "item".into(),
            project_id: "proj".into(),
            tested_sha: "a".repeat(40),
            landed_sha: None,
            outcome,
            reason: None,
            routing: routed.then(|| RoutingProvenance {
                harness: HarnessId::ClaudeCode,
                model: Some("m".into()),
                effort: None,
                experiment_pinned: pinned,
            }),
            reviewer: None,
        }
    }

    #[test]
    fn only_outcomes_about_the_model_are_scoreable() {
        use TerminalOutcome::*;
        for (outcome, scoreable) in [
            (Landed, true),
            (GateFailed, true),
            (ReviewRejected, true),
            (Conflicted, false),
            (Cancelled, false),
            (Infra(InfraKind::BuildHost), false),
            (Infra(InfraKind::Git), false),
            (Infra(InfraKind::Store), false),
            (Infra(InfraKind::Contention), false),
        ] {
            assert_eq!(
                result(outcome, false, true).scoreable(),
                scoreable,
                "{outcome:?}"
            );
        }
        assert!(!result(Landed, true, true).scoreable(), "experiment-pinned");
        assert!(!result(Landed, false, false).scoreable(), "no routing");
    }

    #[test]
    fn a_result_round_trips_as_json() {
        let original = result(TerminalOutcome::Infra(InfraKind::Git), false, true);
        let json = serde_json::to_string(&original).unwrap();
        assert_eq!(
            serde_json::from_str::<TerminalResult>(&json).unwrap(),
            original
        );
    }
}
