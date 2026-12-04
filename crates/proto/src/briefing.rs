//! Daily Briefing wire contract: per-briefing settings, task bindings, feed
//! records and assembled editions (design: `docs/plans/daily-briefing/p1-design.md`
//! §5). These are synced registry rows; this module defines their shapes,
//! row kinds and row keys. Nothing here reads or writes the registry.
//!
//! Wire conventions follow `work_outline.rs`:
//! - field names and enum values are camelCase; tagged enums use `kind`;
//! - every non-identity field decodes when absent (`#[serde(default)]`), so a
//!   row from an older or newer peer never fails to parse;
//! - enums are lenient: an unknown value decodes to a documented fallback
//!   (the variant marked `#[serde(other)]`, declared last);
//! - child lists and optional child rows are lenient per element: a
//!   malformed element is skipped (or decodes to `None`) instead of failing
//!   the whole row;
//! - timestamps are epoch milliseconds (`i64`); edition dates are
//!   `YYYY-MM-DD` local dates in the briefing's timezone.
//!
//! Identity fields (the parts of a row key) are required: a binding without
//! its task, or a feed without its task, briefing and date, is malformed.
//!
//! This module is reached as `mast_proto::briefing::…`, not re-exported at
//! the crate root, because the engine already has a `BriefingScope` trait
//! (the read path's visibility filter in `engine::briefing`).

use chrono::NaiveDate;
use serde::{Deserialize, Deserializer, Serialize};

use crate::{ScheduledRunState, ScheduledTaskOutput, TaskSchedule};

// ── Registry row kinds and keys ─────────────────────────────────────────────

/// Per-briefing settings. Row id: [`BriefingScope::key`].
pub const KIND_BRIEFING_SETTINGS: &str = "briefingSettings";
/// One per scheduled task. Row id: [`TaskRef::key`] (`deviceId/taskId`).
pub const KIND_BRIEFING_BINDING: &str = "briefingBinding";
/// One per task, edition day and briefing. Row id: [`BriefingFeed::row_key`].
pub const KIND_BRIEFING_FEED: &str = "briefingFeed";
/// One per briefing and edition day. Row id: [`BriefingEdition::row_key`].
pub const KIND_BRIEFING_EDITION: &str = "briefingEdition";
/// Every briefing row kind.
pub const BRIEFING_KINDS: &[&str] = &[
    KIND_BRIEFING_SETTINGS,
    KIND_BRIEFING_BINDING,
    KIND_BRIEFING_FEED,
    KIND_BRIEFING_EDITION,
];

/// Settings row id of the single Global briefing.
pub const GLOBAL_BRIEFING_KEY: &str = "global";
pub const SPACE_BRIEFING_KEY_PREFIX: &str = "space:";

/// Size caps (Decision D6).
pub mod limits {
    /// Sanitised body of one section digest, in bytes.
    pub const MAX_DIGEST_BODY_BYTES: usize = 4 * 1024;
    /// Sanitised body of the headline section's digest, in bytes.
    pub const MAX_HEADLINE_BODY_BYTES: usize = 32 * 1024;
    /// Serialized edition, in bytes; past it the oldest non-headline bodies
    /// are dropped first and their headlines kept.
    pub const MAX_EDITION_BYTES: usize = 64 * 1024;
    /// A digest's plain-text headline, in characters.
    pub const MAX_HEADLINE_CHARS: usize = 600;
    /// A digest's coverage or status line, in characters.
    pub const MAX_COVERAGE_CHARS: usize = 300;
    /// A run's failure detail, in characters.
    pub const MAX_RUN_DETAIL_CHARS: usize = 500;
    /// Parsed asks per digest.
    pub const MAX_ASKS: usize = 10;
    /// Links per digest.
    pub const MAX_LINKS: usize = 50;
    /// A parsed ask's title, in characters.
    pub const MAX_ASK_TEXT_CHARS: usize = 200;
    /// A parsed ask's detail, in characters.
    pub const MAX_ASK_DETAIL_CHARS: usize = 400;
    /// A link's text, in characters.
    pub const MAX_LINK_TEXT_CHARS: usize = 100;
    /// A link's URL, in characters; longer URLs are not linked.
    pub const MAX_URL_CHARS: usize = 2048;
    /// A digest's asks and links together, serialized, in bytes. Past it the
    /// last links go first, then ask details, then the last asks.
    pub const MAX_DIGEST_META_BYTES: usize = 4 * 1024;
    /// Runs listed per feed row; older runs are only counted (`runsOmitted`).
    pub const MAX_FEED_RUNS: usize = 96;
    /// The body after the header of a quiet run, in characters (§6.4).
    pub const MAX_QUIET_LINE_CHARS: usize = 200;
}

/// Decode `T`, falling back to its default when the value is absent or has a
/// shape this build does not know (a newer peer's enum value, for example).
fn or_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(T::deserialize(value).unwrap_or_default())
}

/// Decode a list, skipping elements this build cannot read. A value that is
/// not a list decodes to an empty list.
fn lenient_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::Array(items) => items.into_iter().filter_map(|v| T::deserialize(v).ok()).collect(),
        _ => Vec::new(),
    })
}

// ── Scope and identity ──────────────────────────────────────────────────────

