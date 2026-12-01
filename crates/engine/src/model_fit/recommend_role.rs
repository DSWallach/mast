//! What the ledger suggests for each launch role: a model, a reasoning effort and
//! a context window. Pure over a [`ModelStats`] snapshot; nothing is written.
//! See `docs/internal/model-fit.md`.

use super::within_margin::{
    Cost, MARGIN_PP, MIN_N, Scored, TierTokens, cheapest_within_margin, wilson_bounds,
};
use super::{HALF_LIFE_MS, ModelKey, ModelStats, ModelTier, context_ceiling};
use mast_proto::{LaunchRole, ReasoningLevel, StandingRoleModel};
use mast_rpc::model_recommendations::{
    Confidence, RecommendationState, RoleRecommendation, RunnerUp,
};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};

/// A candidate escalated on more than this share of its weighted runs is dropped.
pub(crate) const MAX_ESCALATION_RATE: f64 = 0.20;
/// Reviewer margin, in findings per review. The reviewer signal is a count per
/// review, not a proportion, so a percentage-point margin never applies to it.
pub(crate) const REVIEWER_MARGIN_FINDINGS: f64 = 0.25;
/// Roles advised, in display order.
pub(crate) const ROLES: [LaunchRole; 6] = [
    LaunchRole::Worker,
    LaunchRole::Reviewer,
    LaunchRole::Verifier,
    LaunchRole::Lead,
    LaunchRole::Manager,
    LaunchRole::Coordinator,
];

const MIN_PEAKS: usize = 5;
const OVERLOAD_LIMIT_PERCENT: u64 = 10;
const MEDIUM_N: u32 = 15;
const HIGH_N: u32 = 30;
const HIGH_CURRENT_N: u32 = 10;
const RUNNER_UPS: usize = 3;
pub(crate) const WHY_MAX_CHARS: usize = 240;

/// What a role launches with now, each field resolved, and the suggestion the
/// user dismissed.
#[derive(Debug, Clone, Default)]
pub(crate) struct Effective {
    pub model: Option<ModelKey>,
    pub effort: Option<ReasoningLevel>,
    pub window: Option<u64>,
    pub dismissed: Option<String>,
}

pub(crate) struct Inputs<'a> {
    pub now_ms: i64,
    /// The project whose runs are tried first; `None` is the Space-wide scope.
    pub project_id: Option<&'a str>,
    /// The project a run's work item belongs to.
    pub project_of: &'a dyn Fn(&str) -> Option<String>,
    pub effective: &'a dyn Fn(LaunchRole) -> Effective,
    /// The context windows a model offers, ascending. Empty: the windows the
    /// model's own runs used.
    pub offered_windows: &'a dyn Fn(&ModelKey) -> Vec<u64>,
}

