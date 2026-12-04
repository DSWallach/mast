//! Durable projection of the merge queue's terminal results and review verdicts.

use super::runs::{attempt_id, capture_task_run_with_build, gate_outcome_id};
use super::stats::{AcceptanceReceipt, LandingReceipt, RetryEvidence, TerminalMetering};
use super::store::{record_in_with_build, sql_count, tier_from};
use super::{
    AttemptEnd, Attribution, FailureKind, ModelFitLedger, ModelKey, ModelTier, Outcome, TaskResult,
};
use crate::artifacts::ArtifactsService;
use crate::merge_queue::terminal::{SavedTerminal, SavedVerdict, TerminalOutcome};
use crate::merge_queue::{LandRequest, MergeQueue};
use crate::token_usage::TokenUsage;
use crate::{EngineError, WorkspaceHost};
use mast_proto::{HarnessId, ReviewSidecar, TaskClass, TaskRole};
use rusqlite::{Connection, OptionalExtension, params};

pub(super) const SCHEMA: &str = "
    DROP VIEW IF EXISTS model_fit_runs;
    ALTER TABLE model_outcomes ADD COLUMN build TEXT NOT NULL DEFAULT 'unknown';
    ALTER TABLE model_outcomes ADD COLUMN build_revision TEXT NOT NULL DEFAULT 'unknown';
    ALTER TABLE run_records ADD COLUMN build TEXT NOT NULL DEFAULT 'unknown';
    ALTER TABLE run_records ADD COLUMN build_revision TEXT NOT NULL DEFAULT 'unknown';
    CREATE TABLE run_terminal_attempts (
        attempt_id TEXT PRIMARY KEY NOT NULL,
        record_id TEXT,
        work_item_id TEXT NOT NULL,
        chat_id TEXT NOT NULL,
        project_id TEXT NOT NULL,
        space_id TEXT NOT NULL,
        at INTEGER NOT NULL,
        branch TEXT NOT NULL,
        tested_sha TEXT NOT NULL,
        landed_sha TEXT,
        accepted INTEGER,
        terminal_outcome TEXT NOT NULL,
        attribution TEXT NOT NULL,
        scored_outcome_id TEXT,
        harness TEXT,
        model TEXT,
        effort TEXT,
        experiment_pinned INTEGER,
        build TEXT NOT NULL,
        build_revision TEXT NOT NULL
    );
    CREATE INDEX run_terminal_attempts_by_run ON run_terminal_attempts(record_id);
";

pub(super) const METERING_SCHEMA: &str =
    "ALTER TABLE run_terminal_attempts ADD COLUMN metering TEXT;";

fn install(
    queue: &MergeQueue,
    ledger: ModelFitLedger,
    workspace: WorkspaceHost,
    artifacts: ArtifactsService,
    usage: Option<TokenUsage>,
) -> Result<tokio::task::JoinHandle<()>, crate::merge_queue::MergeQueueError> {
    let mut receiver = queue.subscribe_model_fit()?;
    Ok(tokio::spawn(async move {
        while let Some(request) = receiver.recv().await {
            let (ledger, workspace, artifacts, usage) = (
                ledger.clone(),
                workspace.clone(),
                artifacts.clone(),
                usage.clone(),
            );
            let attempt = request.id.clone();
            match tokio::task::spawn_blocking(move || {
                capture(&ledger, &workspace, &artifacts, usage.as_ref(), &request)
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(%attempt, %error, "model-fit queue projection failed")
                }
                Err(error) => {
                    tracing::warn!(%attempt, %error, "model-fit queue projection task failed")
                }
            }
        }
    }))
}

