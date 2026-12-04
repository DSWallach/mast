//! Daily Briefing sync (design §8): the execution-device writer
//! (`briefingBinding`, `briefingFeed`), the home-device assembler
//! (`briefingEdition`), the on-demand Global edition and the retention sweep.
//!
//! One background pass does all of it, on a timer and whenever the scheduler
//! records a run or a task changes. Every write compares with the stored row
//! first (ignoring the `updatedAt`/`assembledAt` stamps), so an idle pass
//! writes nothing.
//!
//! Nothing is written for a task until it has a binding row. The binding is
//! created by [`set_binding`] (the P3 task editor); the pass only keeps an
//! existing binding's schedule summary current. Feeds are written only for
//! bindings whose briefing is Global or an enabled Space briefing, and only
//! the Space's home device assembles its edition. The Global edition is
//! assembled where it is read and never synced.
//!
//! Every row goes through `put_briefing_row`, which splits large payloads
//! into parts so that no op passes the edge's size cap.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{Duration, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use mast_doc::registry::briefing_rows::{MAX_PARTS, parts_needed};
use mast_proto::briefing::{
    ArtifactPin, AskSource, AskState, BindingTarget, BriefingBinding, BriefingEdition, BriefingFeed,
    BriefingScope, BriefingSettings, EditionAsk, EditionCounts, FeedDigest, FeedRun, KIND_BRIEFING_BINDING,
    KIND_BRIEFING_EDITION, KIND_BRIEFING_FEED, KIND_BRIEFING_SETTINGS, NotRunning, Outcome, ReportSource,
    Section, TaskRef, limits,
};
use mast_proto::{
    ScheduledRun, ScheduledRunResults, ScheduledRunState, ScheduledTask, ScheduledTaskOutput,
    UserActionRequestView,
};
use serde_json::Value;

use crate::briefing_feed::{self, ParsedReport, ReportContext};
use crate::briefing_outcome::{self, OutcomeInput};
use crate::briefing_rollup;
use crate::workspace_host::WorkspaceHost;

const HOUR_MS: i64 = 3_600_000;
/// How often the pass runs without a nudge.
const TICK: std::time::Duration = std::time::Duration::from_secs(30);
/// How often the retention sweep runs.
const RETENTION_EVERY_MS: i64 = HOUR_MS;
/// Default ready-by cut-off: occurrences before local noon (D9).
const READY_BY_CUTOFF_MINUTES: u32 = 12 * 60;
/// Index field names on briefing rows.
const IX_DEVICE: &str = "device";
const IX_BRIEFING: &str = mast_doc::registry::briefing_rows::INDEX_BRIEFING;
const IX_DATE: &str = "date";
/// Index value of a binding with no target.
const NO_BRIEFING: &str = "none";

// ── Sources ─────────────────────────────────────────────────────────────────

/// What the pass reads besides the registry. The live pass reads the
/// scheduler and the artifact store; tests pass fakes.
pub struct Sources<'a> {
    /// This device's scheduled tasks, deleted ones included.
    pub tasks: Vec<ScheduledTask>,
    /// Every run of one task that belongs to `[from, to)` (a manual run by
    /// when it was started, any other by its occurrence), unpaginated.
    pub runs: &'a dyn Fn(&str, i64, i64) -> Vec<ScheduledRun>,
    /// The text of a published revision, `None` when it is not on this
    /// device any more.
    pub report: &'a dyn Fn(&str, u32) -> Option<String>,
    /// An Interactive run chat's last assistant message.
    pub last_message: &'a dyn Fn(&str) -> Option<String>,
    /// Every Required Action on this device's view of the registry.
    pub required_actions: Vec<UserActionRequestView>,
}

/// State kept between passes.
#[derive(Default)]
pub struct PassState {
    /// Parsed reports by (artifact, revision, headline, always_full,
    /// open Required Action titles).
    parsed: HashMap<(String, u32, bool, bool, Vec<String>), ParsedReport>,
    /// Settled Interactive runs' last messages by run id; a settled run's
    /// chat does not change.
    messages: HashMap<String, String>,
    /// Parsed Space status records by (artifact, revision).
    space_status: HashMap<(String, u32), Option<mast_proto::SpaceStatus>>,
    last_retention: i64,
}

impl PassState {
    fn parse(&mut self, key: (String, u32, bool, bool, Vec<String>), body: impl FnOnce() -> Option<String>, ctx: &ReportContext<'_>) -> Option<ParsedReport> {
        if let Some(hit) = self.parsed.get(&key) {
            return Some(hit.clone());
        }
        let parsed = briefing_feed::parse_report(&body()?, ctx);
        if self.parsed.len() > 2_000 {
            self.parsed.clear();
        }
        self.parsed.insert(key, parsed.clone());
        Some(parsed)
    }

    /// A settled run's last message, read once. A miss is not kept, so a
    /// chat that could not be opened is tried again next pass.
    fn last_message(&mut self, run_id: &str, read: impl FnOnce() -> Option<String>) -> Option<String> {
        if let Some(hit) = self.messages.get(run_id) {
            return Some(hit.clone());
        }
        let text = read()?;
        if self.messages.len() > 2_000 {
            self.messages.clear();
        }
        self.messages.insert(run_id.to_owned(), text.clone());
        Some(text)
    }
}

/// What one pass wrote.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PassReport {
    pub bindings: usize,
    pub feeds: usize,
    pub editions: usize,
    pub deleted: usize,
    pub failed: usize,
}

// ── Time helpers ────────────────────────────────────────────────────────────

/// This device's IANA zone, UTC when it cannot be read.
pub fn local_tz() -> Tz {
    iana_time_zone::get_timezone().ok().and_then(|name| name.parse().ok()).unwrap_or(Tz::UTC)
}

fn parse_tz(name: Option<&str>) -> Option<Tz> {
    name.and_then(|n| n.parse().ok())
}

/// The local date of `ms` in `tz`.
pub fn date_in(ms: i64, tz: Tz) -> NaiveDate {
    Utc.timestamp_millis_opt(ms)
        .single()
        .unwrap_or_else(Utc::now)
        .with_timezone(&tz)
        .date_naive()
}

/// `minutes` after local midnight on `date`; a local time that does not exist
/// moves to the first one that does.
fn local_at(date: NaiveDate, minutes: u32, tz: Tz) -> i64 {
    let base = date.and_hms_opt(0, 0, 0).expect("midnight") + Duration::minutes(i64::from(minutes));
    let mut local = base;
    for _ in 0..(24 * 60) {
        if let Some(at) = tz.from_local_datetime(&local).earliest() {
            return at.with_timezone(&Utc).timestamp_millis();
        }
        local += Duration::minutes(1);
    }
    Utc.from_utc_datetime(&base).timestamp_millis()
}

fn date_key(date: NaiveDate) -> String {
    date.format("%Y-%m-%d").to_string()
}

fn index(pairs: &[(&str, &str)]) -> BTreeMap<String, Value> {
    pairs.iter().map(|(k, v)| ((*k).to_owned(), Value::String((*v).to_owned()))).collect()
}

fn field_is(fields: &BTreeMap<String, Value>, key: &str, value: &str) -> bool {
    fields.get(key).and_then(Value::as_str) == Some(value)
}

fn field_date(fields: &BTreeMap<String, Value>) -> Option<NaiveDate> {
    fields.get(IX_DATE).and_then(Value::as_str).and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
}

/// The time a run belongs to (§12): its occurrence, or when it was started
/// for a manual run.
fn run_time(run: &ScheduledRun) -> i64 {
    if run.manual { run.created_at } else { run.scheduled_for }
}

// ── Bindings ────────────────────────────────────────────────────────────────

/// The binding of `task`, keeping the user's choices from `choices`.
pub fn binding_for(task: &ScheduledTask, choices: &BriefingBinding) -> BriefingBinding {
    BriefingBinding {
        task: TaskRef::new(task.device_id.clone(), task.id.clone()),
        target: choices.target.clone(),
        task_name: task.draft.name.clone(),
        task_space_id: task.draft.space_id.clone(),
        schedule: Some(task.draft.schedule.clone()),
        grace_minutes: task.draft.grace_minutes,
        enabled: task.draft.enabled && !task.deleted,
        deleted: task.deleted,
        output: task.draft.output,
        after: choices.after.clone(),
        always_full: choices.always_full,
        task_created_at: Some(task.created_at),
        task_revision: task.revision,
        updated_at: choices.updated_at,
    }
}

fn binding_index(binding: &BriefingBinding) -> BTreeMap<String, Value> {
    let briefing = binding.target.scope().map_or_else(|| NO_BRIEFING.to_owned(), |s| s.key());
    index(&[(IX_DEVICE, binding.task.device_id.as_str()), (IX_BRIEFING, briefing.as_str())])
}

/// Write `binding` when it differs from the stored row (ignoring
/// `updated_at`). `Ok(true)` when written.
fn put_binding(workspace: &WorkspaceHost, mut binding: BriefingBinding, now: i64) -> Result<bool, String> {
    let id = binding.task.key();
    let old: Option<BriefingBinding> = workspace.briefing_row(KIND_BRIEFING_BINDING, &id).ok().flatten();
    if let Some(old) = &old {
        binding.updated_at = old.updated_at;
        if *old == binding {
            return Ok(false);
        }
    }
    binding.updated_at = now;
    workspace.put_briefing_row(KIND_BRIEFING_BINDING, &id, binding_index(&binding), &binding)
}