pub(crate) struct Recommendations {
    pub items: Vec<RoleRecommendation>,
    /// When the newest run that was counted was observed.
    pub data_as_of: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Class {
    Success,
    Failure,
    /// A first review rejection: neither a success nor a failure.
    Neutral,
    /// The context was overfull. Feeds the window rule only.
    Overload,
}

struct Row {
    role: LaunchRole,
    project: Option<String>,
    key: ModelKey,
    effort: Option<String>,
    tier: ModelTier,
    at_ms: i64,
    weight: f64,
    recent: bool,
    window: Option<u64>,
    peak: Option<u64>,
    class: Class,
    escalated: bool,
    cost: Option<i64>,
    tokens: u64,
    findings: Option<f64>,
    cross_family: bool,
}

pub(crate) fn recommend(
    stats: &ModelStats,
    inputs: &Inputs<'_>,
    roles: Option<&[LaunchRole]>,
) -> Recommendations {
    let rows = rows(stats, inputs);
    let data_as_of = rows.iter().map(|row| row.at_ms).max();
    let items = ROLES
        .iter()
        .filter(|role| roles.is_none_or(|wanted| wanted.contains(role)))
        .map(|&role| {
            let of_role: Vec<&Row> = rows.iter().filter(|row| row.role == role).collect();
            advise(role, &of_role, inputs)
        })
        .collect();
    Recommendations { items, data_as_of }
}

// --- rows ---------------------------------------------------------------

fn role_of(run: &Value) -> Option<LaunchRole> {
    if run["kind"] == "review" {
        return Some(LaunchRole::Reviewer);
    }
    if let Some(named) = run["launch_role"].as_str() {
        return match serde_json::from_value::<LaunchRole>(Value::String(named.to_owned())) {
            Ok(LaunchRole::Unknown) | Err(_) => None,
            Ok(role) => Some(role),
        };
    }
    match run["task_role"].as_str()? {
        "implementer" | "test_author" | "doc_writer" => Some(LaunchRole::Worker),
        "reviewer" => Some(LaunchRole::Reviewer),
        "spec_auditor" => Some(LaunchRole::Verifier),
        "lead_integrator" => Some(LaunchRole::Lead),
        _ => None,
    }
}

fn rows(stats: &ModelStats, inputs: &Inputs<'_>) -> Vec<Row> {
    let escalated: HashSet<(&str, &str, &str)> = stats
        .outcomes
        .iter()
        .filter(|outcome| outcome["result"] == "parent_quality_escalation")
        .filter_map(|outcome| {
            Some((
                outcome["work_item_id"].as_str()?,
                outcome["harness"].as_str()?,
                outcome["model"].as_str()?,
            ))
        })
        .collect();
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    let mut versions: HashMap<ModelKey, Vec<(i64, String, usize)>> = HashMap::new();
    for run in &stats.runs {
        let Some(record) = run["record_id"].as_str() else { continue };
        if !seen.insert(record) {
            continue;
        }
        if run["experiment_pinned"] == true
            || run["canary"] == true
            || run["scored_attribution"] == "excluded"
            || matches!(
                run["terminal_outcome"].as_str(),
                Some("conflicted" | "cancelled" | "infra")
            )
        {
            continue;
        }
        let (Some(role), Some(harness), Some(model)) = (
            role_of(run),
            run["harness"].as_str(),
            run["model"].as_str().filter(|model| !model.is_empty()),
        ) else {
            continue;
        };
        let work_item = run["work_item_id"].as_str().unwrap_or_default();
        let is_escalated = run["scored_result"] == "parent_quality_escalation"
            || escalated.contains(&(work_item, harness, model));
        let findings = (role == LaunchRole::Reviewer).then(|| {
            let high = run["findings_high"].as_u64();
            let medium = run["findings_medium"].as_u64();
            (high.is_some() || medium.is_some())
                .then(|| (high.unwrap_or(0) + medium.unwrap_or(0)) as f64)
        });
        let class = if role == LaunchRole::Reviewer && run["kind"] == "review" {
            if findings.flatten().is_none() {
                continue;
            }
            Class::Success
        } else {
            match run["scored_attribution"].as_str() {
                Some("success") if is_escalated => Class::Failure,
                Some("success") => Class::Success,
                Some("reasoning_inadequacy") => Class::Failure,
                Some("below_threshold") => Class::Neutral,
                Some("context_overload") => Class::Overload,
                _ if is_escalated => Class::Failure,
                _ => continue,
            }
        };
        let at_ms = run["observed_at_ms"].as_i64().unwrap_or(0);
        let age = (inputs.now_ms - at_ms).max(0);
        rows.push(Row {
            role,
            project: (inputs.project_of)(work_item),
            key: ModelKey::new(harness, model),
            effort: run["effort"].as_str().map(str::to_owned),
            tier: match run["tier"].as_i64() {
                Some(..=1) | None => ModelTier::Small,
                Some(2) => ModelTier::Medium,
                Some(_) => ModelTier::Large,
            },
            at_ms,
            weight: 0.5_f64.powf(age as f64 / HALF_LIFE_MS as f64),
            recent: age <= HALF_LIFE_MS,
            window: run["context_window_tokens"].as_u64(),
            peak: run["peak_context_tokens"].as_u64(),
            class,
            escalated: is_escalated,
            cost: run["estimated_cost_usd_micros"].as_i64(),
            tokens: run["input"].as_u64().unwrap_or(0) + run["output"].as_u64().unwrap_or(0),
            findings: findings.flatten(),
            cross_family: run["cross_family"] == true,
        });
        // The version is read below, once every row's age is known.
        if let Some(version) = run["model_version"].as_str() {
            versions
                .entry(ModelKey::new(harness, model))
                .or_default()
                .push((at_ms, version.to_owned(), rows.len() - 1));
        }
    }
    decay_old_versions(&mut rows, versions);
    rows
}

/// Rows from an older version of a model weigh half. The latest version is the
/// one on the newest row that names one, so a model's first version is never
/// decayed, and a row with no version never is.
fn decay_old_versions(rows: &mut [Row], versions: HashMap<ModelKey, Vec<(i64, String, usize)>>) {
    for seen in versions.into_values() {
        let Some((_, latest, _)) = seen.iter().max_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1))) else {
            continue;
        };
        for (_, version, index) in &seen {
            if version != latest {
                rows[*index].weight *= 0.5;
            }
        }
    }
}

