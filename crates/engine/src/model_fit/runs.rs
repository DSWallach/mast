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
        tested_sha TEXT,
        outcome TEXT,
        attribution TEXT,
        successor_chat_id TEXT,
        link_kind TEXT,
        predecessor_record_id TEXT,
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
    CREATE INDEX IF NOT EXISTS run_records_successor ON run_records(successor_chat_id);
";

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
    VerifiedGate(TaskResult),
}

impl AttemptEnd {
    fn result(&self) -> Option<TaskResult> {
        match self {
            Self::Reported(_) => None,
            Self::Interrupted(result) => *result,
            Self::VerifiedGate(result) => Some(*result),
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
/// of the event that reported it.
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
}

impl ModelFitLedger {
    /// Append the run and any verified routing evidence in one transaction.
    /// Returns whether this call inserted the record.
    pub fn record_run(&self, run: &RunRecord) -> Result<bool, EngineError> {
        let class = class_key(&run.task_class)?;
        self.write(|tx| {
            let already_recorded: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM run_records WHERE record_id=?1)",
                [&run.record_id],
                |row| row.get(0),
            )?;
            if already_recorded {
                return Ok(false);
            }
            let result = run.end.result();
            let attribution =
                if let (AttemptEnd::VerifiedGate(result), false, Some(tier), Some(model)) = (
                    &run.end,
                    run.experiment_pinned,
                    run.tier,
                    run.model.as_deref(),
                ) {
                    Some(
                        record_in(
                            tx,
                            &class,
                            &Outcome {
                                outcome_id: run.record_id.clone(),
                                task_id: run.work_item_id.clone(),
                                task_class: run.task_class,
                                model: ModelKey::new(&run.harness, model),
                                version: run.version.clone().unwrap_or_default(),
                                tier,
                                result: *result,
                                canary: run.canary,
                                peak_context_tokens: run.peak_context_tokens,
                                context_window_tokens: run.context_window_tokens,
                            },
                            run.at_end,
                        )?
                        .attribution,
                    )
                } else {
                    result.map(|result| {
                        attribute(
                            result,
                            run.tier.unwrap_or_default(),
                            run.peak_context_tokens.filter(|_| run.tier.is_some()),
                            run.context_window_tokens,
                            0,
                        )
                    })
                };
            let predecessor: Option<String> = tx
                .query_row(
                    "SELECT record_id FROM run_records WHERE successor_chat_id=?1
                 ORDER BY at_end DESC, record_id LIMIT 1",
                    [&run.chat_id],
                    |row| row.get(0),
                )
                .optional()?;
            let usage = run.usage.unwrap_or_default();
            tx.execute(
                "INSERT INTO run_records(
                    record_id,kind,work_item_id,chat_id,parent_chat_id,at_start,at_end,
                    task_class,harness,model,version,effort,context_window_tokens,tier,
                    input,output,cache_read,cache_write,reasoning,wall_ms,turns,tool_calls,
                    outcome,attribution,successor_chat_id,link_kind,predecessor_record_id,tested_sha)
                 VALUES(?1,'task',?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,
                    ?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27)",
                params![
                    run.record_id,
                    run.work_item_id,
                    run.chat_id,
                    run.parent_chat_id,
                    run.at_start,
                    run.at_end,
                    class,
                    run.harness,
                    run.model,
                    run.version,
                    run.effort,
                    run.context_window_tokens.map(sql_count),
                    run.tier.map(tier_number),
                    usage.input.map(sql_count),
                    usage.output.map(sql_count),
                    usage.cache_read.map(sql_count),
                    usage.cache_write.map(sql_count),
                    usage.reasoning.map(sql_count),
                    run.at_end.saturating_sub(run.at_start).max(0),
                    run.usage.map(|usage| sql_count(usage.turns)),
                    run.usage.map(|usage| sql_count(usage.tool_calls)),
                    result.map(TaskResult::as_str),
                    attribution.map(|value| value.as_str()),
                    run.link
                        .as_ref()
                        .map(|link| link.successor_chat_id.as_str()),
                    run.link.as_ref().map(|link| link.kind.as_str()),
                    predecessor,
                    run.end.tested_sha(),
                ],
            )?;
            Ok(true)
        })
    }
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
) -> Result<(), EngineError> {
    let Some(chat) = workspace.chat(chat_id)? else {
        return Ok(());
    };
    if chat.device_id != workspace.device_id() {
        return Ok(());
    }
    let Some(space) = chat.space_id.as_deref() else {
        return Ok(());
    };
    let Some(work_item_id) = workspace.chat_assigned_work_item(chat_id, space) else {
        return Ok(());
    };
    let Some(config) = workspace.chat_config(chat_id) else {
        return Ok(());
    };
    let spec = workspace.chat_task_spec(chat_id, space).unwrap_or_default();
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
        record_id: mast_proto::derive_id(chat_id, "model-fit-attempt"),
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
        context_window_tokens: None,
        peak_context_tokens: None,
        usage,
        end,
        canary: false,
        experiment_pinned: spec.experiment_pinned,
        link,
    };
    ledger.record_run(&run)?;
    Ok(())
}
