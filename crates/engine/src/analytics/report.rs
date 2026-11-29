//! Compare completed tasks using only verified local bundle files.
use super::{bundle, schema::*};
use anyhow::{Result, ensure};
use mast_proto::{TaskClass, TaskRole};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

#[derive(Debug, Serialize)]
pub struct ComparisonReport {
    pub input_instances: usize,
    pub cohorts: Vec<Cohort>,
    pub gaps: Vec<ReportGap>,
}

#[derive(Debug, Serialize)]
pub struct Cohort {
    pub version: String,
    pub class: TaskClass,
    pub role: TaskRole,
    pub completed_tasks: usize,
    pub metrics: BTreeMap<&'static str, Distribution>,
    pub quota: Vec<QuotaDistribution>,
}

#[derive(Debug, Serialize)]
pub struct Distribution {
    pub samples: Vec<u64>,
    /// Middle sample (or the two middle samples' arithmetic mean).
    pub median: f64,
}

#[derive(Debug, Serialize)]
pub struct QuotaDistribution {
    pub provider: String,
    pub unit: String,
    pub distribution: Distribution,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct ReportGap {
    pub instance_id: Option<String>,
    pub subject_id: Option<String>,
    pub task: Option<TaskKey>,
    pub version: Option<String>,
    pub kind: GapKind,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Identity {
    Verified(TaskKey),
    Local(String, String),
}

#[derive(Default)]
struct Task<'a> {
    tracker_done: bool,
    classes: Vec<&'a ClassEvidence>,
    known_completions: BTreeSet<&'a str>,
    usage_build_missing: bool,
    by_build: BTreeMap<&'a str, Vec<RoleSample<'a>>>,
}

struct RoleSample<'a> {
    role: TaskRole,
    classes: Vec<&'a ClassEvidence>,
    tokens: Option<u64>,
    outcomes: Vec<&'a OutcomeProjection>,
}

impl<'a> Task<'a> {
    fn role(&mut self, version: &'a str, role: TaskRole) -> &mut RoleSample<'a> {
        let roles = self.by_build.entry(version).or_default();
        if let Some(index) = roles.iter().position(|sample| sample.role == role) {
            return &mut roles[index];
        }
        roles.push(RoleSample {
            role,
            classes: Vec::new(),
            tokens: None,
            outcomes: Vec::new(),
        });
        roles.last_mut().unwrap()
    }
}

type Gaps = BTreeSet<ReportGap>;

/// Shared callable for the stats dispatcher. This function needs no Mast profile.
pub fn compare_bundles(dirs: &[PathBuf]) -> Result<ComparisonReport> {
    ensure!(!dirs.is_empty(), "supply at least one analytics bundle");
    let mut bundles = dirs
        .iter()
        .map(|dir| Ok((dir, bundle::read(dir)?)))
        .collect::<Result<Vec<_>>>()?;
    bundles.sort_by(|(left_dir, left), (right_dir, right)| {
        right
            .manifest
            .exported_at_ms
            .cmp(&left.manifest.exported_at_ms)
            .then_with(|| left_dir.cmp(right_dir))
    });
    compare(&bundles)
}

#[derive(Default)]
struct SeenRows<'a> {
    turns: BTreeSet<&'a str>,
    outcomes: BTreeSet<&'a str>,
}

