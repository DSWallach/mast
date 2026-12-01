//! Maps the persisted outcomes ledger into bundle outcome observations.
use super::{export::safe_id, schema::*};
use crate::merge_queue::terminal::RetryCause;
use crate::model_fit::{self, Metered, ModelStats, TerminalMetering};
use anyhow::{Result, anyhow};
use mast_proto::TaskRole;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

/// Outcome rows plus the gaps the projection itself can see.
#[derive(Debug, Default, PartialEq)]
pub struct Ledger {
    pub outcomes: Vec<OutcomeProjection>,
    pub gaps: Vec<Gap>,
}

/// Read the ledger under `root` without writing and project it. `None` means
/// the profile has no ledger, which the exporter records as a gap.
pub fn read_ledger(root: &Path, instance_id: &str) -> Result<Option<Ledger>> {
    let stats = model_fit::read_model_stats(root).map_err(|error| anyhow!("{error}"))?;
    Ok(stats
        .ledger_available
        .then(|| project(&stats, instance_id)))
}

#[derive(Default)]
struct Cost {
    sum: u64,
    complete: bool,
}

#[derive(Default)]
struct Task<'a> {
    // Keyed by the role's snake_case name, because `TaskRole` has no ordering.
    roles: BTreeSet<Option<String>>,
    revisions: BTreeSet<&'a str>,
    costs: BTreeMap<Option<String>, Cost>,
    review_ids: BTreeSet<&'a str>,
    attempts: Vec<&'a model_fit::OutcomeProjection>,
}

/// One observation per (work item, build version, role), with task-level facts
/// copied onto each role row. A value the ledger cannot support stays `None`.
pub fn project(stats: &ModelStats, instance_id: &str) -> Ledger {
    let mut tasks: BTreeMap<(&str, Option<&str>), Task<'_>> = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for run in &stats.runs {
        let (Some(record), Some(item)) = (run["record_id"].as_str(), run["work_item_id"].as_str())
        else {
            continue;
        };
        if !seen.insert(record) {
            continue;
        }
        let task = tasks
            .entry((item, known(run["build"].as_str())))
            .or_default();
        let review = run["kind"] == "review";
        let role = if review {
            Some(TaskRole::Reviewer)
        } else {
            role_of(run["launch_role"].as_str()).or_else(|| role_of(run["task_role"].as_str()))
        };
        let role = role.map(role_text);
        task.roles.insert(role.clone());
        task.revisions
            .extend(known(run["build_revision"].as_str()));
        if review {
            task.review_ids.insert(record);
        }
        let cost = task.costs.entry(role).or_insert(Cost {
            sum: 0,
            complete: true,
        });
        match run["estimated_cost_usd_micros"]
            .as_u64()
            .and_then(|micros| cost.sum.checked_add(micros))
        {
            Some(sum) => cost.sum = sum,
            None => cost.complete = false,
        }
    }
    for attempt in &stats.terminal_attempts {
        let task = tasks
            .entry((&attempt.work_item_id, known(Some(&attempt.build))))
            .or_default();
        if let Metered::Known(role) = &attempt.metering.task_role {
            task.roles.insert(Some(role_text(*role)));
        }
        task.revisions.extend(known(Some(&attempt.build_revision)));
        if let Some(receipt) = &attempt.metering.acceptance_receipt {
            task.review_ids.insert(&receipt.review_record_id);
        }
        task.attempts.push(attempt);
    }
    let mut outcomes = Vec::new();
    let mut gaps = Vec::new();
    for ((item, version), mut task) in tasks {
        if task.roles.is_empty() {
            task.roles.insert(None);
        }
        let facts = TaskFacts::new(&task);
        let revision = (task.revisions.len() == 1)
            .then(|| task.revisions.first().map(|r| r.to_string()))
            .flatten();
        for role in &task.roles {
            let id = format!(
                "ledger:{instance_id}:{item}:{}:{}",
                part(version.unwrap_or("unknown")),
                part(role.as_deref().unwrap_or("unknown")),
            );
            if !safe_id(item) || !safe_id(&id) {
                continue;
            }
            if facts.conflict {
                // Two landing shas or branches for one task: the key stays unknown, visibly.
                gaps.push(Gap {
                    kind: GapKind::ConflictingOutcome,
                    subject_id: Some(item.into()),
                });
            }
            let cost = task.costs.get(role);
            outcomes.push(OutcomeProjection {
                observation_id: id,
                item_id: Some(item.into()),
                evidence: TaskEvidence {
                    w_task: None,
                    branch: facts.branch.clone(),
                    landing_sha: facts.landing_sha.clone(),
                },
                class: None,
                role: role_of(role.as_deref()),
                build: Build {
                    version: version.map(str::to_owned),
                    revision: revision.clone(),
                },
                source: OutcomeSource::Ledger,
                accepted: facts.accepted,
                landed: facts.landed,
                review_rounds: facts.review_rounds,
                reopens: None,
                repair_rounds: facts.repair_rounds,
                integrated_green_ms: None,
                stronger_model_escalations: None,
                quota: None,
                cost_usd_micros: cost.filter(|c| c.complete).map(|c| c.sum),
            });
        }
    }
    gaps.sort();
    gaps.dedup();
    Ledger { outcomes, gaps }
}

