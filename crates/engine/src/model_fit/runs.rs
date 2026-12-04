use super::store::{class_key, record_in, sql_count, tier_number};
use super::{ModelFitLedger, ModelKey, ModelTier, Outcome, TaskClass, TaskResult, attribute};
use crate::EngineError;
use rusqlite::{OptionalExtension, params};

pub(super) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS run_records(
        record_id TEXT PRIMARY KEY NOT NULL,
        kind TEXT NOT NULL,
        work_item_id TEXT NOT NULL,
        chat_id TEXT NOT NULL,
        parent_chat_id TEXT,
        at_start INTEGER NOT NULL,
        at_end INTEGER NOT NULL,
        task_class TEXT NOT NULL,
        harness TEXT NOT NULL,
        model TEXT,
        version TEXT,
        effort TEXT,
        context_window_tokens INTEGER,
        tier INTEGER,
        input INTEGER,
        output INTEGER,
        cache_read INTEGER,
        cache_write INTEGER,
        reasoning INTEGER,
        est_cost_micros INTEGER,
        quota_used_pct_start REAL,
        quota_used_pct_end REAL,
        wall_ms INTEGER NOT NULL,
        turns INTEGER,
        tool_calls INTEGER,
        experiment_pinned INTEGER NOT NULL,
        reviewed_sha TEXT,
        reviewer_harness TEXT,
        reviewer_model TEXT,
        reviewer_effort TEXT,
        cross_family INTEGER,
        implementer_record_id TEXT,
        approved INTEGER,
        findings_high INTEGER,
        findings_medium INTEGER,
        findings_low INTEGER,
        findings_other INTEGER
    );
    CREATE TABLE IF NOT EXISTS run_observations(
        record_id TEXT NOT NULL REFERENCES run_records(record_id),
        kind TEXT NOT NULL,
        observation_key TEXT NOT NULL,
        at INTEGER NOT NULL,
        tested_sha TEXT,
        outcome TEXT,
        attribution TEXT,
        successor_chat_id TEXT,
        link_kind TEXT,
        PRIMARY KEY(record_id, kind, observation_key)
    );
    CREATE INDEX IF NOT EXISTS run_observations_successor ON run_observations(successor_chat_id);
    CREATE TABLE IF NOT EXISTS run_usage_snapshots(
        record_id TEXT PRIMARY KEY NOT NULL REFERENCES run_records(record_id),
        input INTEGER,
        output INTEGER,
        cache_read INTEGER,
        cache_write INTEGER,
        reasoning INTEGER,
        turns INTEGER NOT NULL,
        tool_calls INTEGER NOT NULL
    );
";

/// Schema v6: how the chat was launched, and the price a record's cost used.
/// The view is built here and nowhere else, after every column it reads exists.
pub(super) const COST_ROLE_SCHEMA: &str = "
    ALTER TABLE run_records ADD COLUMN launch_role TEXT;
    ALTER TABLE run_records ADD COLUMN price_version TEXT;
    ALTER TABLE run_records ADD COLUMN price_fetched_ms INTEGER;
    ALTER TABLE run_usage_snapshots ADD COLUMN est_cost_micros INTEGER;
    ALTER TABLE run_usage_snapshots ADD COLUMN price_version TEXT;
    ALTER TABLE run_usage_snapshots ADD COLUMN price_fetched_ms INTEGER;
    DROP VIEW IF EXISTS model_fit_runs;
";

pub(super) const HANDOFF_SCHEMA: &str = "
    ALTER TABLE run_observations ADD COLUMN handoff_operation_id TEXT;
    UPDATE run_observations
       SET kind='handoff', observation_key=successor_chat_id
     WHERE kind='interrupted' AND link_kind='handoff' AND successor_chat_id IS NOT NULL;
    DROP VIEW IF EXISTS model_fit_runs;
";

