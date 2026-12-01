//! Read-only statistics for the active profile, including an older ledger
//! which the engine has not opened and upgraded yet.

use super::{fail, store::SCHEMA_VERSION};
use crate::EngineError;
use crate::merge_queue::terminal::{InfraKind, RetryCause};
use mast_proto::TaskRole;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

#[derive(Debug, Default, Serialize)]
pub struct ModelStats {
    pub ledger_available: bool,
    pub runs: Vec<Value>,
    /// Task runs grouped by launch role; `null` is a run with no recorded role.
    pub roles: Vec<Value>,
    pub terminal_attempts: Vec<OutcomeProjection>,
    pub outcomes: Vec<Value>,
    /// Added after the fields above; a reader of the older shape ignores it.
    pub recommendations: StatsRecommendations,
}

/// At most one entry per role, each with at most three runner-ups and a `why`
/// of at most 240 characters.
#[derive(Debug, Default, Serialize)]
pub struct StatsRecommendations {
    pub ledger_available: bool,
    pub data_as_of: Option<i64>,
    pub recommendations: Vec<mast_rpc::model_recommendations::RoleRecommendation>,
}

/// Allowlisted terminal observations. A missing optional field is a gap in
/// the evidence. Build revision and the full landing SHA refer to different
/// commits and are recorded independently.
#[derive(Debug, Deserialize, Serialize)]
pub struct OutcomeProjection {
    pub attempt_id: String,
    pub record_id: Option<String>,
    pub work_item_id: String,
    pub chat_id: String,
    pub branch: String,
    pub tested_sha: String,
    pub accepted: Option<bool>,
    pub landed_sha: Option<String>,
    pub terminal_outcome: String,
    pub attribution: String,
    pub scored_outcome_id: Option<String>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub experiment_pinned: Option<bool>,
    pub build: String,
    pub build_revision: String,
    #[serde(default)]
    pub metering: TerminalMetering,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Metered<T> {
    Missing(Unknown),
    Known(T),
}

impl<T> Default for Metered<T> {
    fn default() -> Self {
        Self::Missing(Unknown::Unknown)
    }
}

impl<T> From<Option<T>> for Metered<T> {
    fn from(value: Option<T>) -> Self {
        value.map_or_else(Self::default, Self::Known)
    }
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Unknown {
    Unknown,
}

/// Evidence saved with a terminal observation. A missing receipt is distinct
/// from a recorded review decision, and a same-commit rerun proves no repair.
#[derive(Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct TerminalMetering {
    pub operation_id: Metered<String>,
    pub package_id: Metered<String>,
    pub device_id: Metered<String>,
    pub task_role: Metered<TaskRole>,
    pub context_window_tokens: Option<u64>,
    pub acceptance_receipt: Option<AcceptanceReceipt>,
    pub landing_receipt: Option<LandingReceipt>,
    pub retry: Option<RetryEvidence>,
    pub target_requeues: Option<u32>,
    pub infrastructure_failure: Option<InfraKind>,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct AcceptanceReceipt {
    pub review_record_id: String,
    pub reviewed_sha: String,
    pub at_ms: i64,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct LandingReceipt {
    pub sha: String,
    pub target_ref: String,
    pub at_ms: i64,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct RetryEvidence {
    pub previous_attempt_id: String,
    pub cause: RetryCause,
}

pub fn read_model_stats(root: &Path) -> Result<ModelStats, EngineError> {
    let path = root.join("model-fit.sqlite3");
    match path.try_exists() {
        Ok(false) => return Ok(ModelStats::default()),
        Ok(true) => {}
        Err(error) => return Err(fail(error)),
    }
    let mut db =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(fail)?;
    db.busy_timeout(std::time::Duration::from_secs(2))
        .map_err(fail)?;
    let tx = db.transaction().map_err(fail)?;
    let version: i64 = tx
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(fail)?;
    if version > SCHEMA_VERSION {
        return Err(fail("ledger was written by a newer Mast version"));
    }
    let (build, revision) = if version >= 3 {
        ("build", "build_revision")
    } else {
        ("'unknown'", "'unknown'")
    };
    let runs = if version >= 2 {
        let handoff_operation = if version >= 5 {
            "(SELECT handoff_operation_id FROM run_observations handoff
              WHERE handoff.kind='handoff' AND handoff.record_id=r.record_id
                AND handoff.observation_key=v.successor_chat_id)"
        } else {
            "NULL"
        };
        let (cost, price_version, rate_date, role) = if version >= 6 {
            (
                "v.est_cost_micros",
                "v.price_version",
                "COALESCE(date(v.price_fetched_ms/1000,'unixepoch'),'unknown')",
                "r.launch_role",
            )
        } else {
            ("r.est_cost_micros", "NULL", "'unknown'", "NULL")
        };
        // The scored outcome of a run's newest terminal attempt carries the canary
        // flag, the peak context and the model version. Runs with no such link
        // predate those fields: their values are null and `canary_unknown` is set.
        let scored = |column: &str| {
            if version >= 3 {
                format!(
                    "(SELECT {column} FROM run_terminal_attempts a
                      JOIN model_outcomes o ON o.outcome_id=a.scored_outcome_id
                      WHERE a.record_id=r.record_id ORDER BY a.at DESC,a.attempt_id DESC LIMIT 1)"
                )
            } else {
                "NULL".to_owned()
            }
        };
        let canary = scored("CASE o.canary WHEN 1 THEN 'true' WHEN 0 THEN 'false' END");
        let peak = scored("o.peak_context_tokens");
        let model_version = scored("NULLIF(o.version,'')");
        let scored_result = scored("o.result");
        let scored_attribution = scored("o.attribution");
        // Production fills the tier on the scored outcome, not on the run record.
        let tier = format!("COALESCE({}, r.tier)", scored("o.tier"));
        let space_id = if version >= 3 {
            // Only task runs have a terminal attempt of their own, so a review run takes the Space
            // of the attempt that landed the task it reviewed.
            "COALESCE(
              (SELECT a.space_id FROM run_terminal_attempts a
               WHERE a.record_id=r.record_id ORDER BY a.at DESC,a.attempt_id DESC LIMIT 1),
              (SELECT a.space_id FROM run_terminal_attempts a
               WHERE a.work_item_id=r.work_item_id AND a.space_id IS NOT NULL
               ORDER BY a.at DESC,a.attempt_id DESC LIMIT 1))"
        } else {
            "NULL"
        };
        let terminal_outcome = if version >= 3 {
            "(SELECT a.terminal_outcome FROM run_terminal_attempts a
              WHERE a.record_id=r.record_id ORDER BY a.at DESC,a.attempt_id DESC LIMIT 1)"
        } else {
            "NULL"
        };
        json_rows(&tx, &format!(
            "SELECT json_object(
                'peak_context_tokens',{peak},'model_version',{model_version},'tier',{tier},
                'space_id',{space_id},
                'scored_result',{scored_result},'scored_attribution',{scored_attribution},
                'terminal_outcome',{terminal_outcome},
                'experiment_pinned',json(CASE r.experiment_pinned WHEN 0 THEN 'false' ELSE 'true' END),
                'canary',json({canary}),'canary_unknown',json(CASE WHEN {canary} IS NULL THEN 'true' ELSE 'false' END),
                'record_id',r.record_id,'kind',r.kind,'work_item_id',r.work_item_id,'chat_id',r.chat_id,
                'task_class',json(r.task_class),'harness',r.harness,'model',r.model,'effort',r.effort,
                'input',v.input,'output',v.output,'cache_read',v.cache_read,'cache_write',v.cache_write,
                'reasoning',v.reasoning,'estimated_cost_usd_micros',{cost},'price_version',{price_version},
                'launch_role',{role},
                'turns',v.turns,'tool_calls',v.tool_calls,'tested_sha',v.tested_sha,
                'reviewed_sha',r.reviewed_sha,
                'approved',json(CASE r.approved WHEN 1 THEN 'true' WHEN 0 THEN 'false' ELSE 'null' END),
                'cross_family',json(CASE r.cross_family WHEN 1 THEN 'true' WHEN 0 THEN 'false' ELSE 'null' END),
                'findings_high',r.findings_high,'findings_medium',r.findings_medium,
                'findings_low',r.findings_low,'findings_other',r.findings_other,
                'build',{build},'build_revision',{revision},
                'task_role',CASE WHEN r.kind='review' THEN 'reviewer'
                                 ELSE COALESCE(json_extract(r.task_class,'$.role'),'unknown') END,
                'context_window_tokens',r.context_window_tokens,'wall_ms',r.wall_ms,
                'observed_at_ms',r.at_end,'price_rate_date',{rate_date},
                'successor_chat_id',v.successor_chat_id,'link_kind',v.link_kind,
                'handoff_operation_id',CASE WHEN v.link_kind='handoff' THEN COALESCE({handoff_operation},'unknown') END)
             FROM run_records r JOIN model_fit_runs v USING(record_id)
             ORDER BY r.at_end,r.record_id"
        ))?
    } else {
        Vec::new()
    };
    let terminal_attempts = if version >= 3 {
        let metering = if version >= 4 { "metering" } else { "NULL" };
        json_rows(&tx, &format!(
            "SELECT json_object(
                'attempt_id',attempt_id,'record_id',record_id,'work_item_id',work_item_id,'chat_id',chat_id,
                'branch',branch,'tested_sha',tested_sha,'landed_sha',landed_sha,'terminal_outcome',terminal_outcome,
                'accepted',json(CASE accepted WHEN 1 THEN 'true' WHEN 0 THEN 'false' ELSE 'null' END),
                'attribution',attribution,'scored_outcome_id',scored_outcome_id,
                'harness',harness,'model',model,'effort',effort,
                'experiment_pinned',json(CASE experiment_pinned WHEN 1 THEN 'true' WHEN 0 THEN 'false' ELSE 'null' END),
                'build',build,'build_revision',build_revision,
                'metering',json(COALESCE({metering},'{{}}')))
             FROM run_terminal_attempts ORDER BY at,attempt_id"
        ))?
    } else {
        Vec::new()
    };
    let outcomes = if version >= 1 {
        json_rows(&tx, &format!(
            "SELECT json_object(
                'outcome_id',outcome_id,'work_item_id',task_id,'task_class',json(task_class),'harness',harness,
                'model',model,'model_version',NULLIF(version,''),'result',result,'attribution',attribution,
                'build',{build},'build_revision',{revision})
             FROM model_outcomes ORDER BY seq"
        ))?
    } else {
        Vec::new()
    };
    let mut stats = ModelStats {
        ledger_available: true,
        roles: aggregate_roles(&runs),
        runs,
        terminal_attempts,
        outcomes,
        recommendations: StatsRecommendations::default(),
    };
    stats.recommendations = space_recommendations(&stats);
    Ok(stats)
}