// --- candidates ---------------------------------------------------------

#[derive(Default)]
struct Tally {
    n: u32,
    weight: f64,
    successes: f64,
    escalated: f64,
    recent: f64,
    cost_sum: i64,
    cost_runs: u32,
    cost_successes: u32,
    tokens: u64,
    tier: Option<(i64, ModelTier)>,
    efforts: BTreeMap<String, f64>,
    findings: f64,
    findings_squared: f64,
}

fn tally(rows: &[&Row]) -> BTreeMap<ModelKey, Tally> {
    let mut out: BTreeMap<ModelKey, Tally> = BTreeMap::new();
    for row in rows
        .iter()
        .filter(|row| matches!(row.class, Class::Success | Class::Failure))
    {
        let t = out.entry(row.key.clone()).or_default();
        t.n += 1;
        t.weight += row.weight;
        if row.class == Class::Success {
            t.successes += row.weight;
        }
        if row.escalated {
            t.escalated += row.weight;
        }
        if row.recent {
            t.recent += row.weight;
        }
        if let Some(cost) = row.cost {
            t.cost_sum += cost;
            t.cost_runs += 1;
            t.cost_successes += u32::from(row.class == Class::Success);
        }
        t.tokens += row.tokens;
        if t.tier.is_none_or(|(at, _)| row.at_ms >= at) {
            t.tier = Some((row.at_ms, row.tier));
        }
        if let Some(effort) = &row.effort {
            *t.efforts.entry(effort.clone()).or_default() += row.weight;
        }
        if let Some(x) = row.findings {
            t.findings += row.weight * x;
            t.findings_squared += row.weight * x * x;
        }
    }
    out
}

/// Score intervals: Wilson bounds in percent for success, a normal interval in
/// findings per review for the reviewer. Weights give the effective n, rounded
/// down. A worker or verifier escalated too often is dropped here.
fn scores(role: LaunchRole, tallies: &BTreeMap<ModelKey, Tally>) -> Vec<Scored> {
    tallies
        .iter()
        .filter_map(|(key, t)| {
            let n_eff = t.weight.floor();
            let (lower, upper) = if n_eff < 1.0 {
                (0.0, 0.0)
            } else if role == LaunchRole::Reviewer {
                let mean = t.findings / t.weight;
                let variance = (t.findings_squared / t.weight - mean * mean).max(0.0);
                let half = 1.96 * (variance / n_eff).sqrt();
                ((mean - half).max(0.0), mean + half)
            } else {
                if t.escalated / t.weight > MAX_ESCALATION_RATE + 1e-9 {
                    return None;
                }
                wilson_bounds(t.successes / t.weight * n_eff, n_eff)
            };
            Some(Scored { key: key.clone(), lower_bound: lower, upper_bound: upper, n: t.n })
        })
        .collect()
}