pub(super) const RUNS_VIEW: &str = "
    CREATE VIEW model_fit_runs AS
        SELECT run.record_id,run.kind,run.work_item_id,run.chat_id,run.parent_chat_id,
            run.at_start,run.at_end AS first_observed_at,run.task_class,run.harness,run.model,run.version,
            run.effort,run.context_window_tokens,run.tier,run.experiment_pinned,
            COALESCE(usage.input,run.input) AS input,
            COALESCE(usage.output,run.output) AS output,
            COALESCE(usage.cache_read,run.cache_read) AS cache_read,
            COALESCE(usage.cache_write,run.cache_write) AS cache_write,
            COALESCE(usage.reasoning,run.reasoning) AS reasoning,
            COALESCE(usage.turns,run.turns) AS turns,
            COALESCE(usage.tool_calls,run.tool_calls) AS tool_calls,
            COALESCE(usage.est_cost_micros,run.est_cost_micros) AS est_cost_micros,
            COALESCE(usage.price_version,run.price_version) AS price_version,
            COALESCE(usage.price_fetched_ms,run.price_fetched_ms) AS price_fetched_ms,
            run.launch_role,run.quota_used_pct_start,run.quota_used_pct_end,run.wall_ms AS wall_ms_to_first_observation,
            run.reviewed_sha,run.reviewer_harness,run.reviewer_model,run.reviewer_effort,
            run.cross_family,run.implementer_record_id,run.approved,run.findings_high,
            run.findings_medium,run.findings_low,run.findings_other,
            (SELECT report.tested_sha FROM run_observations report
             WHERE report.record_id=run.record_id AND report.kind='report'
             ORDER BY report.rowid DESC LIMIT 1) AS tested_sha,
            COALESCE(gate.outcome, interrupted.outcome) AS outcome,
            COALESCE(gate.attribution, interrupted.attribution) AS attribution,
            COALESCE(handoff.successor_chat_id, interrupted.successor_chat_id) AS successor_chat_id,
            COALESCE(handoff.link_kind, interrupted.link_kind) AS link_kind,
            (SELECT link.record_id FROM run_observations link
             WHERE link.successor_chat_id=run.chat_id ORDER BY link.at,link.record_id LIMIT 1)
             AS predecessor_record_id
        FROM run_records run
        LEFT JOIN run_usage_snapshots usage ON usage.record_id=run.record_id
        LEFT JOIN run_observations gate ON gate.rowid=(
            SELECT newest.rowid FROM run_observations newest
            WHERE newest.record_id=run.record_id AND newest.kind='gate'
            ORDER BY newest.at DESC,newest.rowid DESC LIMIT 1
        )
        LEFT JOIN run_observations interrupted
            ON interrupted.record_id=run.record_id AND interrupted.kind='interrupted'
        LEFT JOIN run_observations handoff ON handoff.rowid=(
            SELECT newest.rowid FROM run_observations newest
            WHERE newest.record_id=run.record_id AND newest.kind='handoff'
            ORDER BY newest.at DESC,newest.rowid DESC LIMIT 1
        );
";

pub(crate) fn token_counts(usage: &RunUsage) -> crate::pricing::TokenCounts {
    crate::pricing::TokenCounts {
        input: usage.input,
        output: usage.output,
        cache_read: usage.cache_read,
        cache_write: usage.cache_write,
    }
}

/// Provider totals on this device. Optional counts preserve missing measurements.
#[derive(Debug, Clone, Copy, Default)]
pub struct RunUsage {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    pub reasoning: Option<u64>,
    pub turns: u64,
    pub tool_calls: u64,
}

#[derive(Debug, Clone, Copy)]
pub enum RunLinkKind {
    CreditFallback,
    ContextSwap,
    Handoff,
}

impl RunLinkKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::CreditFallback => "credit_fallback",
            Self::ContextSwap => "context_swap",
            Self::Handoff => "handoff",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RunLink {
    pub kind: RunLinkKind,
    pub successor_chat_id: String,
}

#[derive(Debug, Clone)]
pub enum AttemptEnd {
    Reported(String),
    Interrupted(Option<TaskResult>),
    VerifiedGate { attempt_id: String, result: TaskResult },
    TerminalObserved,
}

impl AttemptEnd {
    fn kind(&self) -> &'static str {
        match self {
            Self::Reported(_) => "report",
            Self::Interrupted(_) => "interrupted",
            Self::VerifiedGate { .. } => "gate",
            Self::TerminalObserved => "terminal",
        }
    }

    fn result(&self) -> Option<TaskResult> {
        match self {
            Self::Reported(_) | Self::TerminalObserved => None,
            Self::Interrupted(result) => *result,
            Self::VerifiedGate { result, .. } => Some(*result),
        }
    }

    fn observation_identity<'a>(&'a self, link: Option<&'a RunLink>) -> (&'static str, &'a str) {
        match (self, link) {
            (
                Self::Interrupted(_),
                Some(RunLink {
                    kind: RunLinkKind::Handoff,
                    successor_chat_id,
                }),
            ) => ("handoff", successor_chat_id),
            (Self::VerifiedGate { attempt_id, .. }, _) => (self.kind(), attempt_id),
            _ => (self.kind(), self.tested_sha().unwrap_or_default()),
        }
    }

    fn tested_sha(&self) -> Option<&str> {
        match self {
            Self::Reported(sha) => Some(sha),
            _ => None,
        }
    }
}