/// Bind (or rebind, or unbind with [`BindingTarget::None`]) a task on this
/// device to a briefing. The task editor's "Briefing" field (P3) calls this;
/// once a binding exists, the pass keeps its schedule summary current.
pub fn set_binding(
    workspace: &WorkspaceHost,
    task: &ScheduledTask,
    target: BindingTarget,
    after: Vec<TaskRef>,
    always_full: bool,
    now: i64,
) -> Result<BriefingBinding, String> {
    if task.device_id != workspace.device_id() {
        return Err("only the task's execution device writes its binding".into());
    }
    let choices = BriefingBinding {
        task: TaskRef::new(task.device_id.clone(), task.id.clone()),
        target,
        task_name: String::new(),
        task_space_id: None,
        schedule: None,
        grace_minutes: 0,
        enabled: false,
        deleted: false,
        output: ScheduledTaskOutput::default(),
        after,
        always_full,
        task_created_at: None,
        task_revision: 0,
        updated_at: 0,
    };
    let binding = binding_for(task, &choices);
    put_binding(workspace, binding.clone(), now)?;
    Ok(workspace.briefing_row(KIND_BRIEFING_BINDING, &binding.task.key())?.unwrap_or(binding))
}

/// This device's binding rows.
fn own_bindings(workspace: &WorkspaceHost) -> Vec<BriefingBinding> {
    let me = workspace.device_id().to_owned();
    workspace
        .briefing_rows::<BriefingBinding>(KIND_BRIEFING_BINDING, |f| field_is(f, IX_DEVICE, &me))
        .into_iter()
        .filter_map(|(id, row)| match row {
            Ok(binding) => Some(binding),
            Err(error) => {
                tracing::warn!(%id, %error, "briefing binding unreadable");
                None
            }
        })
        .collect()
}

/// Whether the Space was deleted. A Space this device has not seen yet is
/// absent, not deleted.
fn space_deleted(workspace: &WorkspaceHost, space_id: &str) -> bool {
    workspace.registry_row_state(mast_doc::registry::KIND_SPACES, space_id) == mast_doc::registry::RowState::Tombstoned
}

/// Refresh every existing binding of this device from its task; a task that
/// is gone is marked deleted, and a binding to a deleted Space's briefing
/// goes back to no briefing.
fn refresh_bindings(workspace: &WorkspaceHost, tasks: &[ScheduledTask], now: i64, report: &mut PassReport) {
    let by_id: HashMap<&str, &ScheduledTask> = tasks.iter().map(|t| (t.id.as_str(), t)).collect();
    for old in own_bindings(workspace) {
        let mut fresh = match by_id.get(old.task.task_id.as_str()) {
            Some(task) => binding_for(task, &old),
            None => BriefingBinding { deleted: true, enabled: false, ..old.clone() },
        };
        if let BindingTarget::Space { space_id, .. } = &fresh.target
            && space_deleted(workspace, space_id)
        {
            fresh.target = BindingTarget::None;
        }
        match put_binding(workspace, fresh, now) {
            Ok(true) => report.bindings += 1,
            Ok(false) => {}
            Err(error) => {
                report.failed += 1;
                tracing::warn!(task = %old.task.key(), %error, "briefing binding write failed");
            }
        }
    }
}

// ── The `Briefing` RPC ──────────────────────────────────────────────────────

/// The scope a briefing key names, with a Space's home taken from its
/// settings row, else the Space's owner device.
fn scope_of_key(workspace: &WorkspaceHost, key: &str) -> Result<BriefingScope, String> {
    if key == mast_proto::briefing::GLOBAL_BRIEFING_KEY {
        return Ok(BriefingScope::Global);
    }
    let space_id = BriefingScope::space_id_from_key(key).ok_or_else(|| format!("unknown briefing {key:?}: use \"global\" or \"space:<id>\""))?;
    if let Some(settings) = workspace.briefing_row::<BriefingSettings>(KIND_BRIEFING_SETTINGS, key)? {
        return Ok(settings.scope);
    }
    let space = workspace
        .read_spaces()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|s| s.id == space_id)
        .ok_or_else(|| format!("no Space {space_id}"))?;
    Ok(BriefingScope::Space { home_device_id: space.device_id, space_id: space.id })
}

/// Refuse settings that name a Space this device does not have, a missing
/// home device, a zone that does not parse or a ready-by time past midnight.
fn check_settings(workspace: &WorkspaceHost, settings: &BriefingSettings) -> Result<(), String> {
    if let BriefingScope::Space { home_device_id, space_id } = &settings.scope {
        if home_device_id.is_empty() {
            return Err("a Space briefing needs its home device".into());
        }
        let devices = workspace.read_devices().map_err(|e| e.to_string())?;
        if !devices.iter().any(|d| &d.id == home_device_id) {
            return Err(format!("no registered device {home_device_id}"));
        }
        let spaces = workspace.read_spaces().map_err(|e| e.to_string())?;
        if !spaces.iter().any(|s| &s.id == space_id) {
            return Err(format!("no Space {space_id}"));
        }
    }
    if let Some(zone) = settings.timezone.as_deref()
        && parse_tz(Some(zone)).is_none()
    {
        return Err(format!("unknown time zone {zone:?}"));
    }
    if settings.ready_by_minutes.is_some_and(|m| m >= 24 * 60) {
        return Err("readyByMinutes must be under 1440".into());
    }
    Ok(())
}

fn json<T: serde::Serialize>(value: &T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|e| e.to_string())
}

/// Answer one `Briefing` request. `tasks` reads this device's scheduled
/// tasks (only `setBinding` needs them). A binding is only ever written
/// here, on an explicit request (D-82).
pub fn handle_request(
    workspace: &WorkspaceHost,
    tasks: &dyn Fn() -> Result<Vec<ScheduledTask>, String>,
    request: mast_proto::briefing::BriefingRequest,
    now: i64,
) -> Result<Value, String> {
    use mast_proto::briefing::{BriefingBindingsReply, BriefingRequest, BriefingSettingsReply};
    if matches!(request, BriefingRequest::SetSettings { .. } | BriefingRequest::SetBinding { .. })
        && !workspace.briefing_writes_enabled()
    {
        return Err(crate::workspace_host::BRIEFING_NOT_ENABLED.into());
    }
    match request {
        BriefingRequest::Settings { briefing } => {
            let scope = scope_of_key(workspace, &briefing)?;
            let stored: Option<BriefingSettings> = workspace.briefing_row(KIND_BRIEFING_SETTINGS, &scope.key())?;
            let reply = BriefingSettingsReply {
                stored: stored.is_some(),
                settings: stored.unwrap_or_else(|| BriefingSettings::new(scope)),
            };
            json(&reply)
        }
        BriefingRequest::SetSettings { mut settings } => {
            check_settings(workspace, &settings)?;
            settings.updated_at = now;
            workspace.put_briefing_row(KIND_BRIEFING_SETTINGS, &settings.scope.key(), BTreeMap::new(), &settings)?;
            json(&BriefingSettingsReply { settings, stored: true })
        }
        BriefingRequest::SetBinding { task_id, target, after, always_full } => {
            if let BindingTarget::Space { space_id, home_device_id } = &target {
                if home_device_id.is_empty() {
                    return Err("a Space target needs its home device".into());
                }
                if space_deleted(workspace, space_id)
                    || !workspace.read_spaces().map_err(|e| e.to_string())?.iter().any(|s| &s.id == space_id)
                {
                    return Err(format!("no Space {space_id}"));
                }
            }
            let me = workspace.device_id().to_owned();
            let task = tasks()?
                .into_iter()
                .find(|t| t.id == task_id && t.device_id == me && !t.deleted)
                .ok_or_else(|| format!("no scheduled task {task_id} on this device"))?;
            json(&set_binding(workspace, &task, target, after, always_full, now)?)
        }
        BriefingRequest::Bindings { briefing } => {
            let mut bindings: Vec<BriefingBinding> = workspace
                .briefing_rows::<BriefingBinding>(KIND_BRIEFING_BINDING, |f| {
                    briefing.as_deref().is_none_or(|key| field_is(f, IX_BRIEFING, key))
                })
                .into_iter()
                .filter_map(|(_, row)| row.ok())
                .collect();
            bindings.sort_by(|a, b| a.task.cmp(&b.task));
            json(&BriefingBindingsReply { bindings })
        }
        BriefingRequest::Edition { briefing, date } => json(&edition_reply(workspace, &briefing, date, now)?),
    }
}

/// The Briefing page's read (`BriefingRequest::Edition`): the edition, its
/// sections' runs from the synced feeds, and the days in the picker.
pub fn edition_reply(
    workspace: &WorkspaceHost,
    briefing: &str,
    date: Option<NaiveDate>,
    now: i64,
) -> Result<mast_proto::briefing::BriefingEditionReply, String> {
    let scope = scope_of_key(workspace, briefing)?;
    let settings = settings_of(workspace, &scope);
    let tz = match &scope {
        BriefingScope::Global => parse_tz(settings.as_ref().and_then(|s| s.timezone.as_deref())).unwrap_or_else(local_tz),
        BriefingScope::Space { .. } => briefing_tz(workspace, &scope, settings.as_ref()),
    };
    let date = date.unwrap_or_else(|| date_in(now, tz));
    let edition = match &scope {
        BriefingScope::Global => Some(global_edition(workspace, Some(date), now)),
        BriefingScope::Space { space_id, .. } => space_edition(workspace, space_id, Some(date), now)?,
    };
    let tz = edition.as_ref().and_then(|e| parse_tz(Some(&e.timezone))).unwrap_or(tz);
    let runs = section_runs(workspace, &scope, date, tz, edition.as_ref());
    let today = date_in(now, tz);
    let retention = settings.as_ref().map(|s| s.retention).unwrap_or_default();
    Ok(mast_proto::briefing::BriefingEditionReply {
        briefing: scope.key(),
        date,
        edition,
        runs,
        dates: edition_days(workspace, &scope, today, retention),
        writes_enabled: workspace.briefing_writes_enabled(),
    })
}