fn choose<'a>(
    role: LaunchRole,
    scored: &'a [Scored],
    tallies: &BTreeMap<ModelKey, Tally>,
) -> Option<&'a Scored> {
    let margin = if role == LaunchRole::Reviewer { REVIEWER_MARGIN_FINDINGS } else { MARGIN_PP };
    let price = |key: &ModelKey| {
        let t = tallies.get(key)?;
        (t.cost_runs > 0).then(|| Cost(t.cost_sum / i64::from(t.cost_successes.max(1))))
    };
    let fallback = |key: &ModelKey| {
        tallies.get(key).map_or(
            TierTokens { tier: ModelTier::Small, tokens: 0 },
            |t| TierTokens {
                tier: t.tier.map_or(ModelTier::Small, |(_, tier)| tier),
                tokens: t.tokens / u64::from(t.n.max(1)),
            },
        )
    };
    cheapest_within_margin(scored, margin, &price, &fallback)
}

struct Pick {
    key: ModelKey,
    n: u32,
    lower: f64,
    overlap: bool,
    recent_share: f64,
    current_n: u32,
    effort: Option<String>,
    /// Pass rate in percent, or findings per review for the reviewer.
    signal: f64,
    cost_per_landed: Option<i64>,
    cross_family: bool,
    runners: Vec<RunnerUp>,
}

struct Evaluation {
    /// The most runs any candidate has, including those dropped.
    have: u32,
    pick: Option<Pick>,
}

fn pick_from(
    role: LaunchRole,
    chosen: &Scored,
    scored: &[Scored],
    tallies: &BTreeMap<ModelKey, Tally>,
    effective: &Effective,
    cross_family: bool,
) -> Pick {
    let t = &tallies[&chosen.key];
    let best = scored
        .iter()
        .max_by(|a, b| a.lower_bound.total_cmp(&b.lower_bound).then(b.key.cmp(&a.key)))
        .unwrap_or(chosen);
    let mut others: Vec<&Scored> = scored.iter().filter(|c| c.key != chosen.key && c.n >= MIN_N).collect();
    others.sort_by(|a, b| b.lower_bound.total_cmp(&a.lower_bound).then(a.key.cmp(&b.key)));
    Pick {
        key: chosen.key.clone(),
        n: chosen.n,
        lower: chosen.lower_bound,
        overlap: best.key != chosen.key && chosen.upper_bound >= best.lower_bound,
        recent_share: if t.weight > 0.0 { t.recent / t.weight } else { 0.0 },
        current_n: effective.model.as_ref().and_then(|key| tallies.get(key)).map_or(0, |t| t.n),
        effort: t
            .efforts
            .iter()
            .max_by(|a, b| a.1.total_cmp(b.1).then(b.0.cmp(a.0)))
            .map(|(effort, _)| effort.clone()),
        signal: if role == LaunchRole::Reviewer {
            t.findings / t.weight
        } else {
            t.successes / t.weight * 100.0
        },
        cost_per_landed: (t.cost_runs > 0).then(|| t.cost_sum / i64::from(t.cost_successes.max(1))),
        cross_family,
        runners: others
            .into_iter()
            .take(RUNNER_UPS)
            .map(|c| RunnerUp {
                model: StandingRoleModel { harness: c.key.harness.clone(), model: Some(c.key.model.clone()) },
                n: c.n,
                lower_bound: c.lower_bound,
                upper_bound: c.upper_bound,
            })
            .collect(),
    }
}

fn evaluate(role: LaunchRole, rows: &[&Row], effective: &Effective) -> Evaluation {
    // The reviewer is judged across families first: a reviewer from the worker's
    // own family shares its blind spots, so it is chosen only when no
    // cross-family reviewer has enough runs.
    let pools: Vec<Vec<&Row>> = if role == LaunchRole::Reviewer {
        vec![
            rows.iter().filter(|r| r.cross_family).copied().collect(),
            rows.iter().filter(|r| !r.cross_family).copied().collect(),
        ]
    } else {
        vec![rows.to_vec()]
    };
    let mut have = 0;
    let mut pick = None;
    for (index, pool) in pools.iter().enumerate() {
        let tallies = tally(pool);
        have = have.max(tallies.values().map(|t| t.n).max().unwrap_or(0));
        if pick.is_some() {
            continue;
        }
        let scored = scores(role, &tallies);
        if let Some(chosen) = choose(role, &scored, &tallies) {
            let cross = role == LaunchRole::Reviewer && index == 0;
            pick = Some(pick_from(role, chosen, &scored, &tallies, effective, cross));
        }
    }
    Evaluation { have, pick }
}