fn compare(bundles: &[(&PathBuf, bundle::Bundle)]) -> Result<ComparisonReport> {
    let mut instances: BTreeMap<&str, SeenRows<'_>> = BTreeMap::new();
    let mut tasks: BTreeMap<Identity, Task<'_>> = BTreeMap::new();
    let mut gaps = Gaps::new();
    for (_, bundle) in bundles {
        let instance = bundle.manifest.instance_id.as_str();
        let seen = instances.entry(instance).or_default();
        collect(bundle, seen, &mut tasks, &mut gaps)?;
        // Keep every measurement of the selected turn in that export.
        seen.turns.extend(
            bundle
                .snapshot
                .turns
                .iter()
                .map(|turn| turn.turn_id.as_str()),
        );
    }

    let mut cohorts = BTreeMap::new();
    for (id, task) in tasks {
        let only_build = task.by_build.len() == 1 && !task.usage_build_missing;
        if task.tracker_done && task.by_build.is_empty() {
            task_gap(&mut gaps, &id, None, GapKind::MissingOutcome);
        }
        for (version, roles) in task.by_build {
            let completed = task.known_completions.contains(version);
            if !completed && !(only_build && task.tracker_done) {
                if roles.iter().all(|sample| sample.outcomes.is_empty()) {
                    task_gap(&mut gaps, &id, Some(version), GapKind::MissingOutcome);
                }
                continue;
            }
            for sample in roles {
                // A role-specific recorded class is stronger than an item's
                // generic class. Historical item classes can still supply
                // domain and complexity for independently evidenced roles.
                let evidence = if sample.classes.is_empty() {
                    &task.classes
                } else {
                    &sample.classes
                };
                let Some(mut class) = reconcile_class(evidence) else {
                    let kind = if evidence.is_empty() {
                        GapKind::MissingClass
                    } else {
                        GapKind::ConflictingClass
                    };
                    task_gap(&mut gaps, &id, Some(version), kind);
                    continue;
                };
                class.role = sample.role;
                let key = (version, serde_json::to_string(&class)?);
                cohorts
                    .entry(key)
                    .or_insert_with(|| CohortBuilder {
                        version: version.into(),
                        role: sample.role,
                        class,
                        completed_tasks: 0,
                        metrics: BTreeMap::new(),
                        quota: BTreeMap::new(),
                    })
                    .add(sample, &id, &mut gaps);
            }
        }
    }
    Ok(ComparisonReport {
        input_instances: instances.len(),
        cohorts: cohorts.into_values().map(CohortBuilder::finish).collect(),
        gaps: gaps.into_iter().collect(),
    })
}

fn collect<'a>(
    bundle: &'a bundle::Bundle,
    seen: &mut SeenRows<'a>,
    tasks: &mut BTreeMap<Identity, Task<'a>>,
    gaps: &mut Gaps,
) -> Result<()> {
    let instance = &bundle.manifest.instance_id;
    let snapshot = &bundle.snapshot;
    let items = snapshot
        .work_items
        .iter()
        .map(|i| (i.id.as_str(), i))
        .collect::<BTreeMap<_, _>>();
    let chats = snapshot
        .chats
        .iter()
        .map(|c| (c.id.as_str(), c))
        .collect::<BTreeMap<_, _>>();
    let mut evidence: BTreeMap<&str, BTreeSet<TaskKey>> = BTreeMap::new();
    let mut outcome_conflicts = BTreeSet::new();
    for item in &snapshot.work_items {
        if let Some(key) = item.evidence.key() {
            evidence.entry(&item.id).or_default().insert(key);
        }
    }
    for outcome in &snapshot.outcomes {
        let Some((item, key)) = outcome
            .item_id
            .as_deref()
            .and_then(|id| items.get(id))
            .zip(outcome.evidence.key())
        else {
            continue;
        };
        if compatible(&item.evidence, &key) {
            evidence.entry(&item.id).or_default().insert(key);
        } else {
            outcome_conflicts.insert(outcome.observation_id.as_str());
        }
    }
    let mut key_counts = BTreeMap::new();
    for keys in evidence.values() {
        for key in keys {
            *key_counts.entry(key.clone()).or_insert(0usize) += 1;
        }
    }
    let mut identities = BTreeMap::new();
    let mut ambiguous_items = BTreeSet::new();
    for item in &snapshot.work_items {
        let keys = evidence.get(item.id.as_str());
        let id = match keys {
            Some(keys) if keys.len() == 1 && key_counts[keys.first().unwrap()] == 1 => {
                Identity::Verified(keys.first().unwrap().clone())
            }
            _ => {
                // Projects and unrelated administrative items are exported,
                // but absent task keys are relevant when a task code is known.
                if keys.is_some() {
                    ambiguous_items.insert(item.id.as_str());
                    local_gap(gaps, instance, Some(&item.id), GapKind::ConflictingTaskKey);
                } else if item.evidence.w_task.is_some() {
                    local_gap(gaps, instance, Some(&item.id), GapKind::MissingTaskKey);
                }
                Identity::Local(instance.clone(), item.id.clone())
            }
        };
        let task = tasks.entry(id.clone()).or_default();
        task.tracker_done |= item.status == ItemStatus::Done;
        task.classes.extend(item.class.as_ref());
        identities.insert(item.id.as_str(), id);
    }
    for gap in &snapshot.gaps {
        local_gap(gaps, instance, gap.subject_id.as_deref(), gap.kind);
    }
    for turn in &snapshot.turns {
        if seen.turns.contains(turn.turn_id.as_str()) {
            continue;
        }
        check_revision(gaps, instance, &turn.turn_id, &turn.build);
        let chat = chats.get(turn.chat_id.as_str());
        if chat.is_none() {
            local_gap(gaps, instance, Some(&turn.chat_id), GapKind::MissingChat);
        }
        let item_id = turn
            .item_id
            .as_deref()
            .or_else(|| chat.and_then(|c| c.item_id.as_deref()));
        let Some(id) = item_id.and_then(|id| identities.get(id)) else {
            local_gap(
                gaps,
                instance,
                item_id.or(Some(&turn.turn_id)),
                GapKind::MissingWorkItem,
            );
            continue;
        };
        let task = tasks.get_mut(id).expect("local item inserted above");
        let Some(version) = known(&turn.build.version) else {
            task.usage_build_missing = true;
            local_gap(gaps, instance, Some(&turn.turn_id), GapKind::MissingBuild);
            continue;
        };
        task.by_build.entry(version).or_default();
        let Some(role) = chat.and_then(|c| c.role) else {
            local_gap(gaps, instance, Some(&turn.chat_id), GapKind::MissingRole);
            continue;
        };
        let sample = task.role(version, role);
        let previous = sample.tokens.unwrap_or(0);
        sample.tokens = Some(
            previous
                .checked_add(turn.input)
                .and_then(|n| n.checked_add(turn.output))
                .ok_or_else(|| anyhow::anyhow!("token count overflow"))?,
        );
    }
    for outcome in &snapshot.outcomes {
        if !seen.outcomes.insert(outcome.observation_id.as_str()) {
            continue;
        }
        let subject = Some(outcome.observation_id.as_str());
        check_revision(gaps, instance, &outcome.observation_id, &outcome.build);
        if outcome_conflicts.contains(outcome.observation_id.as_str())
            || outcome
                .item_id
                .as_deref()
                .is_some_and(|id| ambiguous_items.contains(id))
        {
            local_gap(gaps, instance, subject, GapKind::ConflictingTaskKey);
            continue;
        }
        let id = if let Some(item_id) = &outcome.item_id {
            match identities.get(item_id.as_str()) {
                Some(id) => id.clone(),
                None => {
                    local_gap(gaps, instance, subject, GapKind::MissingWorkItem);
                    continue;
                }
            }
        } else if let Some(key) = outcome.evidence.key() {
            if key_counts.get(&key).is_some_and(|count| *count > 1) {
                local_gap(gaps, instance, subject, GapKind::ConflictingTaskKey);
                continue;
            }
            Identity::Verified(key)
        } else {
            local_gap(gaps, instance, subject, GapKind::MissingTaskKey);
            continue;
        };
        let Some(version) = known(&outcome.build.version) else {
            local_gap(gaps, instance, subject, GapKind::MissingBuild);
            continue;
        };
        let task = tasks.entry(id).or_default();
        task.by_build.entry(version).or_default();
        if outcome.landed == Some(true) || outcome.accepted == Some(true) {
            task.known_completions.insert(version);
        }
        let Some(role) = outcome
            .role
            .or_else(|| outcome.class.as_ref().map(|c| c.class.role))
        else {
            local_gap(gaps, instance, subject, GapKind::MissingRole);
            continue;
        };
        let sample = task.role(version, role);
        sample.classes.extend(outcome.class.as_ref());
        sample.outcomes.push(outcome);
    }
    Ok(())
}