/// Which briefing: the Global one, or one Space's.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum BriefingScope {
    Global,
    Space { home_device_id: String, space_id: String },
}

impl BriefingScope {
    /// `"global"` or `"space:<spaceId>"`. Space ids are globally unique, so
    /// the home device is not part of the key.
    pub fn key(&self) -> String {
        match self {
            Self::Global => GLOBAL_BRIEFING_KEY.to_string(),
            Self::Space { space_id, .. } => format!("{SPACE_BRIEFING_KEY_PREFIX}{space_id}"),
        }
    }

    /// The Space id of a key produced by [`Self::key`]; `None` for Global or
    /// anything else.
    pub fn space_id_from_key(key: &str) -> Option<&str> {
        key.strip_prefix(SPACE_BRIEFING_KEY_PREFIX).filter(|id| !id.is_empty())
    }
}

/// A scheduled task across devices: task ids are unique only per execution
/// device.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskRef {
    pub device_id: String,
    pub task_id: String,
}

impl TaskRef {
    pub fn new(device_id: impl Into<String>, task_id: impl Into<String>) -> Self {
        Self { device_id: device_id.into(), task_id: task_id.into() }
    }

    /// `deviceId/taskId`, the `briefingBinding` row id.
    pub fn key(&self) -> String {
        format!("{}/{}", self.device_id, self.task_id)
    }
}

/// A section reference inside an edition: the bound task it shows.
pub type SectionRef = TaskRef;

// ── Settings ────────────────────────────────────────────────────────────────

/// How long editions are kept.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Retention {
    Days7,
    Days90,
    Forever,
    /// The default; also what an unknown value decodes to.
    #[default]
    #[serde(other)]
    Days30,
}

impl Retention {
    /// Days kept; `None` for forever.
    pub fn days(self) -> Option<u32> {
        match self {
            Self::Days7 => Some(7),
            Self::Days30 => Some(30),
            Self::Days90 => Some(90),
            Self::Forever => None,
        }
    }
}

/// Which asks become Needs-you cards (§11).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AskCardMode {
    Off,
    AllAsks,
    /// The default; also what an unknown value decodes to.
    #[default]
    #[serde(other)]
    RequiredActionsOnly,
}

/// Synced row kind `briefingSettings`, id = [`BriefingScope::key`]. Any
/// device may write it; for a Space, only the home device acts on it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BriefingSettings {
    pub scope: BriefingScope,
    /// Space: default off (opt-in, D-79). Global: on once any binding exists
    /// (D8); the row's absence means "not configured yet".
    #[serde(default)]
    pub enabled: bool,
    /// IANA zone. `None`: the home device's zone (Space) or the viewing
    /// device's (Global).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// Local minutes after midnight. `None`: latest expected run before noon
    /// plus its grace (D9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_by_minutes: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headline_task_id: Option<TaskRef>,
    /// Space only.
    #[serde(default)]
    pub include_space_status: bool,
    /// Space only; default on.
    #[serde(default = "default_true")]
    pub include_in_global: bool,
    #[serde(default, deserialize_with = "or_default")]
    pub retention: Retention,
    #[serde(default, deserialize_with = "or_default")]
    pub needs_you_cards: AskCardMode,
    #[serde(default)]
    pub updated_at: i64,
}

fn default_true() -> bool {
    true
}

impl BriefingSettings {
    /// Defaults for a scope that has no row yet.
    pub fn new(scope: BriefingScope) -> Self {
        Self {
            scope,
            enabled: false,
            timezone: None,
            ready_by_minutes: None,
            headline_task_id: None,
            include_space_status: false,
            include_in_global: true,
            retention: Retention::default(),
            needs_you_cards: AskCardMode::default(),
            updated_at: 0,
        }
    }
}

// ── Binding ─────────────────────────────────────────────────────────────────

/// Which briefing a task feeds. Default `None` (D-82: never global
/// implicitly).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum BindingTarget {
    Global,
    Space { home_device_id: String, space_id: String },
    /// The default; also what an unknown target decodes to, so a newer
    /// peer's target never feeds the wrong briefing.
    #[default]
    #[serde(other)]
    None,
}

impl BindingTarget {
    /// The briefing this target feeds, if any.
    pub fn scope(&self) -> Option<BriefingScope> {
        match self {
            Self::None => None,
            Self::Global => Some(BriefingScope::Global),
            Self::Space { home_device_id, space_id } => Some(BriefingScope::Space {
                home_device_id: home_device_id.clone(),
                space_id: space_id.clone(),
            }),
        }
    }
}

/// Synced row kind `briefingBinding`, id = [`TaskRef::key`]. Written by the
/// task's execution device on save, pause and delete. Carries a schedule
/// summary so any device can compute expected runs (§7.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BriefingBinding {
    pub task: TaskRef,
    #[serde(default, deserialize_with = "or_default")]
    pub target: BindingTarget,
    #[serde(default)]
    pub task_name: String,
    /// The Space the task runs in, `None` for a Space-less task (and on rows
    /// written before the field existed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_space_id: Option<String>,
    /// `None` when absent or in a shape this build cannot read: the task then
    /// has no expected runs.
    #[serde(default, deserialize_with = "or_default", skip_serializing_if = "Option::is_none")]
    pub schedule: Option<TaskSchedule>,
    #[serde(default)]
    pub grace_minutes: u32,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub deleted: bool,
    #[serde(default, deserialize_with = "or_default")]
    pub output: ScheduledTaskOutput,
    /// Declared upstream tasks (display only, §9.4).
    #[serde(default, deserialize_with = "lenient_vec", skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<TaskRef>,
    /// Never fold into the Quiet line (D10).
    #[serde(default)]
    pub always_full: bool,
    /// When the task was created, epoch ms; occurrences before it are not
    /// expected. `None` on rows written before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_created_at: Option<i64>,
    #[serde(default)]
    pub task_revision: u64,
    #[serde(default)]
    pub updated_at: i64,
}