/// The runs of each of `edition`'s sections on `date`, with the times the
/// feed's dropped runs most likely had.
fn section_runs(
    workspace: &WorkspaceHost,
    scope: &BriefingScope,
    date: NaiveDate,
    tz: Tz,
    edition: Option<&BriefingEdition>,
) -> Vec<mast_proto::briefing::SectionRuns> {
    let Some(edition) = edition else { return Vec::new() };
    let wanted: HashSet<&TaskRef> = edition.sections.iter().map(|s| &s.task).collect();
    let bindings = bindings_of(workspace, scope).into_iter().filter(|b| wanted.contains(&b.task)).collect();
    let day = briefing_outcome::edition_day(date, tz);
    task_days(bindings, &feeds_near(workspace, scope, date), date, day)
        .into_iter()
        .filter(|t| !t.runs.is_empty() || t.runs_omitted > 0)
        .map(|t| {
            let (omitted_from, omitted_to) = omitted_range(&t, day);
            mast_proto::briefing::SectionRuns {
                task: t.binding.task,
                runs: t.runs,
                runs_omitted: t.runs_omitted,
                omitted_from,
                omitted_to,
            }
        })
        .collect()
}

/// The first and last scheduled time of a feed's dropped runs: the last
/// `runs_omitted` expected occurrences before the oldest kept run. `None`
/// when the schedule cannot account for them all.
pub fn omitted_range(task: &TaskDay, day: (i64, i64)) -> (Option<i64>, Option<i64>) {
    let n = task.runs_omitted as usize;
    if n == 0 {
        return (None, None);
    }
    let oldest = task.runs.first().map_or(day.1, |r| r.scheduled_for);
    let Ok(expected) = briefing_outcome::expected_runs(&task.binding, day) else { return (None, None) };
    let before: Vec<i64> = expected.into_iter().filter(|at| *at < oldest).collect();
    if before.len() < n {
        return (None, None);
    }
    let dropped = &before[before.len() - n..];
    (dropped.first().copied(), dropped.last().copied())
}

/// The days in the picker, newest first: a Space's stored editions within
/// retention; for Global, the days a Global feed or an included Space's
/// edition was filed.
fn edition_days(
    workspace: &WorkspaceHost,
    scope: &BriefingScope,
    today: NaiveDate,
    retention: mast_proto::briefing::Retention,
) -> Vec<mast_proto::briefing::EditionDay> {
    use mast_proto::briefing::{DayTone, EditionDay};
    let key = scope.key();
    let parse = |d: &str| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok();
    // Edition ids are `briefingKey/date`; feed ids `device/task/date/briefingKey`.
    let edition_date = |id: &str| id.rsplit('/').next().and_then(parse);
    let feed_date = |id: &str| id.rsplit('/').nth(1).and_then(parse);
    let mut days: BTreeMap<NaiveDate, DayTone> = BTreeMap::new();
    match scope {
        BriefingScope::Space { .. } => {
            for id in workspace.briefing_row_ids(KIND_BRIEFING_EDITION, |f| field_is(f, IX_BRIEFING, &key)) {
                let Some(date) = edition_date(&id) else { continue };
                let tone = workspace
                    .briefing_row::<BriefingEdition>(KIND_BRIEFING_EDITION, &id)
                    .ok()
                    .flatten()
                    .map_or(DayTone::Unknown, |e| DayTone::of(&e.counts));
                days.insert(date, tone);
            }
        }
        BriefingScope::Global => {
            let included: HashSet<String> = workspace
                .briefing_rows::<BriefingSettings>(KIND_BRIEFING_SETTINGS, |_| true)
                .into_iter()
                .filter_map(|(_, row)| row.ok())
                .filter(|s| s.enabled && s.include_in_global && matches!(s.scope, BriefingScope::Space { .. }))
                .map(|s| s.scope.key())
                .collect();
            let feeds = workspace.briefing_row_ids(KIND_BRIEFING_FEED, |f| field_is(f, IX_BRIEFING, &key));
            let editions = workspace.briefing_row_ids(KIND_BRIEFING_EDITION, |f| {
                f.get(IX_BRIEFING).and_then(Value::as_str).is_some_and(|b| included.contains(b))
            });
            for date in feeds.iter().filter_map(|id| feed_date(id)).chain(editions.iter().filter_map(|id| edition_date(id))) {
                days.entry(date).or_insert(DayTone::Unknown);
            }
        }
    }
    days.into_iter()
        .rev()
        .filter(|(date, _)| *date <= today && !expired(*date, today, retention))
        .map(|(date, tone)| EditionDay { date, tone })
        .collect()
}

// ── Settings and zones ──────────────────────────────────────────────────────

fn settings_of(workspace: &WorkspaceHost, scope: &BriefingScope) -> Option<BriefingSettings> {
    workspace.briefing_row(KIND_BRIEFING_SETTINGS, &scope.key()).ok().flatten()
}

/// A briefing's zone as this device can best tell it: the setting, else the
/// zone of the briefing's newest edition (the home device's), else this
/// device's.
fn briefing_tz(workspace: &WorkspaceHost, scope: &BriefingScope, settings: Option<&BriefingSettings>) -> Tz {
    if let Some(tz) = parse_tz(settings.and_then(|s| s.timezone.as_deref())) {
        return tz;
    }
    if matches!(scope, BriefingScope::Space { .. }) {
        let key = scope.key();
        let newest = workspace
            .briefing_row_ids(KIND_BRIEFING_EDITION, |f| field_is(f, IX_BRIEFING, &key))
            .into_iter()
            .last();
        if let Some(id) = newest
            && let Ok(Some(edition)) = workspace.briefing_row::<BriefingEdition>(KIND_BRIEFING_EDITION, &id)
            && let Some(tz) = parse_tz(Some(&edition.timezone))
        {
            return tz;
        }
    }
    local_tz()
}

/// Whether feeds for `scope` are written: Global always (D8), a Space only
/// when its briefing is turned on.
fn feeds_wanted(scope: &BriefingScope, settings: Option<&BriefingSettings>) -> bool {
    match scope {
        BriefingScope::Global => settings.is_none_or(|s| s.enabled),
        BriefingScope::Space { .. } => settings.is_some_and(|s| s.enabled),
    }
}

// ── Required Actions ────────────────────────────────────────────────────────

/// Whether a Required Action was raised by `task_id`'s runs.
fn raised_by(request: &UserActionRequestView, task_id: &str) -> bool {
    let Some(key) = request.dedupe_key.as_deref() else {
        return false;
    };
    key.starts_with(&ScheduledRunResults::dedupe_prefix(task_id))
        || key == format!("{}{task_id}", ScheduledRunResults::FAILED_DEDUPE_PREFIX)
}

/// Open, canonical Required Actions raised by `task_id`'s runs.
fn open_requests<'a>(requests: &'a [UserActionRequestView], task_id: &str) -> Vec<&'a UserActionRequestView> {
    let mut out: Vec<&UserActionRequestView> =
        requests.iter().filter(|r| r.is_unresolved() && raised_by(r, task_id)).collect();
    out.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    out
}

// ── Feeds ───────────────────────────────────────────────────────────────────

/// Settled runs that did not complete are never quiet; nor is an active run.
fn run_state_quiet(state: ScheduledRunState) -> bool {
    state == ScheduledRunState::Completed
}

fn capped_detail(detail: Option<&str>) -> Option<String> {
    let detail = detail?.trim();
    if detail.is_empty() {
        return None;
    }
    let plain: String = detail.chars().map(|c| if c.is_control() && c != '\n' { ' ' } else { c }).collect();
    let capped = briefing_feed::cap_chars(&plain, limits::MAX_RUN_DETAIL_CHARS);
    Some(briefing_feed::finish_markdown(&capped, 4 * limits::MAX_RUN_DETAIL_CHARS))
}

/// Everything [`build_feed`] needs for one task on one edition day.
pub struct FeedInput<'a> {
    pub binding: &'a BriefingBinding,
    pub scope: &'a BriefingScope,
    pub date: NaiveDate,
    /// `[start, end)` of the edition day in the briefing's zone.
    pub day: (i64, i64),
    /// The task's runs; those outside the day are ignored.
    pub runs: &'a [ScheduledRun],
    pub headline_task: bool,
    /// Titles of the task's open Required Actions.
    pub open_titles: &'a [String],
    /// The stored row, whose digest is reused when a pinned revision is no
    /// longer readable (T1).
    pub previous: Option<&'a BriefingFeed>,
    pub now: i64,
}