fn compatible(facts: &TaskEvidence, key: &TaskKey) -> bool {
    facts
        .w_task
        .as_deref()
        .is_none_or(|code| code == key.w_task)
        && facts
            .branch
            .as_deref()
            .is_none_or(|branch| branch == key.branch)
        && facts
            .landing_sha
            .as_deref()
            .is_none_or(|sha| sha.eq_ignore_ascii_case(&key.landing_sha))
}

fn reconcile_class(evidence: &[&ClassEvidence]) -> Option<TaskClass> {
    let recorded = evidence
        .iter()
        .any(|class| class.source == ClassSource::Recorded);
    let mut classes = evidence
        .iter()
        .filter(|class| !recorded || class.source == ClassSource::Recorded);
    let class = &classes.next()?.class;
    classes
        .all(|other| {
            other.class.domain == class.domain && other.class.complexity == class.complexity
        })
        .then(|| class.clone())
}

fn known(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("unknown"))
}

fn check_revision(gaps: &mut Gaps, instance: &str, subject: &str, build: &Build) {
    if known(&build.revision).is_none() {
        local_gap(gaps, instance, Some(subject), GapKind::MissingRevision);
    }
}

fn local_gap(gaps: &mut Gaps, instance: &str, subject: Option<&str>, kind: GapKind) {
    gaps.insert(ReportGap {
        instance_id: Some(instance.into()),
        subject_id: subject.map(str::to_owned),
        task: None,
        version: None,
        kind,
    });
}