struct TaskFacts {
    accepted: Option<bool>,
    landed: Option<bool>,
    landing_sha: Option<String>,
    branch: Option<String>,
    review_rounds: Option<u64>,
    repair_rounds: Option<u64>,
    conflict: bool,
}

impl TaskFacts {
    fn new(task: &Task<'_>) -> Self {
        let attempts = &task.attempts;
        let all_rejected = !attempts.is_empty() && attempts.iter().all(|a| a.accepted == Some(false));
        let accepted = if attempts
            .iter()
            .any(|a| a.accepted == Some(true) || a.metering.acceptance_receipt.is_some())
        {
            Some(true)
        } else {
            all_rejected.then_some(false)
        };
        let shas: BTreeSet<String> = attempts
            .iter()
            .flat_map(|a| {
                a.landed_sha
                    .iter()
                    .cloned()
                    .chain(a.metering.landing_receipt.iter().map(|r| r.sha.clone()))
            })
            .filter(|sha| !sha.is_empty())
            .map(|sha| sha.to_ascii_lowercase())
            .collect();
        // Absent landing evidence only proves "not landed" when nothing was accepted.
        let landed = if !shas.is_empty() {
            Some(true)
        } else {
            all_rejected.then_some(false)
        };
        let branches: BTreeSet<&str> = attempts
            .iter()
            .map(|a| a.branch.as_str())
            .filter(|b| !b.is_empty())
            .collect();
        let gate_retries = attempts
            .iter()
            .filter(|a| {
                a.metering
                    .retry
                    .as_ref()
                    .is_some_and(|r| r.cause == RetryCause::GateFailure)
            })
            .count() as u64;
        let all_metered = attempts
            .iter()
            .all(|a| a.metering != TerminalMetering::default());
        Self {
            conflict: shas.len() > 1 || branches.len() > 1,
            accepted,
            landed,
            landing_sha: (shas.len() == 1).then(|| shas.first().cloned()).flatten(),
            branch: (branches.len() == 1).then(|| branches.first().map(|b| b.to_string())).flatten(),
            review_rounds: (!task.review_ids.is_empty()).then_some(task.review_ids.len() as u64),
            repair_rounds: if gate_retries > 0 {
                Some(gate_retries)
            } else if !attempts.is_empty() && all_metered {
                Some(0)
            } else {
                None
            },
        }
    }
}

fn known(value: Option<&str>) -> Option<&str> {
    value.filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("unknown"))
}

fn role_of(value: Option<&str>) -> Option<TaskRole> {
    serde_json::from_value(serde_json::Value::String(value?.into())).ok()
}

fn role_text(role: TaskRole) -> String {
    serde_json::to_value(role)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".into())
}

/// A version or role as one id component. Text that needed characters replaced
/// carries a short hash of the original, so "x+a" and "x_a" stay distinct.
fn part(value: &str) -> String {
    let clean: String = value
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c } else { '_' })
        .collect();
    if clean == value {
        return clean;
    }
    let digest = Sha256::digest(value.as_bytes());
    let hash: String = digest.iter().take(4).map(|byte| format!("{byte:02x}")).collect();
    format!("{clean}.h{hash}")
}