/// One task attempt. Its identity belongs to the attempt and survives retries
/// of the event that reported it. Its usage window and timing describe the
/// first recorded observation, while later distinct events append separately.
#[derive(Debug, Clone)]
pub struct RunRecord {
    pub record_id: String,
    pub work_item_id: String,
    pub chat_id: String,
    pub parent_chat_id: Option<String>,
    pub at_start: i64,
    pub at_end: i64,
    pub task_class: TaskClass,
    pub harness: String,
    pub model: Option<String>,
    pub version: Option<String>,
    pub effort: Option<String>,
    pub tier: Option<ModelTier>,
    pub context_window_tokens: Option<u64>,
    pub peak_context_tokens: Option<u64>,
    pub usage: Option<RunUsage>,
    pub end: AttemptEnd,
    pub canary: bool,
    pub experiment_pinned: bool,
    pub link: Option<RunLink>,
    /// The role the chat was launched in, as the registry row recorded it at launch.
    pub launch_role: Option<String>,
}

fn observation_exists(
    db: &rusqlite::Connection,
    record_id: &str,
    kind: &str,
    key: &str,
) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM run_observations WHERE record_id=?1 AND kind=?2 AND observation_key=?3)",
        params![record_id, kind, key],
        |row| row.get(0),
    )
}

impl ModelFitLedger {
    /// Append the attempt and its observation in the same transaction.
    /// Each kind of observation has its own replay identity.
    pub fn record_run(&self, run: &RunRecord) -> Result<bool, EngineError> {
        self.record_run_with_build(
            run,
            &crate::merge_queue::terminal::BuildProvenance::current(),
            None,
        )
    }

    fn record_run_with_build(
        &self,
        run: &RunRecord,
        build: &crate::merge_queue::terminal::BuildProvenance,
        handoff_operation_id: Option<&str>,
    ) -> Result<bool, EngineError> {
        let class = class_key(&run.task_class)?;
        // The record is the complete observation of its usage only when it carries
        // usage; a record without it gets its cost from the late-usage snapshot.
        let priced = run.usage.and_then(|usage| {
            self.price_snapshot()?
                .cost(run.model.as_deref(), &token_counts(&usage))
        });
        self.write(|tx| {
            let (kind, observation_key) = run.end.observation_identity(run.link.as_ref());
            if observation_exists(tx, &run.record_id, kind, observation_key)? {
                return Ok(false);
            }
            let usage = run.usage.unwrap_or_default();
            tx.execute(
                "INSERT INTO run_records(
                    record_id,kind,work_item_id,chat_id,parent_chat_id,at_start,at_end,
                    task_class,harness,model,version,effort,context_window_tokens,tier,
                    input,output,cache_read,cache_write,reasoning,wall_ms,turns,tool_calls,experiment_pinned,build,build_revision,launch_role,est_cost_micros,price_version,price_fetched_ms)
                 VALUES(?1,'task',?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,
                    ?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28)
                 ON CONFLICT(record_id) DO NOTHING",
                params![
                    run.record_id, run.work_item_id, run.chat_id, run.parent_chat_id,
                    run.at_start, run.at_end, class, run.harness, run.model, run.version,
                    run.effort, run.context_window_tokens.map(sql_count), run.tier.map(tier_number),
                    usage.input.map(sql_count), usage.output.map(sql_count), usage.cache_read.map(sql_count),
                    usage.cache_write.map(sql_count), usage.reasoning.map(sql_count),
                    run.at_end.saturating_sub(run.at_start).max(0),
                    run.usage.map(|usage| sql_count(usage.turns)),
                    run.usage.map(|usage| sql_count(usage.tool_calls)),
                    run.experiment_pinned, build.build, build.build_revision, run.launch_role,
                    priced.as_ref().map(|cost| cost.micros),
                    priced.as_ref().map(|cost| cost.price_version.as_str()),
                    priced.as_ref().map(|cost| cost.price_fetched_ms),
                ],
            )?;
            let pinned: bool = tx.query_row(
                "SELECT experiment_pinned FROM run_records WHERE record_id=?1",
                [&run.record_id],
                |row| row.get(0),
            )?;
            let result = run.end.result();
            let attribution = match (&run.end, pinned, run.tier, run.model.as_deref()) {
                (AttemptEnd::VerifiedGate { attempt_id, result }, false, Some(tier), Some(model)) => {
                    let outcome = Outcome {
                        outcome_id: gate_outcome_id(attempt_id),
                        task_id: run.work_item_id.clone(),
                        task_class: run.task_class,
                        model: ModelKey::new(&run.harness, model),
                        version: run.version.clone().unwrap_or_default(),
                        tier,
                        result: *result,
                        canary: run.canary,
                        peak_context_tokens: run.peak_context_tokens,
                        context_window_tokens: run.context_window_tokens,
                    };
                    Some(record_in(tx, &class, &outcome, run.at_end)?.attribution)
                }
                _ => result.map(|result| attribute(
                    result,
                    run.tier.unwrap_or_default(),
                    run.peak_context_tokens.filter(|_| run.tier.is_some()),
                    run.context_window_tokens,
                    0,
                )),
            };
            tx.execute(
                "INSERT INTO run_observations(record_id,kind,observation_key,at,tested_sha,outcome,attribution,successor_chat_id,link_kind,handoff_operation_id)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![
                    run.record_id, kind, observation_key, run.at_end, run.end.tested_sha(),
                    result.map(TaskResult::as_str), attribution.map(|value| value.as_str()),
                    run.link.as_ref().map(|link| link.successor_chat_id.as_str()),
                    run.link.as_ref().map(|link| link.kind.as_str()), handoff_operation_id,
                ],
            )?;
            Ok(true)
        })
    }
}