/// One task's feed row for one edition day, or `None` when the day has no
/// runs. Every digest is pinned to the run's own revision; a revision that
/// is no longer readable keeps the digest stored earlier for the same pin.
pub fn build_feed(input: &FeedInput<'_>, sources: &Sources<'_>, state: &mut PassState) -> Option<BriefingFeed> {
    let binding = input.binding;
    let mut runs: Vec<&ScheduledRun> =
        input.runs.iter().filter(|r| (input.day.0..input.day.1).contains(&run_time(r))).collect();
    if runs.is_empty() {
        return None;
    }
    runs.sort_by(|a, b| (run_time(a), &a.id).cmp(&(run_time(b), &b.id)));
    runs.dedup_by(|a, b| a.id == b.id);
    let previous_digest = input.previous.and_then(|p| p.latest.as_ref());
    let previous_run = |id: &str| input.previous.and_then(|p| p.runs.iter().find(|r| r.run_id == id));

    let ctx_for = |artifact: ArtifactPin| ReportContext {
        task: Some(&binding.task),
        artifact,
        executing_device_id: binding.task.device_id.clone(),
        headline_task: input.headline_task,
        always_full: binding.always_full,
        open_required_action_titles: input.open_titles,
    };
    let mut feed_runs = Vec::with_capacity(runs.len());
    let mut latest: Option<FeedDigest> = None;
    for run in &runs {
        // The pin carries the time the run belongs to, not when it settled,
        // so a run that publishes after midnight stays on its own day.
        let belongs_at = run_time(run);
        let pin = run.results.as_ref().and_then(|results| {
            results.revision.map(|revision| ArtifactPin {
                artifact_id: results.artifact_id.clone(),
                revision,
                device_id: binding.task.device_id.clone(),
                run_at: belongs_at,
            })
        });
        let completed = run.state == ScheduledRunState::Completed;
        let mut source = ReportSource::Stamped;
        let mut parsed: Option<ParsedReport> = None;
        let mut quiet_only = false;
        if completed {
            if let Some(pin) = &pin {
                let key = (pin.artifact_id.clone(), pin.revision, input.headline_task, binding.always_full, input.open_titles.to_vec());
                parsed = state.parse(key, || (sources.report)(&pin.artifact_id, pin.revision), &ctx_for(pin.clone()));
                if parsed.is_none() {
                    // T1: the revision was trimmed or is not on this device;
                    // keep what was written while it was readable.
                    let quiet = previous_run(&run.id).is_some_and(|r| r.quiet);
                    parsed = previous_digest
                        .filter(|d| d.artifact.artifact_id == pin.artifact_id && d.artifact.revision == pin.revision)
                        .map(|d| ParsedReport { digest: d.clone(), quiet });
                    if parsed.is_none() && quiet {
                        quiet_only = true;
                    }
                }
            } else if binding.output == ScheduledTaskOutput::Interactive
                && let Some(chat_id) = run.chat_id.as_deref()
                && let Some(text) = state.last_message(&run.id, || (sources.last_message)(chat_id))
            {
                // D3: an Interactive run's report is its last message.
                source = ReportSource::LastMessage;
                let unpinned = ArtifactPin { artifact_id: String::new(), revision: 0, device_id: binding.task.device_id.clone(), run_at: belongs_at };
                parsed = Some(briefing_feed::parse_report(&text, &ctx_for(unpinned)));
            }
        }
        let quiet = run_state_quiet(run.state) && (quiet_only || parsed.as_ref().is_some_and(|p| p.quiet));
        if let Some(parsed) = &parsed {
            latest = Some(parsed.digest.clone());
        }
        feed_runs.push(FeedRun {
            run_id: run.id.clone(),
            scheduled_for: run_time(run),
            finished_at: run.finished_at,
            state: Some(run.state),
            detail: capped_detail(run.detail.as_deref()),
            manual: run.manual,
            quiet,
            artifact: pin,
            source,
        });
    }
    let mut feed = BriefingFeed {
        task: binding.task.clone(),
        briefing: input.scope.clone(),
        edition_date: input.date,
        runs: feed_runs,
        runs_omitted: 0,
        latest,
        updated_at: input.now,
    };
    fit_feed(&mut feed);
    Some(feed)
}

/// Keep a feed within [`limits::MAX_FEED_RUNS`] runs and the row's part
/// limit: the oldest runs go first and are only counted.
pub fn fit_feed(feed: &mut BriefingFeed) {
    let size = |f: &BriefingFeed| serde_json::to_string(f).map_or(usize::MAX, |s| parts_needed(&s));
    while feed.runs.len() > limits::MAX_FEED_RUNS || (size(feed) > MAX_PARTS && !feed.runs.is_empty()) {
        feed.runs.remove(0);
        feed.runs_omitted += 1;
    }
    if size(feed) > MAX_PARTS
        && let Some(digest) = feed.latest.as_mut()
    {
        digest.body = None;
        digest.body_truncated = true;
        digest.links.clear();
    }
}

fn same_ignoring_stamp(a: &BriefingFeed, b: &BriefingFeed) -> bool {
    a.task == b.task
        && a.briefing == b.briefing
        && a.edition_date == b.edition_date
        && a.runs == b.runs
        && a.runs_omitted == b.runs_omitted
        && a.latest == b.latest
}

/// Write the feeds of every bound task on this device for yesterday and
/// today in each target briefing's zone.
fn write_feeds(workspace: &WorkspaceHost, sources: &Sources<'_>, state: &mut PassState, now: i64, report: &mut PassReport) {
    for binding in own_bindings(workspace) {
        let Some(scope) = binding.target.scope() else { continue };
        let settings = settings_of(workspace, &scope);
        if !feeds_wanted(&scope, settings.as_ref()) {
            continue;
        }
        let tz = briefing_tz(workspace, &scope, settings.as_ref());
        let headline_task = settings.as_ref().and_then(|s| s.headline_task_id.as_ref()) == Some(&binding.task);
        let open: Vec<String> =
            open_requests(&sources.required_actions, &binding.task.task_id).iter().map(|r| r.text.clone()).collect();
        let today = date_in(now, tz);
        for date in [today - Duration::days(1), today] {
            let day = briefing_outcome::edition_day(date, tz);
            let runs = (sources.runs)(&binding.task.task_id, day.0, day.1);
            let id = BriefingFeed::row_key(&binding.task, date, &scope);
            let previous: Option<BriefingFeed> = match workspace.briefing_row(KIND_BRIEFING_FEED, &id) {
                Ok(row) => row,
                Err(error) => {
                    tracing::warn!(%id, %error, "briefing feed unreadable; rewriting");
                    None
                }
            };
            let input = FeedInput {
                binding: &binding,
                scope: &scope,
                date,
                day,
                runs: &runs,
                headline_task,
                open_titles: &open,
                previous: previous.as_ref(),
                now,
            };
            let Some(feed) = build_feed(&input, sources, state) else { continue };
            if previous.as_ref().is_some_and(|p| same_ignoring_stamp(p, &feed)) {
                continue;
            }
            let (key, day_key) = (scope.key(), date_key(date));
            let ix = index(&[(IX_DEVICE, binding.task.device_id.as_str()), (IX_BRIEFING, key.as_str()), (IX_DATE, day_key.as_str())]);
            match workspace.put_briefing_row(KIND_BRIEFING_FEED, &id, ix, &feed) {
                Ok(true) => report.feeds += 1,
                Ok(false) => {}
                Err(error) => {
                    report.failed += 1;
                    tracing::warn!(%id, %error, "briefing feed write failed");
                }
            }
        }
    }
}

// ── Assembly ────────────────────────────────────────────────────────────────

/// One bound task's material for an edition day.
#[derive(Debug, Clone)]
pub struct TaskDay {
    pub binding: BriefingBinding,
    /// Runs on the day, deduplicated, oldest first.
    pub runs: Vec<FeedRun>,
    /// The newest digest published on the day.
    pub latest: Option<FeedDigest>,
    /// Runs on the day the feed only counted, all older than `runs`.
    pub runs_omitted: u32,
}

/// Everything [`assemble`] needs.
pub struct AssembleInput<'a> {
    pub scope: &'a BriefingScope,
    pub settings: &'a BriefingSettings,
    pub date: NaiveDate,
    pub tz: Tz,
    pub now: i64,
    pub tasks: &'a [TaskDay],
    /// Last-seen times by device id.
    pub device_last_seen: &'a HashMap<String, i64>,
    /// Every Required Action on this device's view (open and resolved).
    pub required_actions: &'a [UserActionRequestView],
    /// The stored edition for the same day, then the day before: ask states
    /// carry forward from them (§11).
    pub previous: &'a [BriefingEdition],
}

/// The task days of `scope` for `date`, merged from the feeds dated the day
/// before, the day and the day after (a writer whose zone differs from the
/// briefing's files a run under its own date) and filtered to the day.
pub fn task_days(
    bindings: Vec<BriefingBinding>,
    feeds: &[BriefingFeed],
    date: NaiveDate,
    day: (i64, i64),
) -> Vec<TaskDay> {
    let in_day = |at: i64| (day.0..day.1).contains(&at);
    bindings
        .into_iter()
        .map(|binding| {
            let mut runs: Vec<FeedRun> = Vec::new();
            let mut seen = HashSet::new();
            let mut latest: Option<FeedDigest> = None;
            let mut runs_omitted = 0u32;
            for feed in feeds.iter().filter(|f| f.task == binding.task) {
                // Only the feed filed under the day itself counts its
                // dropped runs; a neighbour's are from its own day.
                if feed.edition_date == date {
                    runs_omitted = runs_omitted.max(feed.runs_omitted);
                }
                for run in feed.runs.iter().filter(|r| in_day(r.scheduled_for)) {
                    if seen.insert(run.run_id.clone()) {
                        runs.push(run.clone());
                    }
                }
                if let Some(digest) = feed.latest.as_ref().filter(|d| in_day(d.artifact.run_at))
                    && latest.as_ref().is_none_or(|l| digest.artifact.run_at > l.artifact.run_at)
                {
                    latest = Some(digest.clone());
                }
            }
            runs.sort_by(|a, b| (a.scheduled_for, &a.run_id).cmp(&(b.scheduled_for, &b.run_id)));
            TaskDay { binding, runs, latest, runs_omitted }
        })
        .collect()
}