// --- window -------------------------------------------------------------

/// The smallest offered window whose hard-swap ceiling holds the p90 peak, or,
/// when 10% or more of the runs overloaded, the smallest larger one. `None`
/// when too few peaks are known, nothing fits, or it equals the current window.
fn window_rule(
    rows: &[&Row],
    key: &ModelKey,
    current: Option<u64>,
    inputs: &Inputs<'_>,
) -> Option<u64> {
    let mut windows = (inputs.offered_windows)(key);
    if windows.is_empty() {
        // No catalog names them: only windows this model has actually run with.
        windows = rows.iter().filter_map(|row| row.window).collect();
        windows.sort_unstable();
        windows.dedup();
    }
    let mut peaks: Vec<u64> = rows.iter().filter_map(|row| row.peak).collect();
    if windows.is_empty() || peaks.len() < MIN_PEAKS {
        return None;
    }
    peaks.sort_unstable();
    let p90 = peaks[(9 * peaks.len()).div_ceil(10) - 1];
    let newest = rows.iter().max_by_key(|row| row.at_ms)?;
    let overloads = rows.iter().filter(|row| row.class == Class::Overload).count() as u64;
    let overloaded = overloads * 100 >= OVERLOAD_LIMIT_PERCENT * rows.len() as u64;
    // Whole percents, as `context_overloaded` does, so a float cannot move the edge.
    let percent = u128::from((context_ceiling(newest.tier) * 100.0).round() as u64);
    let fits = |window: u64| u128::from(p90) * 100 <= u128::from(window) * percent;
    let current = current.or(newest.window);
    windows
        .into_iter()
        .filter(|&window| !overloaded || current.is_none_or(|current| window > current))
        .find(|&window| fits(window))
        .filter(|&window| Some(window) != current)
}

// --- advice -------------------------------------------------------------

fn confidence(n: u32, overlap: bool, recent_share: f64, current_n: u32) -> Confidence {
    if overlap || n < MEDIUM_N {
        Confidence::Low
    } else if n >= HIGH_N && recent_share >= 0.5 && current_n >= HIGH_CURRENT_N {
        Confidence::High
    } else {
        Confidence::Medium
    }
}

/// FNV-1a: stable across builds, which a hash kept in a setting must be.
fn fingerprint(parts: &[&str]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in parts.join("\u{1f}").bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn truncated(text: String) -> String {
    if text.chars().count() <= WHY_MAX_CHARS {
        return text;
    }
    let mut cut: String = text.chars().take(WHY_MAX_CHARS - 1).collect();
    cut.push('\u{2026}');
    cut
}

fn parse_effort(effort: &str) -> Option<ReasoningLevel> {
    serde_json::from_value(Value::String(effort.to_owned())).ok()
}

struct Advice<'a> {
    role: LaunchRole,
    scope: String,
    from_all_projects: bool,
    rows: &'a [&'a Row],
    effective: &'a Effective,
    inputs: &'a Inputs<'a>,
}