pub(crate) fn pending_task_usage(ledger: &ModelFitLedger) -> Result<Vec<String>, EngineError> {
    ledger.read(|db| {
        let mut stmt = db.prepare(
            "SELECT chat_id FROM run_records WHERE kind='task' AND turns IS NULL
             AND NOT EXISTS(SELECT 1 FROM run_usage_snapshots WHERE record_id=run_records.record_id)",
        )?;
        stmt.query_map([], |row| row.get(0))?.collect()
    })
}

pub(crate) fn settle_task_usage(
    ledger: &ModelFitLedger,
    usage: &crate::token_usage::TokenUsage,
    chat_id: &str,
) -> Result<(), EngineError> {
    let record_id = attempt_id(chat_id);
    let period = ledger.read(|db| {
        db.query_row(
            "SELECT at_start,at_end,model FROM run_records WHERE record_id=?1 AND turns IS NULL
             AND NOT EXISTS(SELECT 1 FROM run_usage_snapshots WHERE record_id=?1)",
            [&record_id],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, Option<String>>(2)?)),
        )
        .optional()
    })?;
    let Some((start, end, model)) = period else {
        return Ok(());
    };
    let totals = usage.attempt_usage(chat_id, start, end.saturating_add(1))?;
    // The snapshot current when the usage lands prices it; a later refresh
    // never rewrites it.
    let priced = ledger
        .price_snapshot()
        .and_then(|prices| prices.cost(model.as_deref(), &token_counts(&totals)));
    ledger.write(|tx| {
        tx.execute(
            "INSERT INTO run_usage_snapshots(record_id,input,output,cache_read,cache_write,reasoning,turns,tool_calls,
                est_cost_micros,price_version,price_fetched_ms)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11) ON CONFLICT(record_id) DO NOTHING",
            params![
                record_id, totals.input.map(sql_count), totals.output.map(sql_count),
                totals.cache_read.map(sql_count), totals.cache_write.map(sql_count),
                totals.reasoning.map(sql_count), sql_count(totals.turns), sql_count(totals.tool_calls),
                priced.as_ref().map(|cost| cost.micros),
                priced.as_ref().map(|cost| cost.price_version.as_str()),
                priced.as_ref().map(|cost| cost.price_fetched_ms),
            ],
        )?;
        Ok(())
    })
}

pub(super) fn gate_outcome_id(attempt_id: &str) -> String {
    mast_proto::derive_id(attempt_id, "model-fit-terminal")
}

pub(super) fn attempt_id(chat_id: &str) -> String {
    mast_proto::derive_id(chat_id, "model-fit-attempt")
}

