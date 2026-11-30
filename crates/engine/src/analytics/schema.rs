//! The allowlisted v1 exchange format. Storage records must be projected into these types.
use mast_proto::{TaskClass, TaskRole};
use serde::{Deserialize, Serialize};

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema_version: u32,
    pub instance_id: String,
    pub exported_at_ms: i64,
    pub exporter_build: Build,
    pub counts: Counts,
    pub source: SnapshotSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotSource {
    LocalReadSnapshot,
    HistoricalSnapshot,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Build {
    pub version: Option<String>,
    pub revision: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Counts {
    pub work_items: usize,
    pub chats: usize,
    pub measurements: usize,
    pub outcomes: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub work_items: Vec<WorkItem>,
    pub chats: Vec<Chat>,
    pub turns: Vec<TurnMeasurement>,
    pub outcomes: Vec<OutcomeProjection>,
    pub gaps: Vec<Gap>,
}

impl Snapshot {
    pub fn counts(&self) -> Counts {
        Counts {
            work_items: self.work_items.len(),
            chats: self.chats.len(),
            measurements: self.turns.len(),
            outcomes: self.outcomes.len(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskEvidence {
    pub w_task: Option<String>,
    pub branch: Option<String>,
    pub landing_sha: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct TaskKey {
    pub w_task: String,
    pub branch: String,
    pub landing_sha: String,
}

impl TaskEvidence {
    pub fn key(&self) -> Option<TaskKey> {
        let w_task = self.w_task.as_deref()?;
        let branch = self.branch.as_deref()?;
        let sha = self.landing_sha.as_deref()?;
        let (wave, task) = w_task.strip_prefix('W')?.split_once("-T")?;
        let number = task.trim_end_matches(|c: char| c.is_ascii_lowercase());
        if wave.is_empty()
            || !wave.bytes().all(|c| c.is_ascii_digit())
            || number.is_empty()
            || !number.bytes().all(|c| c.is_ascii_digit())
            || branch.is_empty()
            || !matches!(sha.len(), 40 | 64)
            || !sha.bytes().all(|c| c.is_ascii_hexdigit())
        {
            return None;
        }
        Some(TaskKey {
            w_task: w_task.into(),
            branch: branch.into(),
            landing_sha: sha.to_ascii_lowercase(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkItem {
    pub id: String,
    pub parent_id: Option<String>,
    pub title: String,
    pub status: ItemStatus,
    pub evidence: TaskEvidence,
    pub class: Option<ClassEvidence>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    Active,
    Pending,
    Done,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClassEvidence {
    pub class: TaskClass,
    pub source: ClassSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClassSource {
    Recorded,
    HistoricalEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Chat {
    pub id: String,
    pub item_id: Option<String>,
    pub role: Option<TaskRole>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub context_window: Option<u64>,
    pub parent_id: Option<String>,
    pub successor_id: Option<String>,
}

/// One measurement retained by Mast's live billing FILTER. Cache counts are subsets of input.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnMeasurement {
    pub turn_id: String,
    pub chat_id: String,
    /// Attribution recorded at the turn. The current chat assignment is a fallback.
    pub item_id: Option<String>,
    pub at_ms: i64,
    pub harness: Option<String>,
    pub model: String,
    pub measurement_role: String,
    pub scope: String,
    pub input: u64,
    pub output: u64,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    pub reasoning: Option<u64>,
    pub build: Build,
}

/// A task/role/build outcome projected from the ledger or supported by historical evidence.
/// Metrics are totals for this observation, with `None` meaning unavailable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutcomeProjection {
    pub observation_id: String,
    pub item_id: Option<String>,
    pub evidence: TaskEvidence,
    pub class: Option<ClassEvidence>,
    pub role: Option<TaskRole>,
    pub build: Build,
    pub source: OutcomeSource,
    pub accepted: Option<bool>,
    pub landed: Option<bool>,
    pub review_rounds: Option<u64>,
    pub reopens: Option<u64>,
    pub repair_rounds: Option<u64>,
    pub integrated_green_ms: Option<u64>,
    pub stronger_model_escalations: Option<u64>,
    pub quota: Option<Vec<Quota>>,
    pub cost_usd_micros: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeSource {
    Ledger,
    ReleaseHistory,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Quota {
    pub provider: String,
    pub unit: String,
    pub amount: u64,
}

/// Structured evidence gaps contain no free-form notes or source paths.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Gap {
    pub kind: GapKind,
    pub subject_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GapKind {
    MissingWorkItem,
    MissingChat,
    MissingTaskKey,
    ConflictingTaskKey,
    MissingClass,
    ConflictingClass,
    MissingRole,
    MissingBuild,
    MissingRevision,
    MissingOutcome,
    OutcomeProjectionUnavailable,
    ConflictingOutcome,
    MissingUsage,
    MissingPricing,
    MissingQuota,
    MissingReviewRounds,
    MissingReopens,
    MissingRepairRounds,
    MissingIntegratedGreen,
    MissingEscalations,
    MissingAccepted,
    MissingLanded,
    IncompleteSourceInventory,
}