fn task_gap(gaps: &mut Gaps, id: &Identity, version: Option<&str>, kind: GapKind) {
    let (instance_id, subject_id, task) = match id {
        Identity::Verified(key) => (None, None, Some(key.clone())),
        Identity::Local(instance, item) => (Some(instance.clone()), Some(item.clone()), None),
    };
    gaps.insert(ReportGap {
        instance_id,
        subject_id,
        task,
        version: version.map(str::to_owned),
        kind,
    });
}

struct CohortBuilder {
    version: String,
    class: TaskClass,
    role: TaskRole,
    completed_tasks: usize,
    metrics: BTreeMap<&'static str, Vec<u64>>,
    quota: BTreeMap<(String, String), Vec<u64>>,
}

impl CohortBuilder {
    fn add(&mut self, sample: RoleSample<'_>, id: &Identity, gaps: &mut Gaps) {
        self.completed_tasks += 1;
        let version = Some(self.version.as_str());
        if let Some(tokens) = sample.tokens {
            self.metrics
                .entry("input_output_tokens")
                .or_default()
                .push(tokens);
        } else {
            task_gap(gaps, id, version, GapKind::MissingUsage);
        }
        if sample.outcomes.is_empty() {
            task_gap(gaps, id, version, GapKind::MissingOutcome);
        }
        for (name, gap, select) in METRICS {
            let values = sample.outcomes.iter().filter_map(|outcome| select(outcome));
            match consensus(values) {
                Ok(Some(value)) => self.metrics.entry(name).or_default().push(value),
                Ok(None) => task_gap(gaps, id, version, gap),
                Err(()) => task_gap(gaps, id, version, GapKind::ConflictingOutcome),
            }
        }
        let quota = sample.outcomes.iter().filter_map(|outcome| {
            Some(
                outcome
                    .quota
                    .as_ref()?
                    .iter()
                    .map(|q| ((&q.provider, &q.unit), q.amount))
                    .collect::<BTreeMap<_, _>>(),
            )
        });
        match consensus(quota) {
            Ok(Some(quota)) => {
                for ((provider, unit), amount) in quota {
                    self.quota
                        .entry((provider.clone(), unit.clone()))
                        .or_default()
                        .push(amount);
                }
            }
            Ok(None) => task_gap(gaps, id, version, GapKind::MissingQuota),
            Err(()) => task_gap(gaps, id, version, GapKind::ConflictingOutcome),
        }
    }

    fn finish(self) -> Cohort {
        Cohort {
            version: self.version,
            class: self.class,
            role: self.role,
            completed_tasks: self.completed_tasks,
            metrics: self
                .metrics
                .into_iter()
                .map(|(name, values)| (name, distribution(values)))
                .collect(),
            quota: self
                .quota
                .into_iter()
                .map(|((provider, unit), values)| QuotaDistribution {
                    provider,
                    unit,
                    distribution: distribution(values),
                })
                .collect(),
        }
    }
}

type Metric = (&'static str, GapKind, fn(&OutcomeProjection) -> Option<u64>);
const METRICS: [Metric; 8] = [
    ("accepted", GapKind::MissingAccepted, |o| {
        o.accepted.map(u64::from)
    }),
    ("landed", GapKind::MissingLanded, |o| {
        o.landed.map(u64::from)
    }),
    ("review_rounds", GapKind::MissingReviewRounds, |o| {
        o.review_rounds
    }),
    ("reopens", GapKind::MissingReopens, |o| o.reopens),
    ("repair_rounds", GapKind::MissingRepairRounds, |o| {
        o.repair_rounds
    }),
    (
        "integrated_green_ms",
        GapKind::MissingIntegratedGreen,
        |o| o.integrated_green_ms,
    ),
    (
        "stronger_model_escalations",
        GapKind::MissingEscalations,
        |o| o.stronger_model_escalations,
    ),
    ("cost_usd_micros", GapKind::MissingPricing, |o| {
        o.cost_usd_micros
    }),
];

fn consensus<T: PartialEq>(mut values: impl Iterator<Item = T>) -> Result<Option<T>, ()> {
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.all(|value| value == first) {
        Ok(Some(first))
    } else {
        Err(())
    }
}

fn distribution(mut samples: Vec<u64>) -> Distribution {
    samples.sort_unstable();
    let right = samples.len() / 2;
    let left = (samples.len() - 1) / 2;
    let median = samples[left] as f64 / 2.0 + samples[right] as f64 / 2.0;
    Distribution { samples, median }
}