/// The Space-wide recommendations against the Space defaults, from the rows
/// already loaded.
fn space_recommendations(stats: &ModelStats) -> StatsRecommendations {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64);
    let inputs = super::recommend_role::Inputs {
        now_ms,
        space_id: None,
        project_id: None,
        project_of: &|_| None,
        effective: &|_| super::recommend_role::Effective::default(),
        offered_windows: &|_| Vec::new(),
    };
    let found = super::recommend_role::recommend(stats, &inputs, None);
    StatsRecommendations {
        ledger_available: true,
        data_as_of: found.data_as_of,
        recommendations: found.items,
    }
}

/// Group task runs by launch role. Known token counts are summed and an unmeasured
/// one is left out, so `*_known_runs` says how many runs each sum covers. Cost is
/// the sum of stored per-run costs over `priced_runs`; runs without a price are
/// counted in `unpriced_runs`, never as zero. Mixed price versions are listed.
fn aggregate_roles(runs: &[Value]) -> Vec<Value> {
    let mut groups: std::collections::BTreeMap<Option<String>, Vec<&Value>> = Default::default();
    for run in runs.iter().filter(|run| run["kind"] == "task") {
        let role = run["launch_role"].as_str().map(str::to_owned);
        groups.entry(role).or_default().push(run);
    }
    let sum = |rows: &[&Value], key: &str| {
        let known: Vec<u64> = rows.iter().filter_map(|run| run[key].as_u64()).collect();
        (known.iter().sum::<u64>(), known.len())
    };
    groups
        .into_iter()
        .map(|(role, rows)| {
            let (input, input_runs) = sum(&rows, "input");
            let (output, output_runs) = sum(&rows, "output");
            let (cost, priced) = sum(&rows, "estimated_cost_usd_micros");
            let versions: std::collections::BTreeSet<&str> = rows
                .iter()
                .filter_map(|run| run["price_version"].as_str())
                .collect();
            serde_json::json!({
                "launch_role": role,
                "runs": rows.len(),
                "input": input, "input_known_runs": input_runs,
                "output": output, "output_known_runs": output_runs,
                "estimated_cost_usd_micros": (priced > 0).then_some(cost),
                "priced_runs": priced,
                "unpriced_runs": rows.len() - priced,
                "price_versions": versions,
            })
        })
        .collect()
}

fn json_rows<T: serde::de::DeserializeOwned>(
    db: &Connection,
    sql: &str,
) -> Result<Vec<T>, EngineError> {
    let mut statement = db.prepare(sql).map_err(fail)?;
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(fail)?
        .map(|row| serde_json::from_str(&row.map_err(fail)?).map_err(fail))
        .collect()
}