/// Record only attempts from chats hosted on this device and assigned to work.
pub(crate) fn capture_task_run(
    ledger: &ModelFitLedger,
    workspace: &crate::WorkspaceHost,
    usage: Option<&crate::token_usage::TokenUsage>,
    chat_id: &str,
    at_end: i64,
    end: AttemptEnd,
    link: Option<RunLink>,
) -> Result<bool, EngineError> {
    capture_task_run_with_build(ledger, workspace, usage, chat_id, at_end, end, link, None)
}

#[allow(clippy::too_many_arguments)] // flat parameters; a params struct would reshape every caller
pub(super) fn capture_task_run_with_build(
    ledger: &ModelFitLedger,
    workspace: &crate::WorkspaceHost,
    usage: Option<&crate::token_usage::TokenUsage>,
    chat_id: &str,
    at_end: i64,
    end: AttemptEnd,
    link: Option<RunLink>,
    terminal: Option<(&str, &crate::merge_queue::terminal::BuildProvenance)>,
) -> Result<bool, EngineError> {
    let record_id = attempt_id(chat_id);
    let (kind, key) = end.observation_identity(link.as_ref());
    let handoff_operation_id = if kind == "handoff" {
        if ledger.read(|db| observation_exists(db, &record_id, kind, key))? {
            return Ok(false);
        }
        // The completion carries the original operation even when a retry
        // supplies a different one. A launch without that evidence has a gap.
        workspace
            .registry_row(mast_doc::KIND_CHATS, key)
            .filter(|row| {
                workspace.hand_off_recorded(chat_id, key)
                    && row
                        .fields
                        .get("userHandOffCompleted")
                        .and_then(|v| v.as_bool())
                        == Some(true)
            })
            .and_then(|row| {
                row.fields
                    .get("userHandOffOperationId")?
                    .as_str()
                    .map(str::to_owned)
            })
    } else {
        None
    };
    let Some(chat) = workspace.chat(chat_id)? else {
        return Ok(false);
    };
    if chat.device_id != workspace.device_id() {
        return Ok(false);
    }
    let Some(space) = chat.space_id.as_deref() else {
        return Ok(false);
    };
    let Some(work_item_id) = workspace.chat_assigned_work_item(chat_id, space) else {
        return Ok(false);
    };
    let Some(config) = workspace.chat_config(chat_id) else {
        return Ok(false);
    };
    let spec = workspace.chat_task_spec(chat_id, space);
    if let Some((expected_item, _)) = terminal
        && (expected_item != work_item_id || spec.is_none())
    {
        return Ok(false);
    }
    let spec = spec.unwrap_or_default();
    let at_start = chat.created_at.timestamp_millis();
    let usage = usage
        .map(|usage| usage.attempt_usage(chat_id, at_start, at_end.saturating_add(1)))
        .transpose()
        .unwrap_or_else(|error| {
            tracing::warn!(%error, %chat_id, "could not read attempt token totals");
            None
        });
    let harness = serde_json::to_value(config.harness).map_err(super::fail)?;
    let effort = config
        .reasoning
        .and_then(|level| serde_json::to_value(level).ok())
        .and_then(|level| level.as_str().map(str::to_owned));
    let run = RunRecord {
        record_id,
        work_item_id,
        chat_id: chat_id.to_owned(),
        parent_chat_id: chat.parent_chat_id,
        at_start,
        at_end,
        task_class: spec.task_class,
        harness: harness.as_str().unwrap_or_default().to_owned(),
        model: chat.actual_model.or(config.model),
        version: None,
        effort,
        tier: None,
        // A replay cannot recover the window from mutable chat settings.
        context_window_tokens: terminal
            .is_none()
            .then(|| config.model_options.get("contextWindow"))
            .flatten()
            .and_then(|value| value.as_u64().or_else(|| value.as_str()?.parse().ok()))
            .filter(|tokens| *tokens > 0),
        peak_context_tokens: None,
        usage,
        end,
        canary: false,
        experiment_pinned: spec.experiment_pinned,
        link,
        launch_role: workspace.chat_launch_role(chat_id),
    };
    let build = terminal.map_or_else(
        crate::merge_queue::terminal::BuildProvenance::current,
        |(_, build)| build.clone(),
    );
    ledger.record_run_with_build(&run, &build, handoff_operation_id.as_deref())?;
    Ok(usage.is_none())
}