// ── Feed ────────────────────────────────────────────────────────────────────

/// A pinned artifact revision: a later edit never changes a past section.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactPin {
    pub artifact_id: String,
    #[serde(default)]
    pub revision: u32,
    #[serde(default)]
    pub device_id: String,
    /// The time the run belongs to: its occurrence, or when a manual run
    /// was started. Never the settle time, so a digest stays on its day.
    #[serde(default)]
    pub run_at: i64,
}

/// What a report's header says about it (§6.2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReportStatus {
    Complete,
    Partial,
    Blocked,
    /// No recognised header; shown as "reported". Also the unknown fallback.
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LinkKind {
    Pr,
    Issue,
    Ticket,
    Doc,
    /// In-app `mast-artifact:` link.
    Artifact,
    #[default]
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Link {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub url: String,
    #[serde(default, deserialize_with = "or_default")]
    pub kind: LinkKind,
}

/// An ask parsed from a `## Needs your call` style section (§6.5).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedAsk {
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Hash of the task identity and the normalised text.
    #[serde(default)]
    pub key: String,
}

/// A bounded digest of one published run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedDigest {
    #[serde(default)]
    pub artifact: ArtifactPin,
    #[serde(default, deserialize_with = "or_default")]
    pub status: ReportStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<String>,
    #[serde(default)]
    pub headline: String,
    #[serde(default, deserialize_with = "lenient_vec", skip_serializing_if = "Vec::is_empty")]
    pub asks: Vec<ParsedAsk>,
    #[serde(default, deserialize_with = "lenient_vec", skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<Link>,
    /// Sanitised markdown within the D6 caps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default)]
    pub body_truncated: bool,
    #[serde(default)]
    pub executing_device_id: String,
}

/// One run of a task on an edition day.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedRun {
    pub run_id: String,
    #[serde(default)]
    pub scheduled_for: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    /// `None` when absent or a state this build does not know.
    #[serde(default, deserialize_with = "or_default")]
    pub state: Option<ScheduledRunState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default)]
    pub manual: bool,
    #[serde(default)]
    pub quiet: bool,
    #[serde(default, deserialize_with = "or_default", skip_serializing_if = "Option::is_none")]
    pub artifact: Option<ArtifactPin>,
    /// Where the run's report came from.
    #[serde(default, deserialize_with = "or_default")]
    pub source: ReportSource,
}

/// Where a run's report came from. An unknown value from a newer peer
/// decodes to [`ReportSource::Stamped`] (the field uses `or_default`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReportSource {
    /// The run's published report, stamped as an artifact pin.
    #[default]
    Stamped,
    /// An Interactive run's last chat message, read without a pin.
    LastMessage,
}

/// Synced row kind `briefingFeed`. Written by the execution device after each
/// run settles, for the edition day of the run's scheduled occurrence in the
/// briefing's timezone.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BriefingFeed {
    pub task: TaskRef,
    pub briefing: BriefingScope,
    pub edition_date: NaiveDate,
    /// Oldest first, at most [`limits::MAX_FEED_RUNS`].
    #[serde(default, deserialize_with = "lenient_vec", skip_serializing_if = "Vec::is_empty")]
    pub runs: Vec<FeedRun>,
    /// Runs past the cap, counted but not listed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub runs_omitted: u32,
    #[serde(default, deserialize_with = "or_default", skip_serializing_if = "Option::is_none")]
    pub latest: Option<FeedDigest>,
    #[serde(default)]
    pub updated_at: i64,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl BriefingFeed {
    /// `deviceId/taskId/editionDate/briefingKey`.
    pub fn row_key(task: &TaskRef, edition_date: NaiveDate, briefing: &BriefingScope) -> String {
        format!("{}/{}/{}", task.key(), edition_date.format("%Y-%m-%d"), briefing.key())
    }
}

// ── Edition ─────────────────────────────────────────────────────────────────

/// A section's state for the day (§9.2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Outcome {
    Published,
    Partial,
    Blocked,
    Failed,
    Late,
    Missing,
    Skipped,
    Paused,
    ExecutingDeviceOffline,
    /// No occurrence today (one-time tasks on other days, cron not due).
    NotDue,
    /// A value from a newer peer.
    #[default]
    #[serde(other)]
    Unknown,
}