/// The edition's ready-by instant: the setting, else the latest expected
/// occurrence before noon plus its grace (D9). `None` when nothing is
/// expected before noon.
pub fn ready_by(settings: &BriefingSettings, tasks: &[TaskDay], date: NaiveDate, tz: Tz) -> Option<i64> {
    if let Some(minutes) = settings.ready_by_minutes {
        return Some(local_at(date, u32::from(minutes), tz));
    }
    let day = briefing_outcome::edition_day(date, tz);
    let noon = local_at(date, READY_BY_CUTOFF_MINUTES, tz);
    tasks
        .iter()
        .filter_map(|t| {
            let grace = i64::from(t.binding.grace_minutes) * 60_000;
            briefing_outcome::expected_runs(&t.binding, day)
                .ok()?
                .into_iter()
                .filter(|at| *at < noon)
                .max()
                .map(|at| at + grace)
        })
        .max()
}

fn fit_text(text: &str, max_chars: usize) -> String {
    briefing_feed::finish_markdown(&briefing_feed::cap_chars(text, max_chars), 4 * max_chars)
}

fn hhmm(ms: i64, tz: Tz) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map_or_else(|| "--:--".into(), |t| t.with_timezone(&tz).format("%H:%M").to_string())
}

/// Assemble one edition. Pure: the caller reads the rows and writes the
/// result.
pub fn assemble(input: &AssembleInput<'_>) -> BriefingEdition {
    let tz = input.tz;
    let day = briefing_outcome::edition_day(input.date, tz);
    let ready_by = ready_by(input.settings, input.tasks, input.date, tz);
    let headline_ref = input.settings.headline_task_id.clone();

    struct Evaluated<'a> {
        task: &'a TaskDay,
        section: Section,
        first_at: i64,
        finished: Option<i64>,
        unsettled_by_ready: bool,
        folded: bool,
    }
    let mut evaluated: Vec<Evaluated<'_>> = Vec::new();
    let mut not_running = Vec::new();
    let mut open_titles: HashMap<&TaskRef, Vec<String>> = HashMap::new();
    for task in input.tasks {
        let binding = &task.binding;
        let last_seen = if binding.task.device_id.is_empty() {
            None
        } else {
            input.device_last_seen.get(&binding.task.device_id).copied()
        };
        let outcome = briefing_outcome::evaluate(&OutcomeInput {
            binding,
            runs: &task.runs,
            runs_omitted: task.runs_omitted,
            latest: task.latest.as_ref(),
            day,
            tz,
            now: input.now,
            ready_by,
            device_last_seen: last_seen,
        });
        let outcome = match outcome {
            Ok(Some(outcome)) => outcome,
            Ok(None) => continue,
            Err(error) => briefing_outcome::SectionOutcome {
                outcome: Outcome::Unknown,
                reason: Some(fit_text(&error, limits::MAX_RUN_DETAIL_CHARS)),
                run_at: None,
                runs_today: 0,
                runs_expected: 0,
                entries: Vec::new(),
            },
        };
        match outcome.outcome {
            Outcome::Paused => {
                not_running.push(NotRunning { task: binding.task.clone(), task_name: binding.task_name.clone() });
                continue;
            }
            Outcome::NotDue if task.runs.is_empty() => continue,
            _ => {}
        }
        let titles: Vec<String> =
            open_requests(input.required_actions, &binding.task.task_id).iter().map(|r| r.text.clone()).collect();
        let settled: Vec<&FeedRun> =
            task.runs.iter().filter(|r| r.state.is_some_and(|s| !s.active())).collect();
        let is_headline = headline_ref.as_ref() == Some(&binding.task);
        let folded = outcome.outcome == Outcome::Published
            && !binding.always_full
            && !is_headline
            && titles.is_empty()
            && !settled.is_empty()
            && settled.iter().all(|r| r.state == Some(ScheduledRunState::Completed) && r.quiet);
        let unsettled_by_ready = ready_by.is_some_and(|r| {
            outcome.entries.iter().any(|e| e.at <= r && e.outcome == Outcome::Late)
        });
        let first_at = outcome.entries.first().map_or(i64::MAX, |e| e.at);
        let finished = task
            .runs
            .iter()
            .filter(|r| r.state.is_some_and(|s| !s.active()))
            .filter_map(|r| r.finished_at)
            .max();
        open_titles.insert(&binding.task, titles);
        evaluated.push(Evaluated {
            task,
            section: Section {
                task: binding.task.clone(),
                task_name: binding.task_name.clone(),
                executing_device_id: binding.task.device_id.clone(),
                run_at: outcome.run_at,
                runs_today: outcome.runs_today,
                runs_expected: outcome.runs_expected,
                outcome: outcome.outcome,
                reason: outcome.reason.map(|r| fit_text(&r, limits::MAX_RUN_DETAIL_CHARS)),
                digest: task.latest.clone(),
                dependency_note: None,
            },
            first_at,
            finished,
            unsettled_by_ready,
            folded,
        });
    }

    // Dependency notes (§9.4), display only.
    let by_task: HashMap<TaskRef, (Outcome, Option<i64>, String)> = evaluated
        .iter()
        .map(|e| (e.section.task.clone(), (e.section.outcome, e.finished, e.section.task_name.clone())))
        .collect();
    for e in &mut evaluated {
        let started = e.task.runs.iter().filter(|r| r.state.is_some()).map(|r| r.scheduled_for).max();
        let mut notes = Vec::new();
        for upstream in &e.task.binding.after {
            let Some((outcome, finished, name)) = by_task.get(upstream) else { continue };
            match outcome {
                Outcome::Failed => notes.push(format!("upstream failed: {name}")),
                Outcome::Missing => notes.push(format!("upstream missing: {name}")),
                _ => {
                    if let (Some(started), Some(finished)) = (started, finished)
                        && started < *finished
                    {
                        notes.push(format!("ran before {name} finished ({})", hhmm(*finished, tz)));
                    }
                }
            }
        }
        if !notes.is_empty() {
            e.section.dependency_note = Some(fit_text(&notes.join("; "), limits::MAX_RUN_DETAIL_CHARS));
        }
    }

    evaluated.sort_by(|a, b| {
        let ah = headline_ref.as_ref() == Some(&a.section.task);
        let bh = headline_ref.as_ref() == Some(&b.section.task);
        bh.cmp(&ah)
            .then(a.first_at.cmp(&b.first_at))
            .then_with(|| a.section.task_name.cmp(&b.section.task_name))
            .then_with(|| a.section.task.cmp(&b.section.task))
    });
    not_running.sort_by(|a, b| (&a.task_name, &a.task).cmp(&(&b.task_name, &b.task)));

    let asks = edition_asks(input, &evaluated.iter().map(|e| (&e.section, &e.task.binding)).collect::<Vec<_>>(), &open_titles);
    let ready = match ready_by {
        Some(at) => input.now >= at || !evaluated.iter().any(|e| e.unsettled_by_ready),
        None => true,
    };
    let quiet = evaluated.iter().filter(|e| e.folded).map(|e| e.section.task.clone()).collect();
    let headline = headline_ref.filter(|h| evaluated.iter().any(|e| &e.section.task == h));
    let sections: Vec<Section> = evaluated.into_iter().map(|e| e.section).collect();
    let mut edition = BriefingEdition {
        briefing: input.scope.clone(),
        edition_date: input.date,
        timezone: tz.name().to_owned(),
        assembled_at: input.now,
        ready,
        headline,
        sections,
        quiet,
        not_running,
        space_status: None,
        asks,
        counts: EditionCounts::default(),
        spaces: Vec::new(),
    };
    fit_edition(&mut edition);
    edition.counts = counts(&edition);
    edition
}