impl Advice<'_> {
    fn recommendation(self, state: RecommendationState) -> RoleRecommendation {
        RoleRecommendation { role: self.role, from_all_projects: self.from_all_projects, state }
    }

    /// Only the fields that differ from what the role launches with are kept.
    /// Nothing left, or a dismissed fingerprint, is `None`.
    fn suggest(
        self,
        key: Option<&ModelKey>,
        effort: Option<ReasoningLevel>,
        window: Option<u64>,
        confidence: Confidence,
        why: String,
        runner_ups: Vec<RunnerUp>,
    ) -> RoleRecommendation {
        let effective = self.effective;
        let model = key
            .filter(|key| effective.model.as_ref() != Some(*key))
            .map(|key| StandingRoleModel { harness: key.harness.clone(), model: Some(key.model.clone()) });
        let effort = effort.filter(|effort| effective.effort != Some(*effort));
        let window = window.filter(|window| effective.window != Some(*window));
        let identity = key.map(|key| format!("{}/{}", key.harness, key.model)).unwrap_or_default();
        let print = fingerprint(&[
            &self.scope,
            self.role.as_str(),
            &identity,
            &format!("{effort:?}"),
            &format!("{window:?}"),
            &format!("{confidence:?}"),
        ]);
        let unchanged = model.is_none() && effort.is_none() && window.is_none();
        let dismissed = effective.dismissed.as_deref() == Some(print.as_str());
        let state = if unchanged || dismissed {
            RecommendationState::None
        } else {
            RecommendationState::Suggested {
                model,
                effort,
                window,
                confidence,
                fingerprint: print,
                why: truncated(if self.from_all_projects { format!("From all projects: {why}") } else { why }),
                runner_ups,
            }
        };
        self.recommendation(state)
    }
}

fn advise(role: LaunchRole, of_role: &[&Row], inputs: &Inputs<'_>) -> RoleRecommendation {
    let effective = (inputs.effective)(role);
    if matches!(role, LaunchRole::Lead | LaunchRole::Manager | LaunchRole::Coordinator) {
        return advise_window_only(role, of_role, inputs, &effective);
    }
    let mut have = 0;
    if let Some(project) = inputs.project_id {
        let scoped: Vec<&Row> =
            of_role.iter().filter(|row| row.project.as_deref() == Some(project)).copied().collect();
        let evaluation = evaluate(role, &scoped, &effective);
        have = evaluation.have;
        if let Some(pick) = evaluation.pick {
            let advice = Advice {
                role,
                scope: format!("project:{project}"),
                from_all_projects: false,
                rows: &scoped,
                effective: &effective,
                inputs,
            };
            return finish(advice, pick);
        }
    }
    let evaluation = evaluate(role, of_role, &effective);
    match evaluation.pick {
        Some(pick) => {
            let advice = Advice {
                role,
                scope: "space".to_owned(),
                from_all_projects: true,
                rows: of_role,
                effective: &effective,
                inputs,
            };
            finish(advice, pick)
        }
        None => RoleRecommendation {
            role,
            from_all_projects: false,
            state: RecommendationState::Collecting { have: have.max(evaluation.have), need: MIN_N },
        },
    }
}

fn finish(advice: Advice<'_>, pick: Pick) -> RoleRecommendation {
    let model_rows: Vec<&Row> = advice.rows.iter().filter(|row| row.key == pick.key).copied().collect();
    let window = window_rule(&model_rows, &pick.key, advice.effective.window, advice.inputs);
    let confidence = confidence(pick.n, pick.overlap, pick.recent_share, pick.current_n);
    let mut why = if advice.role == LaunchRole::Reviewer {
        let family = if pick.cross_family { "" } else { "; no cross-family data" };
        format!(
            "{} reviews by {}: {:.1} high or medium findings per review{family}",
            pick.n, pick.key.model, pick.signal
        )
    } else {
        format!(
            "{} runs on {}: {:.0}% passed the gate without escalation (lower bound {:.0}%)",
            pick.n, pick.key.model, pick.signal, pick.lower
        )
    };
    if let Some(micros) = pick.cost_per_landed {
        why.push_str(&format!("; about ${:.2} per landed task", micros as f64 / 1e6));
    }
    if let Some(window) = window {
        why.push_str(&format!("; context peaks fit a {window} token window"));
    }
    let effort = pick.effort.as_deref().and_then(parse_effort);
    let key = pick.key.clone();
    advice.suggest(Some(&key), effort, window, confidence, why, pick.runners)
}