fn capture(
    ledger: &ModelFitLedger,
    workspace: &WorkspaceHost,
    artifacts: &ArtifactsService,
    usage: Option<&TokenUsage>,
    request: &LandRequest,
) -> Result<(), EngineError> {
    if request.owner.device_id != workspace.device_id() {
        return Ok(());
    }
    capture_unrecorded(
        ledger,
        &request.id,
        request.terminal.as_ref(),
        &request.saved_verdicts,
        |terminal| {
            capture_task_run_with_build(
                ledger,
                workspace,
                usage,
                &request.owner.chat_id,
                request.updated_at,
                AttemptEnd::TerminalObserved,
                None,
                Some((&request.work_item_id, &terminal.build)),
            )?;
            ledger.record_terminal(request)
        },
        |record_id, review| {
            let findings = artifacts
                .review_at_verdict(
                    &request.owner.space_id,
                    &review.reviewer_chat_id,
                    &review.reviewed_sha,
                    review.at,
                )
                .as_ref()
                .map(Findings::count);
            let chat = workspace.chat(&review.reviewer_chat_id)?.filter(|chat| {
                chat.device_id == workspace.device_id()
                    && chat.space_id.as_deref() == Some(request.owner.space_id.as_str())
            });
            let config = chat
                .as_ref()
                .and_then(|chat| workspace.chat_config(&chat.id));
            let model = chat
                .as_ref()
                .and_then(|chat| chat.actual_model.as_deref())
                .or_else(|| config.as_ref().and_then(|config| config.model.as_deref()));
            let at_start = chat.as_ref().map(|chat| chat.created_at.timestamp_millis());
            let usage = usage.zip(at_start).and_then(|(usage, start)| {
                match usage.attempt_usage(&review.reviewer_chat_id, start, review.at.saturating_add(1)) {
                    Ok(totals) => Some(totals),
                    Err(error) => {
                        tracing::warn!(%error, chat_id = %review.reviewer_chat_id, "could not read model-fit review token totals");
                        None
                    }
                }
            });
            ledger.record_review(
                request,
                record_id,
                review,
                findings,
                config.as_ref(),
                model,
                at_start,
                usage,
            )
        },
    )
}

fn capture_unrecorded(
    ledger: &ModelFitLedger,
    attempt: &str,
    terminal: Option<&SavedTerminal>,
    reviews: &[SavedVerdict],
    record_terminal: impl FnOnce(&SavedTerminal) -> Result<(), EngineError>,
    mut record_review: impl FnMut(&str, &SavedVerdict) -> Result<(), EngineError>,
) -> Result<(), EngineError> {
    if let Some(terminal) = terminal
        && !ledger.read(|db| terminal_exists(db, attempt))?
    {
        record_terminal(terminal)?;
    }
    for review in reviews {
        let record_id = review_record_id(attempt, review);
        if !ledger.read(|db| review_exists(db, &record_id))? {
            record_review(&record_id, review)?;
        }
    }
    Ok(())
}

fn terminal_exists(db: &Connection, attempt: &str) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM run_terminal_attempts WHERE attempt_id=?1)",
        [attempt],
        |row| row.get(0),
    )
}

fn review_exists(db: &Connection, record_id: &str) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM run_records WHERE record_id=?1)",
        [record_id],
        |row| row.get(0),
    )
}

fn review_record_id(attempt: &str, review: &SavedVerdict) -> String {
    let chat_key = mast_proto::derive_id(attempt, &review.reviewer_chat_id);
    mast_proto::derive_id(&chat_key, &review.reviewed_sha)
}

fn terminal_metering(
    request: &LandRequest,
    marker: &SavedTerminal,
    class: Option<TaskClass>,
    context_window_tokens: Option<u64>,
) -> TerminalMetering {
    // A review of a discarded candidate is still a review observation, but
    // only the active approval can be the receipt for this terminal attempt.
    let acceptance_receipt = request
        .verdict
        .as_ref()
        .filter(|v| v.approved)
        .and_then(|v| {
            let review = request.saved_verdicts.iter().find(|review| {
                review.approved
                    && review.reviewer_chat_id == v.reviewer_chat_id
                    && review.reviewed_sha == v.reviewed_sha
            })?;
            Some(AcceptanceReceipt {
                review_record_id: review_record_id(&request.id, review),
                reviewed_sha: review.reviewed_sha.clone(),
                at_ms: review.at,
            })
        });
    let landing_receipt = marker.landed_sha.as_ref().map(|sha| LandingReceipt {
        sha: sha.clone(),
        target_ref: request.target_ref.clone(),
        at_ms: request.updated_at,
    });
    TerminalMetering {
        operation_id: marker.operation_id.clone().into(),
        device_id: marker.device_id.clone().into(),
        task_role: class.map(|class| class.role).into(),
        context_window_tokens,
        acceptance_receipt,
        landing_receipt,
        retry: request.retry.as_ref().map(|retry| RetryEvidence {
            previous_attempt_id: retry.attempt_id.clone(),
            cause: retry.cause,
        }),
        target_requeues: Some(request.attempts),
        infrastructure_failure: match marker.outcome {
            TerminalOutcome::Infra(kind) => Some(kind),
            _ => None,
        },
        ..TerminalMetering::default()
    }
}

fn reviewer_class(task_class: Option<&str>) -> String {
    let class = task_class
        .and_then(|class| serde_json::from_str::<TaskClass>(class).ok())
        .map(|class| TaskClass {
            role: TaskRole::Reviewer,
            ..class
        });
    serde_json::to_string(&class).expect("TaskClass serializes")
}