/// The edition's asks (§11): each bound task's open Required Actions, then
/// parsed asks that no open Required Action of the same task already covers.
/// Deduplicated by key; a resolved or dismissed state carries forward from
/// the stored editions, and a Required Action listed earlier today that has
/// since been resolved stays, marked resolved.
fn edition_asks(
    input: &AssembleInput<'_>,
    sections: &[(&Section, &BriefingBinding)],
    open_titles: &HashMap<&TaskRef, Vec<String>>,
) -> Vec<EditionAsk> {
    let mut asks: Vec<EditionAsk> = Vec::new();
    let mut keys: HashSet<String> = HashSet::new();
    let push = |ask: EditionAsk, asks: &mut Vec<EditionAsk>, keys: &mut HashSet<String>| {
        if !ask.key.is_empty() && keys.insert(ask.key.clone()) {
            asks.push(ask);
        }
    };
    for (_, binding) in sections {
        for request in open_requests(input.required_actions, &binding.task.task_id) {
            let key = request.dedupe_key.clone().unwrap_or_else(|| request.id.clone());
            push(
                EditionAsk {
                    key,
                    source: AskSource::RequiredAction {
                        work_item_id: request.work_item_id.clone(),
                        request_id: request.id.clone(),
                        task: Some(binding.task.clone()),
                    },
                    title: fit_text(&request.text, limits::MAX_ASK_TEXT_CHARS),
                    detail: request.info.as_deref().map(|d| fit_text(d, limits::MAX_ASK_DETAIL_CHARS)),
                    actions: request.options.iter().take(6).map(|o| fit_text(&o.label, limits::MAX_LINK_TEXT_CHARS)).collect(),
                    state: AskState::Open,
                    card: Some(request.id.clone()),
                },
                &mut asks,
                &mut keys,
            );
        }
    }
    for (section, binding) in sections {
        let titles: Vec<String> = open_titles
            .get(&binding.task)
            .map(|t| t.iter().map(|t| briefing_feed::normalize_title(t)).collect())
            .unwrap_or_default();
        let Some(digest) = &section.digest else { continue };
        for parsed in &digest.asks {
            if titles.contains(&briefing_feed::normalize_title(&parsed.text)) {
                continue;
            }
            push(
                EditionAsk {
                    key: parsed.key.clone(),
                    source: AskSource::Parsed { task: binding.task.clone() },
                    title: parsed.text.clone(),
                    detail: parsed.detail.clone(),
                    actions: Vec::new(),
                    state: AskState::Open,
                    card: None,
                },
                &mut asks,
                &mut keys,
            );
        }
    }
    // A Required Action listed today and resolved since stays, resolved.
    if let Some(today) = input.previous.iter().find(|e| e.edition_date == input.date) {
        for old in &today.asks {
            let AskSource::RequiredAction { request_id, .. } = &old.source else { continue };
            if keys.contains(&old.key) {
                continue;
            }
            let request = input.required_actions.iter().find(|r| &r.id == request_id);
            if request.is_some_and(UserActionRequestView::is_unresolved) {
                continue;
            }
            let state = match &old.state {
                AskState::Open => AskState::Resolved {
                    at: request.and_then(|r| r.resolution.as_ref()).map_or(input.now, |r| r.at),
                    by: None,
                },
                other => other.clone(),
            };
            push(EditionAsk { state, ..old.clone() }, &mut asks, &mut keys);
        }
    }
    let carried: HashMap<&str, &AskState> = input
        .previous
        .iter()
        .flat_map(|e| e.asks.iter())
        .filter(|a| a.state != AskState::Open)
        .fold(HashMap::new(), |mut map, a| {
            map.entry(a.key.as_str()).or_insert(&a.state);
            map
        });
    for ask in &mut asks {
        if ask.state == AskState::Open
            && let Some(state) = carried.get(ask.key.as_str())
        {
            // A Required Action that is open again is open, whatever an
            // earlier edition said.
            if !matches!(ask.source, AskSource::RequiredAction { .. }) {
                ask.state = (*state).clone();
            }
        }
    }
    asks
}

fn counts(edition: &BriefingEdition) -> EditionCounts {
    let mut counts = EditionCounts::default();
    for section in &edition.sections {
        match section.outcome {
            Outcome::Published => counts.reported += 1,
            Outcome::Partial | Outcome::Blocked => {
                counts.reported += 1;
                counts.partial += 1;
            }
            Outcome::Failed => counts.failed += 1,
            Outcome::Late => counts.late += 1,
            Outcome::Missing => counts.missing += 1,
            _ => {}
        }
    }
    counts.asks_open = u32::try_from(edition.asks.iter().filter(|a| a.state == AskState::Open).count()).unwrap_or(u32::MAX);
    counts
}

fn edition_bytes(edition: &BriefingEdition) -> usize {
    serde_json::to_vec(edition).map_or(usize::MAX, |v| v.len())
}

fn edition_fits(edition: &BriefingEdition) -> bool {
    edition_bytes(edition) <= limits::MAX_EDITION_BYTES
}

/// Fit an edition to the 64 KB cap (D6). After the parser's rule (drop the
/// oldest non-headline bodies first), it drops, oldest non-headline first:
/// the digests' links and ask details, then whole digests; then the edition
/// asks' details, then resolved and dismissed asks, then the newest open
/// asks; and last the sections at the end of the list.
pub fn fit_edition(edition: &mut BriefingEdition) {
    briefing_feed::enforce_edition_cap(edition);
    if edition_fits(edition) {
        return;
    }
    let headline = edition.headline.clone();
    let mut order: Vec<usize> = (0..edition.sections.len()).collect();
    order.sort_by_key(|&i| {
        let s = &edition.sections[i];
        (headline.as_ref() == Some(&s.task), s.run_at.unwrap_or(i64::MIN), i)
    });
    for &i in &order {
        if edition_fits(edition) {
            return;
        }
        if let Some(digest) = edition.sections[i].digest.as_mut() {
            digest.links.clear();
            for ask in &mut digest.asks {
                ask.detail = None;
            }
        }
    }
    for &i in &order {
        if edition_fits(edition) {
            return;
        }
        edition.sections[i].digest = None;
    }
    for i in 0..edition.asks.len() {
        if edition_fits(edition) {
            return;
        }
        edition.asks[i].detail = None;
    }
    while !edition_fits(edition) {
        if let Some(pos) = edition.asks.iter().rposition(|a| a.state != AskState::Open) {
            edition.asks.remove(pos);
        } else if edition.asks.pop().is_none() {
            break;
        }
    }
    while !edition_fits(edition) && edition.not_running.pop().is_some() {}
    if !edition_fits(edition)
        && let Some(status) = edition.space_status.as_mut()
    {
        status.project_lines.clear();
    }
    while !edition_fits(edition) {
        let Some(dropped) = edition.sections.pop() else { break };
        edition.quiet.retain(|q| q != &dropped.task);
        if edition.headline.as_ref() == Some(&dropped.task) {
            edition.headline = None;
        }
    }
}

fn same_edition(a: &BriefingEdition, b: &BriefingEdition) -> bool {
    BriefingEdition { assembled_at: 0, ..a.clone() } == BriefingEdition { assembled_at: 0, ..b.clone() }
}

fn device_last_seen(workspace: &WorkspaceHost, now: i64) -> HashMap<String, i64> {
    let mut seen: HashMap<String, i64> = workspace
        .read_devices()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|d| d.last_seen_at.map(|at| (d.id, at.timestamp_millis())))
        .collect();
    seen.insert(workspace.device_id().to_owned(), now);
    seen
}

/// Bindings targeting `scope`, from any device.
fn bindings_of(workspace: &WorkspaceHost, scope: &BriefingScope) -> Vec<BriefingBinding> {
    let key = scope.key();
    workspace
        .briefing_rows::<BriefingBinding>(KIND_BRIEFING_BINDING, |f| field_is(f, IX_BRIEFING, &key))
        .into_iter()
        .filter_map(|(_, row)| row.ok())
        .filter(|b| b.target.scope().as_ref() == Some(scope))
        .collect()
}

/// Feeds of `scope` dated within a day of `date`.
fn feeds_near(workspace: &WorkspaceHost, scope: &BriefingScope, date: NaiveDate) -> Vec<BriefingFeed> {
    let key = scope.key();
    let dates: Vec<String> = (-1..=1).map(|d| date_key(date + Duration::days(d))).collect();
    workspace
        .briefing_rows::<BriefingFeed>(KIND_BRIEFING_FEED, |f| {
            field_is(f, IX_BRIEFING, &key) && f.get(IX_DATE).and_then(Value::as_str).is_some_and(|d| dates.iter().any(|x| x == d))
        })
        .into_iter()
        .filter_map(|(id, row)| match row {
            Ok(feed) => Some(feed),
            Err(error) => {
                tracing::debug!(%id, %error, "briefing feed skipped");
                None
            }
        })
        .collect()
}

/// Assemble `scope`'s edition for `date` from this device's view of the
/// registry. Writes nothing.
pub fn assemble_from_registry(
    workspace: &WorkspaceHost,
    scope: &BriefingScope,
    settings: &BriefingSettings,
    tz: Tz,
    date: NaiveDate,
    required_actions: &[UserActionRequestView],
    now: i64,
) -> BriefingEdition {
    assemble_bindings(workspace, scope, settings, tz, date, required_actions, now, &|_| true)
}

/// [`assemble_from_registry`] over the bindings `keep` accepts.
#[allow(clippy::too_many_arguments)]
fn assemble_bindings(
    workspace: &WorkspaceHost,
    scope: &BriefingScope,
    settings: &BriefingSettings,
    tz: Tz,
    date: NaiveDate,
    required_actions: &[UserActionRequestView],
    now: i64,
    keep: &dyn Fn(&BriefingBinding) -> bool,
) -> BriefingEdition {
    let day = briefing_outcome::edition_day(date, tz);
    let bindings = bindings_of(workspace, scope).into_iter().filter(keep).collect();
    let tasks = task_days(bindings, &feeds_near(workspace, scope, date), date, day);
    let previous: Vec<BriefingEdition> = if matches!(scope, BriefingScope::Space { .. }) {
        [date, date - Duration::days(1)]
            .into_iter()
            .filter_map(|d| workspace.briefing_row(KIND_BRIEFING_EDITION, &BriefingEdition::row_key(scope, d)).ok().flatten())
            .collect()
    } else {
        Vec::new()
    };
    assemble(&AssembleInput {
        scope,
        settings,
        date,
        tz,
        now,
        tasks: &tasks,
        device_last_seen: &device_last_seen(workspace, now),
        required_actions,
        previous: &previous,
    })
}