/// Where an ask comes from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum AskSource {
    RequiredAction {
        work_item_id: String,
        request_id: String,
        /// The briefing task whose run raised it; `None` for a Space status
        /// ask (and from peers that don't send it).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task: Option<TaskRef>,
    },
    Parsed { task: TaskRef },
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum AskState {
    Resolved {
        #[serde(default)]
        at: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
    },
    Dismissed {
        #[serde(default)]
        at: i64,
    },
    /// The default; also what an unknown state decodes to.
    #[default]
    #[serde(other)]
    Open,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditionAsk {
    /// Required Action dedupe key, or [`ParsedAsk::key`].
    pub key: String,
    #[serde(default, deserialize_with = "or_default")]
    pub source: AskSource,
    #[serde(default)]
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<String>,
    #[serde(default, deserialize_with = "or_default")]
    pub state: AskState,
    /// The Needs-you card id, when one was raised.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card: Option<String>,
}

/// One bound task in an edition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Section {
    pub task: TaskRef,
    #[serde(default)]
    pub task_name: String,
    #[serde(default)]
    pub executing_device_id: String,
    /// The run shown, epoch ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_at: Option<i64>,
    #[serde(default)]
    pub runs_today: u16,
    /// Expected occurrences today ("16 of 18 runs so far").
    #[serde(default)]
    pub runs_expected: u16,
    #[serde(default, deserialize_with = "or_default")]
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Pinned: the revision it shows never changes.
    #[serde(default, deserialize_with = "or_default", skip_serializing_if = "Option::is_none")]
    pub digest: Option<FeedDigest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dependency_note: Option<String>,
}

/// A paused or disabled bound task (the "Not running" footer).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotRunning {
    pub task: TaskRef,
    #[serde(default)]
    pub task_name: String,
}

/// The optional Space status section (§8.4).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceStatusSection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<ArtifactPin>,
    #[serde(default)]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub project_lines: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct EditionCounts {
    pub reported: u32,
    pub failed: u32,
    pub late: u32,
    pub missing: u32,
    pub partial: u32,
    pub asks_open: u32,
}

/// Synced row kind `briefingEdition` (Space briefings only; written by the
/// home device). The Global edition has the same shape but is assembled per
/// viewing device and never synced.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BriefingEdition {
    pub briefing: BriefingScope,
    pub edition_date: NaiveDate,
    #[serde(default)]
    pub timezone: String,
    #[serde(default)]
    pub assembled_at: i64,
    #[serde(default)]
    pub ready: bool,
    #[serde(default, deserialize_with = "or_default", skip_serializing_if = "Option::is_none")]
    pub headline: Option<SectionRef>,
    #[serde(default, deserialize_with = "lenient_vec", skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<Section>,
    /// Sections folded into the Quiet line.
    #[serde(default, deserialize_with = "lenient_vec", skip_serializing_if = "Vec::is_empty")]
    pub quiet: Vec<SectionRef>,
    #[serde(default, deserialize_with = "lenient_vec", skip_serializing_if = "Vec::is_empty")]
    pub not_running: Vec<NotRunning>,
    #[serde(default, deserialize_with = "or_default", skip_serializing_if = "Option::is_none")]
    pub space_status: Option<SpaceStatusSection>,
    #[serde(default, deserialize_with = "lenient_vec", skip_serializing_if = "Vec::is_empty")]
    pub asks: Vec<EditionAsk>,
    #[serde(default)]
    pub counts: EditionCounts,
    /// Global only (§9.6): one row per opted-in Space. Never set on a
    /// synced Space edition.
    #[serde(default, deserialize_with = "lenient_vec", skip_serializing_if = "Vec::is_empty")]
    pub spaces: Vec<GlobalSpaceRow>,
}

/// One Space's line in the Global edition (§9.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GlobalSpaceRow {
    pub space_id: String,
    #[serde(default)]
    pub space_name: String,
    #[serde(default)]
    pub home_device_id: String,
    #[serde(default)]
    pub home_device_name: String,
    /// The date of the edition the row was read from: the Global date, or
    /// an earlier one when the home device is offline.
    pub edition_date: NaiveDate,
    /// The headline section's headline, else "N of M reported".
    #[serde(default)]
    pub line: String,
    /// The keys of this Space's asks in the Global edition's `asks`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ask_keys: Vec<String>,
    #[serde(default)]
    pub counts: EditionCounts,
    /// The home device is offline: the row shows its last edition's line.
    #[serde(default)]
    pub home_offline: bool,
}

// ── Engine RPC (`Briefing`) ─────────────────────────────────────────────────

/// Requests of the `Briefing` RPC: read or change a briefing's settings, and
/// set or clear a task's binding. Nothing is ever bound implicitly (D-82):
/// a binding exists only after an explicit [`BriefingRequest::SetBinding`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum BriefingRequest {
    /// The settings of `briefing` ("global" or "space:<id>"); the defaults
    /// when no row is stored. Reply: [`BriefingSettingsReply`].
    Settings { briefing: String },
    /// Store `settings` (its scope names the row). Reply: [`BriefingSettingsReply`].
    SetSettings { settings: BriefingSettings },
    /// Bind a task on the answering device, or unbind it with
    /// [`BindingTarget::None`]. Must reach the task's execution device.
    /// Reply: the stored [`BriefingBinding`].
    SetBinding {
        task_id: String,
        #[serde(default)]
        target: BindingTarget,
        #[serde(default)]
        after: Vec<TaskRef>,
        #[serde(default)]
        always_full: bool,
    },
    /// Every binding row (any device), or those feeding `briefing`.
    /// Reply: [`BriefingBindingsReply`].
    Bindings {
        #[serde(default)]
        briefing: Option<String>,
    },
    /// One edition for the Briefing page: `briefing` is "global" (assembled
    /// on the answering device) or "space:<id>" (the stored row), `date` is
    /// today in the briefing's zone when absent. A read: it answers while
    /// briefing writes are off. Reply: [`BriefingEditionReply`].
    Edition {
        briefing: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        date: Option<NaiveDate>,
    },
}