/// Lead, Manager and Coordinator get no model advice: only a window, from the
/// model each runs now (or, with no setting, the one with most runs).
fn advise_window_only(
    role: LaunchRole,
    of_role: &[&Row],
    inputs: &Inputs<'_>,
    effective: &Effective,
) -> RoleRecommendation {
    let mut counts: BTreeMap<&ModelKey, u32> = BTreeMap::new();
    for row in of_role {
        *counts.entry(&row.key).or_default() += 1;
    }
    let key = effective
        .model
        .clone()
        .or_else(|| counts.iter().max_by_key(|(key, n)| (**n, std::cmp::Reverse(**key))).map(|(key, _)| (*key).clone()));
    let model_rows: Vec<&Row> =
        key.as_ref().map_or_else(Vec::new, |key| of_role.iter().filter(|row| &row.key == key).copied().collect());
    let peaks = model_rows.iter().filter(|row| row.peak.is_some()).count() as u32;
    let advice = Advice {
        role,
        scope: "space".to_owned(),
        from_all_projects: true,
        rows: of_role,
        effective,
        inputs,
    };
    let Some(key) = key.filter(|_| peaks >= MIN_N) else {
        return RoleRecommendation {
            role,
            from_all_projects: false,
            state: RecommendationState::Collecting { have: peaks, need: MIN_N },
        };
    };
    let recent = model_rows.iter().map(|row| row.weight * f64::from(u8::from(row.recent))).sum::<f64>();
    let total: f64 = model_rows.iter().map(|row| row.weight).sum();
    let confidence = confidence(peaks, false, if total > 0.0 { recent / total } else { 0.0 }, peaks);
    let window = window_rule(&model_rows, &key, effective.window, inputs);
    let why = format!("{peaks} runs on {} with known context peaks", key.model);
    advice.suggest(None, None, window, confidence, why, Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: i64 = 1_000_000_000_000;

    fn run(id: usize, model: &str, attribution: &str) -> Value {
        json!({
            "record_id": format!("r{id}"), "launch_role": "worker", "harness": "claude-code",
            "model": model, "work_item_id": format!("w{id}"), "observed_at_ms": NOW,
            "scored_attribution": attribution, "tier": 2,
        })
    }

    fn runs(model: &str, count: usize, first: usize) -> Vec<Value> {
        (first..first + count).map(|i| run(i, model, "success")).collect()
    }

    fn advise_with(
        runs: Vec<Value>,
        effective: Effective,
        project: Option<&str>,
        project_of: &dyn Fn(&str) -> Option<String>,
        role: LaunchRole,
    ) -> RoleRecommendation {
        let stats = ModelStats { runs, ..ModelStats::default() };
        let inputs = Inputs {
            now_ms: NOW,
            project_id: project,
            project_of,
            effective: &|_| effective.clone(),
            offered_windows: &|_| Vec::new(),
        };
        recommend(&stats, &inputs, Some(&[role])).items.remove(0)
    }

    fn worker(runs: Vec<Value>) -> RoleRecommendation {
        advise_with(runs, Effective::default(), None, &|_| None, LaunchRole::Worker)
    }

    fn model_of(found: &RoleRecommendation) -> Option<String> {
        match &found.state {
            RecommendationState::Suggested { model, .. } => model.as_ref()?.model.clone(),
            _ => None,
        }
    }

    #[test]
    fn fewer_than_five_runs_is_collecting() {
        let found = worker(runs("a", 4, 0));
        assert_eq!(found.state, RecommendationState::Collecting { have: 4, need: MIN_N });
    }

    #[test]
    fn the_cheaper_model_within_the_margin_wins() {
        let mut all = Vec::new();
        for (i, (model, cost)) in [("dear", 10_000_000), ("cheap", 1_000_000)].into_iter().enumerate() {
            for mut r in runs(model, 10, i * 100) {
                r["estimated_cost_usd_micros"] = json!(cost);
                all.push(r);
            }
        }
        assert_eq!(model_of(&worker(all)).as_deref(), Some("cheap"));
    }

    #[test]
    fn escalation_guard_keeps_exactly_twenty_percent_and_drops_more() {
        let build = |escalated: usize| -> Vec<Value> {
            (0..10)
                .map(|i| {
                    let mut r = run(i, "a", "success");
                    if i < escalated {
                        r["scored_result"] = json!("parent_quality_escalation");
                    }
                    r
                })
                .collect()
        };
        assert_eq!(model_of(&worker(build(2))).as_deref(), Some("a"));
        assert!(matches!(worker(build(3)).state, RecommendationState::Collecting { .. }));
    }

    #[test]
    fn canary_pinned_excluded_and_duplicate_rows_do_not_count() {
        let mut all = runs("a", 3, 0);
        let mut canary = run(10, "a", "success");
        canary["canary"] = json!(true);
        let mut excluded = run(11, "a", "excluded");
        excluded["terminal_outcome"] = json!("infra");
        all.extend([canary, excluded, run(0, "a", "success"), run(1, "a", "success")]);
        assert_eq!(worker(all).state, RecommendationState::Collecting { have: 3, need: MIN_N });
    }

    #[test]
    fn a_suggestion_equal_to_the_setting_is_none_and_a_dismissed_one_is_hidden() {
        let set = Effective {
            model: Some(ModelKey::new("claude-code", "a")),
            ..Effective::default()
        };
        let same = advise_with(runs("a", 10, 0), set.clone(), None, &|_| None, LaunchRole::Worker);
        assert_eq!(same.state, RecommendationState::None);

        let fresh = worker(runs("a", 10, 0));
        let RecommendationState::Suggested { fingerprint, .. } = &fresh.state else {
            panic!("expected a suggestion, got {:?}", fresh.state);
        };
        let dismissed = Effective { dismissed: Some(fingerprint.clone()), ..Effective::default() };
        let hidden = advise_with(runs("a", 10, 0), dismissed, None, &|_| None, LaunchRole::Worker);
        assert_eq!(hidden.state, RecommendationState::None);
    }

    #[test]
    fn a_project_with_too_little_data_falls_through_to_the_space() {
        let of = |work_item: &str| (work_item == "w0" || work_item == "w1").then(|| "p".to_owned());
        let found = advise_with(runs("a", 10, 0), Effective::default(), Some("p"), &of, LaunchRole::Worker);
        assert!(found.from_all_projects);
        let RecommendationState::Suggested { why, .. } = &found.state else { panic!("{:?}", found.state) };
        assert!(why.starts_with("From all projects"), "{why}");

        let all_in_project = |_: &str| Some("p".to_owned());
        let own = advise_with(runs("a", 10, 0), Effective::default(), Some("p"), &all_in_project, LaunchRole::Worker);
        assert!(!own.from_all_projects);
    }

    #[test]
    fn why_is_capped_and_runner_ups_are_at_most_three() {
        let mut all = Vec::new();
        for (i, model) in ["m1", "m2", "m3", "m4", "m5"].into_iter().enumerate() {
            all.extend(runs(&format!("{model}{}", "x".repeat(300)), 8, i * 100));
        }
        let found = worker(all);
        let RecommendationState::Suggested { why, runner_ups, .. } = found.state else {
            panic!("expected a suggestion");
        };
        assert!(why.chars().count() <= WHY_MAX_CHARS && why.ends_with('\u{2026}'));
        assert!(runner_ups.len() <= RUNNER_UPS);
    }

    #[test]
    fn lead_gets_window_advice_only() {
        let all: Vec<Value> = (0..6)
            .map(|i| {
                let mut r = run(i, "a", "success");
                r["launch_role"] = json!("lead");
                r["peak_context_tokens"] = json!(1_000);
                r["context_window_tokens"] = json!(200_000);
                r
            })
            .collect();
        let set = Effective { window: Some(500_000), ..Effective::default() };
        let found = advise_with(all, set, None, &|_| None, LaunchRole::Lead);
        let RecommendationState::Suggested { model, effort, window, .. } = found.state else {
            panic!("expected a window suggestion");
        };
        assert_eq!((model, effort, window), (None, None, Some(200_000)));
    }

    #[test]
    fn fingerprint_is_stable() {
        assert_eq!(fingerprint(&["a", "b"]), fingerprint(&["a", "b"]));
        assert_ne!(fingerprint(&["a", "b"]), fingerprint(&["ab"]));
    }
}