/// Every Required Action in every Space on this device's view.
pub fn all_required_actions(workspace: &WorkspaceHost) -> Vec<UserActionRequestView> {
    workspace
        .read_spaces()
        .unwrap_or_default()
        .into_iter()
        .flat_map(|space| {
            mast_doc::materialize_work_outline(&space.id, &workspace.work_outline_inputs(&space.id)).user_action_requests
        })
        .collect()
}

/// Space briefings this device is the home of and that are turned on.
fn home_briefings(workspace: &WorkspaceHost) -> Vec<BriefingSettings> {
    let me = workspace.device_id().to_owned();
    workspace
        .briefing_rows::<BriefingSettings>(KIND_BRIEFING_SETTINGS, |_| true)
        .into_iter()
        .filter_map(|(_, row)| row.ok())
        .filter(|s| s.enabled && matches!(&s.scope, BriefingScope::Space { home_device_id, .. } if *home_device_id == me))
        .collect()
}

fn write_editions(workspace: &WorkspaceHost, sources: &Sources<'_>, state: &mut PassState, now: i64, report: &mut PassReport) {
    for settings in home_briefings(workspace) {
        let scope = settings.scope.clone();
        let tz = parse_tz(settings.timezone.as_deref()).unwrap_or_else(local_tz);
        let today = date_in(now, tz);
        for date in [today - Duration::days(1), today] {
            let id = BriefingEdition::row_key(&scope, date);
            let stored: Option<BriefingEdition> = workspace.briefing_row(KIND_BRIEFING_EDITION, &id).ok().flatten();
            let mut edition = assemble_from_registry(workspace, &scope, &settings, tz, date, &sources.required_actions, now);
            if settings.include_space_status {
                add_space_status(workspace, sources, state, &scope, tz, date == today, stored.as_ref(), &mut edition);
            }
            if stored.is_none() && !has_content(&edition) {
                continue;
            }
            if stored.as_ref().is_some_and(|s| same_edition(s, &edition)) {
                continue;
            }
            let (key, day_key) = (scope.key(), date_key(date));
            let ix = index(&[(IX_BRIEFING, key.as_str()), (IX_DATE, day_key.as_str())]);
            match workspace.put_briefing_row(KIND_BRIEFING_EDITION, &id, ix, &edition) {
                Ok(true) => report.editions += 1,
                Ok(false) => {}
                Err(error) => {
                    report.failed += 1;
                    tracing::warn!(%id, %error, "briefing edition write failed");
                }
            }
        }
    }
}

/// Whether a new edition has anything to show: a section, a not-running
/// line, an ask, or (alone is enough) the Space status section.
fn has_content(edition: &BriefingEdition) -> bool {
    !edition.sections.is_empty() || !edition.not_running.is_empty() || !edition.asks.is_empty() || edition.space_status.is_some()
}

/// Add the Space status section (§8.4) to a Space edition. Today's edition
/// reads the Space Manager's status now; an earlier one keeps what it stored.
#[allow(clippy::too_many_arguments)]
fn add_space_status(
    workspace: &WorkspaceHost,
    sources: &Sources<'_>,
    state: &mut PassState,
    scope: &BriefingScope,
    tz: Tz,
    today: bool,
    stored: Option<&BriefingEdition>,
    edition: &mut BriefingEdition,
) {
    let BriefingScope::Space { space_id, .. } = scope else { return };
    if today {
        let cache = &mut state.space_status;
        let mut read = |artifact_id: &str, revision: u32| -> Option<mast_proto::SpaceStatus> {
            let key = (artifact_id.to_owned(), revision);
            if let Some(hit) = cache.get(&key) {
                return hit.clone();
            }
            let text = (sources.report)(artifact_id, revision)?;
            let record = mast_proto::validate_space_status(&text).ok();
            if cache.len() > 500 {
                cache.clear();
            }
            cache.insert(key, record.clone());
            record
        };
        let Some(status) = briefing_rollup::read_space_status(workspace, space_id, &mut read, tz) else { return };
        briefing_rollup::apply_space_status(edition, status);
    } else if let Some(stored) = stored {
        briefing_rollup::carry_space_status(edition, stored, &sources.required_actions);
    } else {
        return;
    }
    fit_edition(edition);
    edition.counts = counts(edition);
}

/// The Global edition for `date` (today in its zone when `None`), assembled
/// on this device from Global-bound feeds. Never stored or synced.
pub fn global_edition(workspace: &WorkspaceHost, date: Option<NaiveDate>, now: i64) -> BriefingEdition {
    let scope = BriefingScope::Global;
    let settings = settings_of(workspace, &scope).unwrap_or_else(|| BriefingSettings::new(scope.clone()));
    let tz = parse_tz(settings.timezone.as_deref()).unwrap_or_else(local_tz);
    let date = date.unwrap_or_else(|| date_in(now, tz));
    let requests = all_required_actions(workspace);
    let mut edition = assemble_from_registry(workspace, &scope, &settings, tz, date, &requests, now);
    briefing_rollup::roll_up(&mut edition, briefing_rollup::read_spaces(workspace, date, now), &requests);
    edition
}

/// The Global edition as an agent in `space_id` may read it (until P4):
/// only the sections, asks and not-running lines of tasks that run in that
/// Space and that Space's roll-up row, with the whole edition's section
/// counts.
pub fn global_edition_for_space(workspace: &WorkspaceHost, space_id: &str, date: Option<NaiveDate>, now: i64) -> BriefingEdition {
    let scope = BriefingScope::Global;
    let settings = settings_of(workspace, &scope).unwrap_or_else(|| BriefingSettings::new(scope.clone()));
    let tz = parse_tz(settings.timezone.as_deref()).unwrap_or_else(local_tz);
    let date = date.unwrap_or_else(|| date_in(now, tz));
    let requests = all_required_actions(workspace);
    let whole = assemble_from_registry(workspace, &scope, &settings, tz, date, &requests, now);
    let own = |b: &BriefingBinding| b.task_space_id.as_deref() == Some(space_id);
    let mut edition = assemble_bindings(workspace, &scope, &settings, tz, date, &requests, now, &own);
    let spaces = briefing_rollup::read_spaces(workspace, date, now).into_iter().filter(|s| s.space_id == space_id).collect();
    briefing_rollup::roll_up(&mut edition, spaces, &requests);
    edition.counts = EditionCounts { asks_open: edition.counts.asks_open, ..whole.counts };
    edition
}

/// For the ui driver: store a Space's settings and one edition as the home
/// device's sync pass would, with briefing writes left off.
#[cfg(feature = "ui-driver-hooks")]
pub fn seed_edition(workspace: &WorkspaceHost, settings: &BriefingSettings, edition: &BriefingEdition) -> Result<(), String> {
    workspace.seed_briefing_row(KIND_BRIEFING_SETTINGS, &settings.scope.key(), BTreeMap::new(), settings)?;
    let (key, day_key) = (edition.briefing.key(), date_key(edition.edition_date));
    let ix = index(&[(IX_BRIEFING, key.as_str()), (IX_DATE, day_key.as_str())]);
    workspace.seed_briefing_row(KIND_BRIEFING_EDITION, &BriefingEdition::row_key(&edition.briefing, edition.edition_date), ix, edition)?;
    Ok(())
}

/// A Space's stored edition for `date` (today in its zone when `None`).
pub fn space_edition(workspace: &WorkspaceHost, space_id: &str, date: Option<NaiveDate>, now: i64) -> Result<Option<BriefingEdition>, String> {
    let key = format!("space:{space_id}");
    let settings: Option<BriefingSettings> = workspace.briefing_row(KIND_BRIEFING_SETTINGS, &key)?;
    let date = match date {
        Some(date) => date,
        None => {
            let scope = settings.as_ref().map(|s| s.scope.clone()).unwrap_or(BriefingScope::Space {
                home_device_id: String::new(),
                space_id: space_id.to_owned(),
            });
            date_in(now, briefing_tz(workspace, &scope, settings.as_ref()))
        }
    };
    workspace.briefing_row(KIND_BRIEFING_EDITION, &format!("{key}/{}", date_key(date)))
}

// ── Retention ───────────────────────────────────────────────────────────────

/// Whether a row dated `date` is past `retention` on `today`.
pub fn expired(date: NaiveDate, today: NaiveDate, retention: mast_proto::briefing::Retention) -> bool {
    retention.days().is_some_and(|days| date < today - Duration::days(i64::from(days)))
}