/// Reply to [`BriefingRequest::Edition`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BriefingEditionReply {
    pub briefing: String,
    /// The day read (the requested one, or today in the briefing's zone).
    pub date: NaiveDate,
    /// `None` when nothing is stored for the day (a Space briefing).
    #[serde(default, deserialize_with = "or_default", skip_serializing_if = "Option::is_none")]
    pub edition: Option<BriefingEdition>,
    /// Each section's runs of the day, from the synced feeds.
    #[serde(default, deserialize_with = "lenient_vec", skip_serializing_if = "Vec::is_empty")]
    pub runs: Vec<SectionRuns>,
    /// Days with an edition within retention, newest first (day picker).
    #[serde(default, deserialize_with = "lenient_vec", skip_serializing_if = "Vec::is_empty")]
    pub dates: Vec<EditionDay>,
    /// Whether this device writes briefing rows (`briefing-v1` advertised).
    #[serde(default)]
    pub writes_enabled: bool,
}

/// One section's runs on the edition day (oldest first, at most
/// [`limits::MAX_FEED_RUNS`]) and the older runs the feed only counted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SectionRuns {
    pub task: TaskRef,
    #[serde(default, deserialize_with = "lenient_vec", skip_serializing_if = "Vec::is_empty")]
    pub runs: Vec<FeedRun>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub runs_omitted: u32,
    /// The scheduled times the omitted runs most likely had (epoch ms), from
    /// the binding's schedule; `None` when they cannot be known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted_from: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted_to: Option<i64>,
}

/// How a day in the picker went.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DayTone {
    Ok,
    Partial,
    Failed,
    #[default]
    #[serde(other)]
    Unknown,
}

/// One day in the day picker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditionDay {
    pub date: NaiveDate,
    #[serde(default, deserialize_with = "or_default")]
    pub tone: DayTone,
}

impl DayTone {
    /// The tone of an edition's counts.
    pub fn of(counts: &EditionCounts) -> Self {
        if counts.failed > 0 || counts.missing > 0 {
            Self::Failed
        } else if counts.partial > 0 || counts.late > 0 {
            Self::Partial
        } else {
            Self::Ok
        }
    }
}

/// Reply to [`BriefingRequest::Settings`] and [`BriefingRequest::SetSettings`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BriefingSettingsReply {
    pub settings: BriefingSettings,
    /// Whether a row is stored (false: `settings` are the defaults).
    #[serde(default)]
    pub stored: bool,
}

/// Reply to [`BriefingRequest::Bindings`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BriefingBindingsReply {
    #[serde(default)]
    pub bindings: Vec<BriefingBinding>,
}