fn wire_name(value: impl serde::Serialize) -> Option<String> {
    serde_json::to_value(value)
        .ok()?
        .as_str()
        .map(str::to_owned)
}

fn terminal_kind(outcome: TerminalOutcome) -> &'static str {
    match outcome {
        TerminalOutcome::Landed => "landed",
        TerminalOutcome::ReviewRejected => "review_rejected",
        TerminalOutcome::GateFailed => "gate_failed",
        TerminalOutcome::Conflicted => "conflicted",
        TerminalOutcome::Infra(_) => "infra",
        TerminalOutcome::Cancelled => "cancelled",
    }
}

fn scored_result(outcome: TerminalOutcome) -> Option<TaskResult> {
    match outcome {
        TerminalOutcome::Landed => Some(TaskResult::CleanPass),
        TerminalOutcome::ReviewRejected => {
            Some(TaskResult::Failed(FailureKind::SubstantiveReviewReject))
        }
        TerminalOutcome::GateFailed => Some(TaskResult::Failed(FailureKind::GateCompileOrTestFail)),
        _ => None,
    }
}

// Only infer tiers from model ids on an established provider ladder. An
// unknown id is still visible in statistics without teaching a tier floor.
fn known_tier(harness: HarnessId, model: &str) -> Option<ModelTier> {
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Findings {
    high: u64,
    medium: u64,
    low: u64,
    other: u64,
}

impl Findings {
    fn count(review: &ReviewSidecar) -> Self {
        let mut counts = Self::default();
        for severity in review
            .highlights
            .iter()
            .map(|finding| &finding.severity)
            .chain(
                review
                    .suggested_comments
                    .iter()
                    .map(|finding| &finding.severity),
            )
        {
            match severity.trim().to_ascii_lowercase().as_str() {
                "high" => counts.high += 1,
                "med" | "medium" => counts.medium += 1,
                "low" => counts.low += 1,
                _ => counts.other += 1,
            }
        }
        counts
    }
}

impl ModelFitLedger {
    /// Reconcile durable queue observations and project subsequent transitions.
    /// The receiver finishes after the queue is dropped and queued writes drain.
    pub fn observe_merge_queue(
        &self,
        queue: &MergeQueue,
        workspace: WorkspaceHost,
        artifacts: ArtifactsService,
        usage: Option<TokenUsage>,
    ) -> Result<tokio::task::JoinHandle<()>, crate::merge_queue::MergeQueueError> {
        install(queue, self.clone(), workspace, artifacts, usage)
    }

    pub(super) fn record_terminal(&self, request: &LandRequest) -> Result<(), EngineError> {
        let Some(marker) = &request.terminal else {
            return Ok(());
        };
        let Some(terminal) = request.terminal_result() else {
            return Ok(());
        };
        self.write(|tx| {
            if terminal_exists(tx, &request.id)? {
                return Ok(());
            }
            #[allow(clippy::type_complexity)] // inline type kept as is; an alias only adds churn
            let run: Option<(String, String, Option<i64>, Option<String>, bool, Option<u64>)> = tx.query_row(
                "SELECT record_id,task_class,tier,version,experiment_pinned,context_window_tokens FROM run_records
                 WHERE record_id=?1 AND work_item_id=?2 AND kind='task'",
                params![attempt_id(&request.owner.chat_id), request.work_item_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
            ).optional()?;
            let routing = terminal.routing.as_ref();
            let harness = routing.and_then(|routing| wire_name(routing.harness));
            let model = routing.and_then(|routing| routing.model.as_deref()).filter(|id| !id.is_empty());
            let effort = routing.and_then(|routing| routing.effort).and_then(wire_name);
            let experiment_pinned = match (&run, routing) {
                (Some((_, _, _, _, true, _)), _) => Some(true),
                (_, routing) => routing.map(|routing| routing.experiment_pinned),
            };
            let mut attribution = Attribution::Excluded;
            let mut scored_outcome_id = None;
            if terminal.scoreable() && experiment_pinned != Some(true)
                && let (Some((_, class, saved_tier, version, _, _)), Some(routing), Some(harness), Some(model), Some(result)) =
                    (&run, routing, &harness, model, scored_result(terminal.outcome))
                && let Some(tier) = saved_tier.map(tier_from).or_else(|| known_tier(routing.harness, model))
                && let Ok(task_class) = serde_json::from_str::<TaskClass>(class)
            {
                let outcome = Outcome {
                    outcome_id: gate_outcome_id(&request.id),
                    task_id: request.work_item_id.clone(),
                    task_class,
                    model: ModelKey::new(harness.as_str(), model),
                    version: version.clone().unwrap_or_default(),
                    tier, result, canary: false, peak_context_tokens: None, context_window_tokens: None,
                };
                attribution = record_in_with_build(tx, class, &outcome, request.updated_at, &marker.build)?.attribution;
                scored_outcome_id = Some(outcome.outcome_id);
            }
            let class = run.as_ref().and_then(|run| serde_json::from_str::<TaskClass>(&run.1).ok());
            let metering = terminal_metering(request, marker, class, run.as_ref().and_then(|run| run.5));
            let metering = serde_json::to_string(&metering).map_err(|error| {
                rusqlite::Error::ToSqlConversionFailure(Box::new(error))
            })?;
            tx.execute(
                "INSERT INTO run_terminal_attempts(
                    attempt_id,record_id,work_item_id,chat_id,project_id,space_id,at,branch,tested_sha,landed_sha,accepted,
                    terminal_outcome,attribution,scored_outcome_id,harness,model,effort,experiment_pinned,build,build_revision,metering
                 ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)",
                params![request.id, run.as_ref().map(|run| &run.0), request.work_item_id, request.owner.chat_id,
                    request.project_id, request.owner.space_id, request.updated_at, request.branch, request.tested_sha,
                    terminal.landed_sha, request.verdict.as_ref().map(|verdict| verdict.approved),
                    terminal_kind(terminal.outcome), attribution.as_str(), scored_outcome_id,
                    harness, model, effort, experiment_pinned, marker.build.build, marker.build.build_revision, metering],
            )?;
            // Approval can be projected before its implementing run is captured.
            if let Some((implementer_id, class, ..)) = &run {
                let class = reviewer_class(Some(class));
                for review in &request.saved_verdicts {
                    tx.execute(
                        "UPDATE run_records SET implementer_record_id=?1,
                            task_class=CASE WHEN task_class='null' THEN ?2 ELSE task_class END
                         WHERE record_id=?3 AND implementer_record_id IS NULL",
                        params![implementer_id, class, review_record_id(&request.id, review)],
                    )?;
                }
            }
            Ok(())
        })
    }

    #[allow(clippy::too_many_arguments)] // flat parameters; a params struct would reshape every caller
    fn record_review(
        &self,
        request: &LandRequest,
        record_id: &str,
        review: &SavedVerdict,
        findings: Option<Findings>,
        config: Option<&mast_proto::ChatConfig>,
        actual_model: Option<&str>,
        at_start: Option<i64>,
        usage: Option<super::RunUsage>,
    ) -> Result<(), EngineError> {
        let reviewer = review.reviewer.as_ref();
        let harness = config
            .map(|config| config.harness)
            .or_else(|| reviewer.map(|reviewer| reviewer.harness))
            .and_then(wire_name);
        let model =
            actual_model.or_else(|| reviewer.and_then(|reviewer| reviewer.model.as_deref()));
        let effort = config
            .and_then(|config| config.reasoning)
            .or_else(|| reviewer.and_then(|reviewer| reviewer.effort))
            .and_then(wire_name);
        let implementer_id = attempt_id(&request.owner.chat_id);
        self.write(|tx| {
            if review_exists(tx, record_id)? {
                return Ok(());
            }
            let class: Option<String> = tx.query_row(
                "SELECT task_class FROM run_records WHERE record_id=?1 AND work_item_id=?2",
                params![implementer_id, request.work_item_id], |row| row.get(0),
            ).optional()?;
            let implementer_id = class.as_ref().map(|_| implementer_id.as_str());
            let serialized = reviewer_class(class.as_deref());
            tx.execute(
                "INSERT INTO run_records(
                    record_id,kind,work_item_id,chat_id,at_start,at_end,task_class,harness,model,effort,wall_ms,
                    experiment_pinned,reviewed_sha,reviewer_harness,reviewer_model,reviewer_effort,cross_family,
                    implementer_record_id,approved,findings_high,findings_medium,findings_low,findings_other,
                    build,build_revision,input,output,cache_read,cache_write,reasoning,turns,tool_calls
                ) VALUES(?1,'review',?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?8,?9,?14,?15,?16,
                    ?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29)
                ON CONFLICT(record_id) DO NOTHING",
                params![
                    record_id, request.work_item_id, review.reviewer_chat_id, at_start.unwrap_or(review.at),
                    review.at, serialized, harness.as_deref().unwrap_or("unknown"), model, effort,
                    at_start.map_or(0, |at| review.at.saturating_sub(at).max(0)),
                    request.routing.as_ref().is_some_and(|routing| routing.experiment_pinned), review.reviewed_sha,
                    harness, reviewer.map(|r| r.cross_family), implementer_id, review.approved,
                    findings.map(|f| sql_count(f.high)), findings.map(|f| sql_count(f.medium)),
                    findings.map(|f| sql_count(f.low)), findings.map(|f| sql_count(f.other)),
                    review.build.build, review.build.build_revision,
                    usage.and_then(|u| u.input).map(sql_count), usage.and_then(|u| u.output).map(sql_count),
                    usage.and_then(|u| u.cache_read).map(sql_count), usage.and_then(|u| u.cache_write).map(sql_count),
                    usage.and_then(|u| u.reasoning).map(sql_count), usage.map(|u| sql_count(u.turns)),
                    usage.map(|u| sql_count(u.tool_calls)),
                ],
            )?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn replay_skips_usage_and_review_snapshot_reads_for_recorded_events() {
        use crate::merge_queue::terminal::BuildProvenance;
        use std::cell::Cell;

        let terminal = SavedTerminal {
            outcome: TerminalOutcome::GateFailed,
            landed_sha: None,
            build: BuildProvenance::current(),
            operation_id: None,
            device_id: None,
        };
        let reviews = [SavedVerdict {
            reviewed_sha: "commit".into(),
            reviewer_chat_id: "reviewer".into(),
            approved: true,
            at: 1,
            reviewer: None,
            build: BuildProvenance::current(),
        }];
        for (terminal_first, review_first) in [(false, false), (true, false), (false, true)] {
            let root = tempfile::tempdir().unwrap();
            let task_usage_reads = Cell::new(0);
            let snapshot_reads = Cell::new(0);
            let review_usage_reads = Cell::new(0);
            let replay = |have_terminal: bool, have_review: bool| {
                let ledger = ModelFitLedger::open(root.path()).unwrap();
                capture_unrecorded(
                &ledger,
                "attempt",
                have_terminal.then_some(&terminal),
                if have_review { &reviews } else { &[] },
                |_| {
                    task_usage_reads.set(task_usage_reads.get() + 1);
                    ledger.write(|tx| {
                        tx.execute(
                            "INSERT INTO run_terminal_attempts(
                                attempt_id,work_item_id,chat_id,project_id,space_id,at,branch,tested_sha,
                                terminal_outcome,attribution,build,build_revision
                             ) VALUES('attempt','item','task','project','space',1,'branch','commit',
                                'gate_failed','excluded','unknown','unknown')",
                            [],
                        )?;
                        Ok(())
                    })
                },
                |record_id, _| {
                    snapshot_reads.set(snapshot_reads.get() + 1);
                    review_usage_reads.set(review_usage_reads.get() + 1);
                    ledger.write(|tx| {
                        tx.execute(
                            "INSERT INTO run_records(
                                record_id,kind,work_item_id,chat_id,at_start,at_end,task_class,harness,
                                wall_ms,experiment_pinned
                             ) VALUES(?1,'review','item','reviewer',1,1,'null','unknown',0,0)",
                            [record_id],
                        )?;
                        Ok(())
                    })
                },
            )
            .unwrap();
            };
            let counts = || {
                (
                    task_usage_reads.get(),
                    snapshot_reads.get(),
                    review_usage_reads.get(),
                )
            };
            replay(terminal_first, review_first);
            assert_eq!(
                counts(),
                (
                    usize::from(terminal_first),
                    usize::from(review_first),
                    usize::from(review_first)
                )
            );
            for _ in 0..2 {
                replay(true, true);
                assert_eq!(counts(), (1, 1, 1));
            }
        }
    }

    #[test]
    fn review_findings_normalize_severity_and_keep_unrecognized_values() {
        let anchor = json!({"file": "src/lib.rs", "side": "right", "startLine": 1, "endLine": 1});
        let review: ReviewSidecar = serde_json::from_value(json!({
            "schema": "review",
            "pr": {"repo": "example/project", "number": 1, "headSha": "head", "baseSha": "base"},
            "summary": "",
            "steps": [],
            "highlights": [
                {"kind": "risk", "severity": " HIGH ", "text": "First", "anchor": anchor},
                {"kind": "risk", "severity": "med", "text": "Second", "anchor": anchor}
            ],
            "questions": [],
            "suggestedComments": [
                {"severity": "Medium", "body": "Third", "anchor": anchor},
                {"severity": "low", "body": "Fourth", "anchor": anchor},
                {"severity": "note", "body": "Fifth", "anchor": anchor}
            ]
        }))
        .unwrap();
        assert_eq!(
            Findings::count(&review),
            Findings {
                high: 1,
                medium: 2,
                low: 1,
                other: 1
            }
        );
    }
}