/// Delete this device's expired rows: the editions of the Space briefings it
/// is home to, and its own feeds, each by its briefing's retention.
fn sweep(workspace: &WorkspaceHost, now: i64, report: &mut PassReport) {
    let me = workspace.device_id().to_owned();
    let mut settings_cache: HashMap<String, (BriefingSettings, NaiveDate)> = HashMap::new();
    let mut settings_for = |key: &str| -> Option<(BriefingSettings, NaiveDate)> {
        if let Some(hit) = settings_cache.get(key) {
            return Some(hit.clone());
        }
        let settings: BriefingSettings = workspace.briefing_row(KIND_BRIEFING_SETTINGS, key).ok().flatten().or_else(|| {
            (key == mast_proto::briefing::GLOBAL_BRIEFING_KEY).then(|| BriefingSettings::new(BriefingScope::Global))
        })?;
        let tz = parse_tz(settings.timezone.as_deref()).unwrap_or_else(local_tz);
        let entry = (settings, date_in(now, tz));
        settings_cache.insert(key.to_owned(), entry.clone());
        Some(entry)
    };
    let feeds: Vec<(String, String, Option<NaiveDate>)> = workspace
        .briefing_row_ids(KIND_BRIEFING_FEED, |f| field_is(f, IX_DEVICE, &me))
        .into_iter()
        .filter_map(|id| {
            // `device/task/date/briefingKey`
            let mut parts = id.splitn(4, '/');
            let (_, _, date, key) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
            Some((id.clone(), key.to_owned(), NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()))
        })
        .collect();
    for (id, key, date) in feeds {
        let Some(date) = date else { continue };
        // A briefing with no settings row keeps the default retention.
        let (retention, today) = match settings_for(&key) {
            Some((s, today)) => (s.retention, today),
            None => (Default::default(), date_in(now, local_tz())),
        };
        if expired(date, today, retention) && workspace.delete_briefing_row(KIND_BRIEFING_FEED, &id) {
            report.deleted += 1;
        }
    }
    sweep_orphans(workspace, now, report);
    for settings in home_briefings_any(workspace) {
        let key = settings.scope.key();
        let Some((settings, today)) = settings_for(&key) else { continue };
        let ids = workspace.briefing_row_ids(KIND_BRIEFING_EDITION, |f| {
            field_is(f, IX_BRIEFING, &key) && field_date(f).is_some_and(|d| expired(d, today, settings.retention))
        });
        for id in ids {
            if workspace.delete_briefing_row(KIND_BRIEFING_EDITION, &id) {
                report.deleted += 1;
            }
        }
    }
}

/// Delete Space briefing rows that the retention sweep of a home device
/// would never reach (the safe owner of each is documented per case):
///
/// - A deleted Space's settings and editions: any device. The deletes are
///   idempotent tombstones, as in the work-outline orphan sweep, and the
///   Space delete already cascaded them on the deleting device.
/// - Editions whose briefing has no settings row: the device that wrote
///   them (the edition's home device), or any device once that device is
///   no longer registered. They go once past the default retention.
///
/// A briefing whose home moved keeps its settings row, so the new home's
/// retention sweep already covers the old home's editions (it sweeps by
/// briefing key, whoever wrote them).
fn sweep_orphans(workspace: &WorkspaceHost, now: i64, report: &mut PassReport) {
    let me = workspace.device_id().to_owned();
    let devices: HashSet<String> = workspace.read_devices().unwrap_or_default().into_iter().map(|d| d.id).collect();
    let settings: HashMap<String, BriefingSettings> = workspace
        .briefing_rows::<BriefingSettings>(KIND_BRIEFING_SETTINGS, |_| true)
        .into_iter()
        .filter_map(|(id, row)| row.ok().map(|s| (id, s)))
        .collect();
    let delete = |kind: &str, id: &str, report: &mut PassReport| {
        if workspace.delete_briefing_row(kind, id) {
            report.deleted += 1;
        }
    };
    for (id, s) in &settings {
        if let BriefingScope::Space { space_id, .. } = &s.scope
            && space_deleted(workspace, space_id)
        {
            delete(KIND_BRIEFING_SETTINGS, id, report);
        }
    }
    // `briefingKey/date`
    let editions: Vec<(String, String, NaiveDate)> = workspace
        .briefing_row_ids(KIND_BRIEFING_EDITION, |_| true)
        .into_iter()
        .filter_map(|id| {
            let (key, date) = id.rsplit_once('/')?;
            let date = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
            Some((id.clone(), key.to_owned(), date))
        })
        .collect();
    let today = date_in(now, local_tz());
    for (id, key, date) in editions {
        let Some(space_id) = BriefingScope::space_id_from_key(&key) else { continue };
        if space_deleted(workspace, space_id) {
            delete(KIND_BRIEFING_EDITION, &id, report);
            continue;
        }
        if settings.contains_key(&key) || !expired(date, today, Default::default()) {
            continue;
        }
        let Ok(Some(edition)) = workspace.briefing_row::<BriefingEdition>(KIND_BRIEFING_EDITION, &id) else { continue };
        let BriefingScope::Space { home_device_id: writer, .. } = &edition.briefing else { continue };
        if *writer == me || !devices.contains(writer) {
            delete(KIND_BRIEFING_EDITION, &id, report);
        }
    }
}

/// Space briefings this device is home to, on or off.
fn home_briefings_any(workspace: &WorkspaceHost) -> Vec<BriefingSettings> {
    let me = workspace.device_id().to_owned();
    workspace
        .briefing_rows::<BriefingSettings>(KIND_BRIEFING_SETTINGS, |_| true)
        .into_iter()
        .filter_map(|(_, row)| row.ok())
        .filter(|s| matches!(&s.scope, BriefingScope::Space { home_device_id, .. } if *home_device_id == me))
        .collect()
}

// ── The pass ────────────────────────────────────────────────────────────────

/// One pass: refresh bindings, write feeds, assemble the editions this
/// device is home to, and sweep once an hour.
pub fn run_pass(workspace: &WorkspaceHost, sources: &Sources<'_>, state: &mut PassState, now: i64) -> PassReport {
    let mut report = PassReport::default();
    if !workspace.briefing_writes_enabled() || !workspace.registry_synced() {
        return report;
    }
    refresh_bindings(workspace, &sources.tasks, now, &mut report);
    write_feeds(workspace, sources, state, now, &mut report);
    write_editions(workspace, sources, state, now, &mut report);
    if now - state.last_retention >= RETENTION_EVERY_MS {
        state.last_retention = now;
        sweep(workspace, now, &mut report);
    }
    report
}

/// The text of an Interactive run chat's last assistant message.
fn last_assistant_message(scheduler: &crate::scheduled_tasks::ScheduledTasks, chat_id: &str) -> Option<String> {
    let entries = scheduler.doc_host().open(chat_id).ok()?.doc().read_entries().ok()?;
    entries.iter().rev().find(|e| e.role == mast_doc::MessageRole::Assistant).map(|e| {
        e.parts
            .iter()
            .filter_map(|p| match p {
                mast_doc::MessagePart::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }).filter(|t| !t.trim().is_empty())
}

/// Whether this device has anything to write: its own bindings, or a Space
/// briefing it is home to. When it has neither, the pass skips the scheduler
/// and Required Action reads entirely.
fn has_briefing_work(workspace: &WorkspaceHost) -> bool {
    !own_bindings(workspace).is_empty() || !home_briefings_any(workspace).is_empty()
}

/// Start the background pass. It runs every [`TICK`], and promptly after
/// the scheduler records a run or a task changes.
pub fn spawn(
    workspace: WorkspaceHost,
    artifacts: crate::artifacts::ArtifactsService,
    scheduler: crate::scheduled_tasks::ScheduledTasks,
    cancel: tokio_util::sync::CancellationToken,
) -> tokio::task::JoinHandle<()> {
    let nudge = scheduler.briefing_nudge();
    tokio::spawn(async move {
        let mut state = Some(PassState::default());
        loop {
            let pass_workspace = workspace.clone();
            let pass_artifacts = artifacts.clone();
            let pass_scheduler = scheduler.clone();
            let mut pass_state = state.take().unwrap_or_default();
            let handle = tokio::task::spawn_blocking(move || {
                let now = chrono::Utc::now().timestamp_millis();
                if !pass_workspace.registry_synced() || !has_briefing_work(&pass_workspace) {
                    return (PassReport::default(), pass_state);
                }
                let tasks = match pass_scheduler.briefing_tasks() {
                    Ok(tasks) => tasks,
                    Err(error) => {
                        tracing::warn!(%error, "briefing pass could not read tasks");
                        return (PassReport::default(), pass_state);
                    }
                };
                let me = pass_workspace.device_id().to_owned();
                let runs = |task_id: &str, from: i64, to: i64| pass_scheduler.briefing_runs(task_id, from, to).unwrap_or_default();
                let report_text = |artifact_id: &str, revision: u32| {
                    let view = pass_workspace.artifact(artifact_id)?;
                    let pinned = crate::briefing::pinned_to(view, revision);
                    let bytes = pass_artifacts.revision_bytes(&pinned).ok()?;
                    String::from_utf8(bytes).ok()
                };
                let last_message = |chat_id: &str| last_assistant_message(&pass_scheduler, chat_id);
                let sources = Sources {
                    tasks: tasks.into_iter().filter(|t| t.device_id == me).collect(),
                    runs: &runs,
                    report: &report_text,
                    last_message: &last_message,
                    required_actions: all_required_actions(&pass_workspace),
                };
                let report = run_pass(&pass_workspace, &sources, &mut pass_state, now);
                (report, pass_state)
            });
            match handle.await {
                Ok((report, returned)) => {
                    state = Some(returned);
                    if report != PassReport::default() {
                        tracing::debug!(?report, "briefing pass");
                    }
                }
                Err(error) => tracing::warn!(%error, "briefing pass panicked"),
            }
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(TICK) => {}
                _ = nudge.notified() => {}
            }
        }
    })
}

#[cfg(test)]
#[path = "briefing_sync_tests.rs"]
mod tests;