impl BriefingEdition {
    /// `briefingKey/editionDate`.
    pub fn row_key(briefing: &BriefingScope, edition_date: NaiveDate) -> String {
        format!("{}/{}", briefing.key(), edition_date.format("%Y-%m-%d"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn space() -> BriefingScope {
        BriefingScope::Space { home_device_id: "dev-home".into(), space_id: "sp-1".into() }
    }

    fn date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 3).unwrap()
    }

    fn round_trip<T>(value: &T)
    where
        T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
    {
        let text = serde_json::to_string(value).unwrap();
        let back: T = serde_json::from_str(&text).unwrap();
        assert_eq!(&back, value, "{text}");
    }

    #[test]
    fn keys() {
        assert_eq!(BriefingScope::Global.key(), "global");
        assert_eq!(space().key(), "space:sp-1");
        assert_eq!(BriefingScope::space_id_from_key("space:sp-1"), Some("sp-1"));
        assert_eq!(BriefingScope::space_id_from_key("space:"), None);
        assert_eq!(BriefingScope::space_id_from_key("global"), None);
        let task = TaskRef::new("dev-a", "task-1");
        assert_eq!(task.key(), "dev-a/task-1");
        assert_eq!(
            BriefingFeed::row_key(&task, date(), &space()),
            "dev-a/task-1/2026-12-03/space:sp-1"
        );
        assert_eq!(BriefingEdition::row_key(&BriefingScope::Global, date()), "global/2026-12-03");
        assert_eq!(
            BRIEFING_KINDS,
            &["briefingSettings", "briefingBinding", "briefingFeed", "briefingEdition"]
        );
    }

    #[test]
    fn wire_names_are_camel_case() {
        let scope = serde_json::to_value(space()).unwrap();
        assert_eq!(scope, json!({"kind": "space", "homeDeviceId": "dev-home", "spaceId": "sp-1"}));
        assert_eq!(serde_json::to_value(BriefingScope::Global).unwrap(), json!({"kind": "global"}));
        assert_eq!(
            serde_json::to_value(Outcome::ExecutingDeviceOffline).unwrap(),
            json!("executingDeviceOffline")
        );
        assert_eq!(serde_json::to_value(Retention::Days30).unwrap(), json!("days30"));
        assert_eq!(
            serde_json::to_value(AskCardMode::RequiredActionsOnly).unwrap(),
            json!("requiredActionsOnly")
        );
        let ask = serde_json::to_value(AskState::Resolved { at: 5, by: Some("laptop".into()) }).unwrap();
        assert_eq!(ask, json!({"state": "resolved", "at": 5, "by": "laptop"}));
        let settings = serde_json::to_value(BriefingSettings::new(space())).unwrap();
        for field in ["readyByMinutes", "headlineTaskId", "timezone"] {
            assert!(settings.get(field).is_none(), "{field} skipped when None");
        }
        for field in ["includeSpaceStatus", "includeInGlobal", "needsYouCards", "updatedAt"] {
            assert!(settings.get(field).is_some(), "{field}");
        }
    }

    #[test]
    fn settings_decode_with_only_identity() {
        let settings: BriefingSettings =
            serde_json::from_value(json!({"scope": {"kind": "global"}})).unwrap();
        assert_eq!(settings, BriefingSettings::new(BriefingScope::Global));
        assert!(!settings.enabled);
        assert!(settings.include_in_global);
        assert_eq!(settings.retention, Retention::Days30);
        assert_eq!(settings.needs_you_cards, AskCardMode::RequiredActionsOnly);
    }

    #[test]
    fn unknown_enum_values_fall_back() {
        let settings: BriefingSettings = serde_json::from_value(json!({
            "scope": {"kind": "global"},
            "retention": "days365",
            "needsYouCards": {"weird": true},
        }))
        .unwrap();
        assert_eq!(settings.retention, Retention::Days30);
        assert_eq!(settings.needs_you_cards, AskCardMode::RequiredActionsOnly);

        let binding: BriefingBinding = serde_json::from_value(json!({
            "task": {"deviceId": "d", "taskId": "t"},
            "target": {"kind": "team", "teamId": "x"},
            "schedule": {"type": "rrule", "rule": "FREQ=DAILY"},
            "output": "streaming",
        }))
        .unwrap();
        assert_eq!(binding.target, BindingTarget::None);
        assert_eq!(binding.schedule, None);
        assert_eq!(binding.output, ScheduledTaskOutput::Interactive);

        let run: FeedRun =
            serde_json::from_value(json!({"runId": "r", "state": "teleported"})).unwrap();
        assert_eq!(run.state, None);
        let run: FeedRun =
            serde_json::from_value(json!({"runId": "r", "state": "completed"})).unwrap();
        assert_eq!(run.state, Some(ScheduledRunState::Completed));

        let section: Section = serde_json::from_value(json!({
            "task": {"deviceId": "d", "taskId": "t"},
            "outcome": "vanished",
        }))
        .unwrap();
        assert_eq!(section.outcome, Outcome::Unknown);

        let ask: EditionAsk = serde_json::from_value(json!({
            "key": "k",
            "source": {"kind": "email", "from": "x"},
            "state": {"state": "snoozed", "until": 9},
        }))
        .unwrap();
        assert_eq!(ask.source, AskSource::Unknown);
        assert_eq!(ask.state, AskState::Open);

        let digest: FeedDigest = serde_json::from_value(json!({
            "status": "exploded",
            "links": [{"url": "https://example.test/x", "kind": "video"}],
        }))
        .unwrap();
        assert_eq!(digest.status, ReportStatus::Unknown);
        assert_eq!(digest.links[0].kind, LinkKind::Other);
    }

    #[test]
    fn rows_decode_with_only_identity() {
        let binding: BriefingBinding =
            serde_json::from_value(json!({"task": {"deviceId": "d", "taskId": "t"}})).unwrap();
        assert_eq!(binding.target, BindingTarget::None);
        assert!(!binding.enabled && !binding.deleted && !binding.always_full);
        assert!(binding.after.is_empty());

        let feed: BriefingFeed = serde_json::from_value(json!({
            "task": {"deviceId": "d", "taskId": "t"},
            "briefing": {"kind": "global"},
            "editionDate": "2026-12-03",
        }))
        .unwrap();
        assert!(feed.runs.is_empty() && feed.latest.is_none());
        assert_eq!(feed.edition_date, date());

        let edition: BriefingEdition = serde_json::from_value(json!({
            "briefing": {"kind": "space", "homeDeviceId": "h", "spaceId": "s"},
            "editionDate": "2026-12-03",
        }))
        .unwrap();
        assert!(!edition.ready && edition.sections.is_empty());
        assert_eq!(edition.counts, EditionCounts::default());

        let counts: EditionCounts = serde_json::from_value(json!({"failed": 2})).unwrap();
        assert_eq!(counts.failed, 2);
        assert_eq!(counts.reported, 0);
    }

    #[test]
    fn malformed_children_are_skipped_per_element() {
        let feed: BriefingFeed = serde_json::from_value(json!({
            "task": {"deviceId": "d", "taskId": "t"},
            "briefing": {"kind": "global"},
            "editionDate": "2026-12-03",
            "runs": [
                {"runId": "ok-1", "source": "lastMessage"},
                {"scheduledFor": "not a number"},
                {"runId": "ok-2", "source": "fromTheFuture", "artifact": {"revision": "x"}},
            ],
            "latest": {"status": "complete", "asks": [{"text": "keep"}, {"text": 7}], "links": [17, {"url": "https://e.test"}]},
        }))
        .unwrap();
        let ids: Vec<&str> = feed.runs.iter().map(|r| r.run_id.as_str()).collect();
        assert_eq!(ids, ["ok-1", "ok-2"]);
        assert_eq!(feed.runs[0].source, ReportSource::LastMessage);
        assert_eq!(feed.runs[1].source, ReportSource::Stamped);
        assert!(feed.runs[1].artifact.is_none());
        let latest = feed.latest.unwrap();
        assert_eq!(latest.asks.len(), 1);
        assert_eq!(latest.links.len(), 1);

        // A malformed optional child is `None`, a non-list is empty.
        let feed: BriefingFeed = serde_json::from_value(json!({
            "task": {"deviceId": "d", "taskId": "t"},
            "briefing": {"kind": "global"},
            "editionDate": "2026-12-03",
            "runs": "nope",
            "latest": {"asks": 5, "status": []},
        }))
        .unwrap();
        assert!(feed.runs.is_empty());
        assert!(feed.latest.is_some_and(|d| d.asks.is_empty()));
        let feed: BriefingFeed = serde_json::from_value(json!({
            "task": {"deviceId": "d", "taskId": "t"},
            "briefing": {"kind": "global"},
            "editionDate": "2026-12-03",
            "latest": 3,
        }))
        .unwrap();
        assert!(feed.latest.is_none());

        let edition: BriefingEdition = serde_json::from_value(json!({
            "briefing": {"kind": "global"},
            "editionDate": "2026-12-03",
            "headline": {"deviceId": 1},
            "sections": [{"task": {"deviceId": "d", "taskId": "t"}, "digest": "bad"}, {"taskName": "no task"}],
            "quiet": [{"deviceId": "d", "taskId": "q"}, null],
            "notRunning": [{"task": {"deviceId": "d", "taskId": "p"}}, {}],
            "asks": [{}, 4],
            "spaceStatus": "bad",
        }))
        .unwrap();
        assert!(edition.headline.is_none() && edition.space_status.is_none());
        assert_eq!(edition.sections.len(), 1);
        assert!(edition.sections[0].digest.is_none());
        assert_eq!((edition.quiet.len(), edition.not_running.len()), (1, 1));
        assert!(edition.asks.is_empty());
        let binding: BriefingBinding = serde_json::from_value(json!({
            "task": {"deviceId": "d", "taskId": "t"},
            "after": [{"deviceId": "d", "taskId": "u"}, "x"],
        }))
        .unwrap();
        assert_eq!(binding.after.len(), 1);
    }

    #[test]
    fn identity_fields_are_required() {
        assert!(serde_json::from_value::<BriefingBinding>(json!({"taskName": "x"})).is_err());
        assert!(serde_json::from_value::<BriefingFeed>(json!({
            "task": {"deviceId": "d", "taskId": "t"},
            "briefing": {"kind": "global"},
        }))
        .is_err());
        assert!(serde_json::from_value::<BriefingSettings>(json!({"enabled": true})).is_err());
    }

    #[test]
    fn round_trips() {
        let task = TaskRef::new("dev-a", "task-1");
        let mut settings = BriefingSettings::new(space());
        settings.enabled = true;
        settings.timezone = Some("America/New_York".into());
        settings.ready_by_minutes = Some(6 * 60);
        settings.headline_task_id = Some(task.clone());
        settings.retention = Retention::Forever;
        settings.needs_you_cards = AskCardMode::AllAsks;
        settings.include_in_global = false;
        round_trip(&settings);

        let binding = BriefingBinding {
            task: task.clone(),
            target: BindingTarget::Space { home_device_id: "dev-home".into(), space_id: "sp-1".into() },
            task_name: "Placeholder feed".into(),
            task_space_id: Some("sp-1".into()),
            schedule: Some(TaskSchedule::Cron {
                expression: "45 5 * * 1-5".into(),
                timezone: "America/New_York".into(),
            }),
            grace_minutes: 30,
            enabled: true,
            deleted: false,
            output: ScheduledTaskOutput::Background,
            after: vec![TaskRef::new("dev-a", "task-0")],
            always_full: true,
            task_created_at: Some(1),
            task_revision: 8,
            updated_at: 99,
        };
        round_trip(&binding);
        assert_eq!(binding.target.scope(), Some(space()));
        assert_eq!(BindingTarget::Global.scope(), Some(BriefingScope::Global));
        assert_eq!(BindingTarget::None.scope(), None);
        let none = BriefingBinding { target: BindingTarget::None, schedule: Some(TaskSchedule::Once { at: 7 }), ..binding.clone() };
        round_trip(&none);

        let pin = ArtifactPin { artifact_id: "art-1".into(), revision: 3, device_id: "dev-a".into(), run_at: 10 };
        let digest = FeedDigest {
            artifact: pin.clone(),
            status: ReportStatus::Partial,
            coverage: Some("Partial coverage".into()),
            headline: "Headline".into(),
            asks: vec![ParsedAsk { text: "Pick one.".into(), detail: Some("More".into()), key: "k1".into() }],
            links: vec![Link { text: "PR".into(), url: "https://example.test/pull/1".into(), kind: LinkKind::Pr }],
            body: Some("body".into()),
            body_truncated: true,
            executing_device_id: "dev-a".into(),
        };
        round_trip(&digest);
        let feed = BriefingFeed {
            task: task.clone(),
            briefing: space(),
            edition_date: date(),
            runs: vec![FeedRun {
                run_id: "run-1".into(),
                scheduled_for: 5,
                finished_at: Some(6),
                state: Some(ScheduledRunState::Failed),
                detail: Some("boom".into()),
                manual: true,
                quiet: false,
                artifact: Some(pin),
                source: ReportSource::LastMessage,
            }],
            runs_omitted: 2,
            latest: Some(digest.clone()),
            updated_at: 7,
        };
        round_trip(&feed);

        let edition = BriefingEdition {
            briefing: space(),
            edition_date: date(),
            timezone: "America/New_York".into(),
            assembled_at: 11,
            ready: true,
            headline: Some(task.clone()),
            sections: vec![Section {
                task: task.clone(),
                task_name: "Placeholder feed".into(),
                executing_device_id: "dev-a".into(),
                run_at: Some(5),
                runs_today: 1,
                runs_expected: 1,
                outcome: Outcome::Partial,
                reason: None,
                digest: Some(digest),
                dependency_note: Some("ran before upstream".into()),
            }],
            quiet: vec![TaskRef::new("dev-b", "task-q")],
            not_running: vec![NotRunning { task: TaskRef::new("dev-b", "task-p"), task_name: "Paused".into() }],
            space_status: Some(SpaceStatusSection { artifact: None, summary: "ok".into(), project_lines: vec!["a".into()] }),
            asks: vec![
                EditionAsk {
                    key: "ra-1".into(),
                    source: AskSource::RequiredAction { work_item_id: "wi".into(), request_id: "rq".into(), task: None },
                    title: "Approve".into(),
                    detail: None,
                    actions: vec!["Approve".into()],
                    state: AskState::Resolved { at: 3, by: None },
                    card: Some("card-1".into()),
                },
                EditionAsk {
                    key: "k1".into(),
                    source: AskSource::Parsed { task },
                    title: "Pick one.".into(),
                    detail: None,
                    actions: vec![],
                    state: AskState::Dismissed { at: 4 },
                    card: None,
                },
            ],
            counts: EditionCounts { reported: 1, failed: 0, late: 0, missing: 0, partial: 1, asks_open: 0 },
            spaces: vec![],
        };
        round_trip(&edition);
        let global = BriefingEdition {
            briefing: BriefingScope::Global,
            spaces: vec![GlobalSpaceRow {
                space_id: "sp".into(),
                space_name: "Work".into(),
                home_device_id: "dev-a".into(),
                home_device_name: "Laptop".into(),
                edition_date: date(),
                line: "2 of 3 reported".into(),
                ask_keys: vec!["k1".into()],
                counts: EditionCounts { reported: 2, ..Default::default() },
                home_offline: true,
            }],
            ..edition
        };
        round_trip(&global);
        let wire = serde_json::to_value(&global).unwrap();
        assert_eq!(wire["spaces"][0]["homeOffline"], json!(true));
        // A malformed row is skipped, not fatal.
        let mut lenient = wire.clone();
        lenient["spaces"] = json!([{"spaceName": "no id"}, wire["spaces"][0].clone()]);
        let decoded: BriefingEdition = serde_json::from_value(lenient).unwrap();
        assert_eq!(decoded.spaces.len(), 1);
    }

    #[test]
    fn requests_decode() {
        let request: BriefingRequest = serde_json::from_value(json!({
            "action": "setBinding",
            "taskId": "t1",
            "target": {"kind": "space", "homeDeviceId": "dev-a", "spaceId": "sp"},
        }))
        .unwrap();
        assert_eq!(
            request,
            BriefingRequest::SetBinding {
                task_id: "t1".into(),
                target: BindingTarget::Space { home_device_id: "dev-a".into(), space_id: "sp".into() },
                after: vec![],
                always_full: false,
            }
        );
        let clear: BriefingRequest = serde_json::from_value(json!({"action": "setBinding", "taskId": "t1"})).unwrap();
        assert!(matches!(clear, BriefingRequest::SetBinding { target: BindingTarget::None, .. }));
        let settings: BriefingRequest = serde_json::from_value(json!({"action": "settings", "briefing": "global"})).unwrap();
        assert_eq!(settings, BriefingRequest::Settings { briefing: "global".into() });
        let set: BriefingRequest = serde_json::from_value(json!({
            "action": "setSettings",
            "settings": {"scope": {"kind": "space", "homeDeviceId": "dev-a", "spaceId": "sp"}, "enabled": true},
        }))
        .unwrap();
        assert!(matches!(set, BriefingRequest::SetSettings { settings } if settings.enabled && settings.include_in_global));
        let list: BriefingRequest = serde_json::from_value(json!({"action": "bindings"})).unwrap();
        assert_eq!(list, BriefingRequest::Bindings { briefing: None });
    }
}
