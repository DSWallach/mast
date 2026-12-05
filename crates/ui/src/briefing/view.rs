//! The Briefing page's view model: an edition and its runs turned into
//! display strings. Pure (no GPUI), so the tests pin the copy.

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use mast_proto::ScheduledRunState;
use mast_proto::briefing::{
    BriefingEdition, BriefingEditionReply, BriefingScope, EditionAsk, EditionCounts, FeedRun, GlobalSpaceRow, Outcome,
    ReportStatus, Section, SectionRuns, TaskRef,
};

/// How many asks the page lists before "+N more".
pub(crate) const ASKS_SHOWN: usize = 3;
/// Quiet tasks named on the Quiet line before Compact's "Quiet · N tasks".
const QUIET_NAMED: usize = 5;
/// The engine's Space status summary when the Space Manager has published
/// nothing readable yet (`briefing_rollup::NO_STATUS_YET`).
pub(crate) const NO_STATUS_YET: &str = "Space Manager on; no Space status yet";

/// The greeting for a local hour: morning 05:00–11:59, afternoon 12:00–16:59,
/// evening 17:00–04:59. Computed at render time and never stored.
pub(crate) fn greeting(hour: u32) -> &'static str {
    match hour {
        5..=11 => "Good morning",
        12..=16 => "Good afternoon",
        _ => "Good evening",
    }
}

/// The next local hour at which the greeting changes, from `hour`.
pub(crate) fn next_greeting_boundary(hour: u32) -> u32 {
    match hour {
        5..=11 => 12,
        12..=16 => 17,
        17..=23 => 5 + 24,
        _ => 5,
    }
}

/// Milliseconds from `now` (local wall clock `hour:minute:second`) until the
/// greeting next changes; the page schedules a re-render then.
pub(crate) fn ms_until_greeting_changes(hour: u32, minute: u32, second: u32) -> u64 {
    let now_s = u64::from(hour * 3600 + minute * 60 + second);
    let next_s = u64::from(next_greeting_boundary(hour)) * 3600;
    (next_s.saturating_sub(now_s)).max(1) * 1000
}

/// The longest the page waits between wake-ups: a timer that slept through
/// a suspend fires at most this late.
pub(crate) const MAX_WAIT_MS: u64 = 60_000;

/// The page's next wake-up (re-render and re-read): within a minute, and no
/// later than the next local midnight, so today's edition replaces
/// yesterday's at the rollover.
pub(crate) fn ms_until_refresh(hour: u32, minute: u32, second: u32) -> u64 {
    let now_s = u64::from(hour * 3600 + minute * 60 + second);
    // One second past midnight, so the new day has begun when it fires.
    let midnight_s: u64 = 24 * 3600 + 1;
    (midnight_s.saturating_sub(now_s) * 1000).clamp(1000, MAX_WAIT_MS)
}

/// The day picker's ‹ and › targets: the nearest listed day before and after
/// `current`. `dates` is newest first, and `current` needn't be listed (a
/// day with no edition), so the arrows still step from it.
pub(crate) fn neighbour_days(dates: &[NaiveDate], current: Option<NaiveDate>) -> (Option<NaiveDate>, Option<NaiveDate>) {
    let Some(current) = current else { return (None, None) };
    let older = dates.iter().copied().filter(|d| *d < current).max();
    let newer = dates.iter().copied().filter(|d| *d > current).min();
    (older, newer)
}

/// A selector-safe form of a section key (`device/task`): section, link and
/// body selectors use it, since task ids are unique only per device.
pub(crate) fn selector_key(key: &str) -> String {
    key.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect()
}

/// The section's leading status badge (§10): an icon on a washed square.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tone {
    Ok,
    Partial,
    Failed,
    Waiting,
    Muted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Badge {
    pub tone: Tone,
    /// The status word Guided shows next to the name ("Failed").
    pub word: &'static str,
}

pub(crate) fn badge(outcome: Outcome, status: Option<ReportStatus>) -> Badge {
    let (tone, word) = match outcome {
        Outcome::Published => match status {
            Some(ReportStatus::Partial) => (Tone::Partial, "Partial"),
            Some(ReportStatus::Blocked) => (Tone::Failed, "Blocked"),
            _ => (Tone::Ok, "Reported"),
        },
        Outcome::Partial => (Tone::Partial, "Partial"),
        Outcome::Blocked => (Tone::Failed, "Blocked"),
        Outcome::Failed => (Tone::Failed, "Failed"),
        Outcome::Late => (Tone::Waiting, "Late"),
        Outcome::Missing => (Tone::Failed, "Missing"),
        Outcome::Skipped => (Tone::Muted, "Skipped"),
        Outcome::Paused => (Tone::Muted, "Paused"),
        Outcome::ExecutingDeviceOffline => (Tone::Waiting, "Device offline"),
        Outcome::NotDue => (Tone::Muted, "Not due"),
        Outcome::Unknown => (Tone::Muted, "Unknown"),
    };
    Badge { tone, word }
}

/// One numbered ask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AskView {
    pub number: usize,
    pub key: String,
    pub title: String,
    pub detail: Option<String>,
    /// Where it comes from: "Space status", the task name, or a Space.
    pub source: Option<String>,
    pub actions: Vec<String>,
    /// A parsed ("soft") ask, with no Needs-you card behind it.
    pub soft: bool,
    pub card: Option<String>,
    /// Why its action buttons are disabled, shown as their tooltip.
    pub action_hint: String,
}

/// One link chip or body link, before the click-time check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LinkView {
    pub text: String,
    pub url: String,
}

/// One run line in an opened section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunLine {
    pub time: String,
    /// "Failed", "Running", … ; `None` for a quiet completed run.
    pub state: Option<&'static str>,
    pub detail: Option<String>,
    pub failed: bool,
    pub run_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RunEntry {
    /// A stretch of quiet runs: "08:00–14:00 · 37 quiet runs", expandable.
    Quiet { key: String, range: String, count: usize, runs: Vec<RunLine> },
    Run(RunLine),
}

/// The hatched row standing in for the runs the feed dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GapView {
    /// "48 earlier runs (00:00–07:50) aren't listed."
    pub title: String,
    pub lines: Vec<String>,
    /// "Run history on laptop".
    pub history: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct RunListView {
    pub gap: Option<GapView>,
    pub entries: Vec<RunEntry>,
    /// "96 listed + 48 not listed = 144 runs"; `None` without dropped runs.
    pub footer: Option<String>,
}

/// One task section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SectionView {
    /// `TaskRef::key`, for open state and selectors.
    pub key: String,
    pub task: TaskRef,
    pub name: String,
    pub badge: Badge,
    /// The executing device, only when it isn't the home device.
    pub device: Option<String>,
    pub time: Option<String>,
    pub headline: String,
    /// "144 runs", "2 failed", "6 of 18 runs so far", coverage, "1 ask", "3 links".
    pub chips: Vec<String>,
    pub reason: Option<String>,
    pub dependency_note: Option<String>,
    pub body: Option<String>,
    pub body_truncated: bool,
    pub links: Vec<LinkView>,
    /// "rev 312 · 23:50 · laptop".
    pub provenance: Option<String>,
    pub artifact: Option<String>,
    /// The device holding the report artifact; "Open full report" is
    /// disabled while it's offline.
    pub artifact_device: Option<String>,
    pub runs: RunListView,
}

/// The Quiet line and the slim rows it opens to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QuietView {
    /// "Overnight watchdog · 36 runs · no stalls · Personal calendar sync · 1 run",
    /// or "7 tasks" when there are too many to name.
    pub line: String,
    /// Each named task's phrase ("Overnight watchdog · 36 runs · no stalls"),
    /// drawn with a fainter separator between tasks; empty when counted.
    pub phrases: Vec<String>,
    /// Compact: "6 tasks".
    pub compact_line: String,
    pub sections: Vec<SectionView>,
}

/// One Space on the Global page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SpaceRowView {
    pub space_id: String,
    pub name: String,
    /// "MacBook" or "Desktop · last seen 22:41 yesterday".
    pub device: String,
    pub line: String,
    pub chips: Vec<String>,
    pub offline_note: Option<String>,
}

/// The Space status section's four states (P3 mockup 1). The engine produces
/// Normal and No status yet; it leaves the section out while the Space
/// Manager is off, and reads an invalid record as "no status yet".
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SpaceStatusView {
    Normal { summary: String, project_lines: Vec<String>, artifact: Option<String> },
    NotYet,
    // Not produced by the engine yet (follow-up 07fa982d); the copy is ready.
    #[allow(dead_code)]
    Off,
    #[allow(dead_code)]
    Invalid,
}

impl SpaceStatusView {
    pub(crate) fn of(edition: &BriefingEdition) -> Option<Self> {
        let section = edition.space_status.as_ref()?;
        if section.summary == NO_STATUS_YET && section.artifact.is_none() {
            return Some(Self::NotYet);
        }
        Some(Self::Normal {
            summary: section.summary.clone(),
            project_lines: section.project_lines.clone(),
            artifact: section.artifact.as_ref().map(|pin| pin.artifact_id.clone()),
        })
    }

    /// The card's title; `None` for Normal, whose section heading already
    /// says "Space status".
    pub(crate) fn title(&self) -> Option<&'static str> {
        Some(match self {
            Self::Normal { .. } => return None,
            Self::NotYet => "No Space status yet",
            Self::Off => "The Space Manager is off",
            Self::Invalid => "The Space status record can't be read",
        })
    }

    pub(crate) fn body(&self) -> String {
        match self {
            Self::Normal { summary, .. } => summary.clone(),
            Self::NotYet => {
                "The Space Manager is on but hasn't published a Space status yet. It shows here after its first one.".into()
            }
            Self::Off => "Turn it on in Space settings \u{2192} Roles to add the Space status to this briefing.".into(),
            Self::Invalid => {
                "The newest record isn't valid, so the last genuine one is shown when there is one.".into()
            }
        }
    }
}

/// The whole page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EditionView {
    pub global: bool,
    /// "Daily briefing · Thursday 3 December" or "Mast · laptop · Thursday 3 December".
    pub kicker: String,
    /// "Good morning, David."
    pub greeting: String,
    /// "5 things need you." / "Nothing needs you."
    pub need_line: String,
    pub summary: String,
    pub asks: Vec<AskView>,
    pub more_asks: usize,
    pub spaces: Vec<SpaceRowView>,
    pub space_status: Option<SpaceStatusView>,
    pub sections: Vec<SectionView>,
    pub quiet: Option<QuietView>,
    pub not_running: Vec<String>,
    /// Shown instead of the sections when the day has no edition.
    pub empty: Option<String>,
}

/// What the view needs from outside the edition.
pub(crate) struct ViewContext<'a> {
    /// A device's display name ("laptop"); falls back to the id.
    pub device_name: &'a dyn Fn(&str) -> Option<String>,
    /// The signed-in user's first name, for the greeting.
    pub first_name: Option<&'a str>,
    /// The local hour the greeting is for.
    pub hour: u32,
    /// The Space's name, for a Space page's kicker.
    pub space_name: Option<&'a str>,
}

impl ViewContext<'_> {
    fn device(&self, id: &str) -> String {
        (self.device_name)(id).filter(|n| !n.trim().is_empty()).unwrap_or_else(|| id.to_owned())
    }
}

pub(crate) fn zone(name: &str) -> Option<Tz> {
    name.parse::<Tz>().ok()
}

/// "07:05" in `tz` (the local zone when the edition's can't be parsed).
pub(crate) fn clock(ms: i64, tz: Option<Tz>) -> String {
    let Some(at) = Utc.timestamp_millis_opt(ms).single() else { return String::new() };
    match tz {
        Some(tz) => at.with_timezone(&tz).format("%H:%M").to_string(),
        None => at.with_timezone(&chrono::Local).format("%H:%M").to_string(),
    }
}

pub(crate) fn long_date(date: NaiveDate) -> String {
    date.format("%A %-d %B").to_string()
}

pub(crate) fn short_date(date: NaiveDate) -> String {
    date.format("%a %-d %b").to_string()
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn need_line(open: usize) -> String {
    match open {
        0 => "Nothing needs you.".into(),
        1 => "1 thing needs you.".into(),
        n => format!("{n} things need you."),
    }
}

fn greeting_line(hour: u32, first_name: Option<&str>) -> String {
    match first_name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(name) => format!("{}, {name}.", greeting(hour)),
        None => format!("{}.", greeting(hour)),
    }
}

fn counts_tail(counts: &EditionCounts) -> Vec<String> {
    let mut parts = Vec::new();
    for (n, word) in [(counts.failed, "failed"), (counts.late, "late"), (counts.missing, "missing"), (counts.partial, "partial")] {
        if n > 0 {
            parts.push(format!("{n} {word}"));
        }
    }
    parts
}

fn first_line(text: &str) -> String {
    text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default().to_owned()
}

fn run_state_word(state: Option<ScheduledRunState>) -> Option<&'static str> {
    Some(match state? {
        ScheduledRunState::Completed => return None,
        ScheduledRunState::Failed => "Failed",
        ScheduledRunState::Interrupted => "Interrupted",
        ScheduledRunState::Cancelled => "Cancelled",
        ScheduledRunState::Skipped => "Skipped",
        ScheduledRunState::Running => "Running",
        ScheduledRunState::Queued => "Queued",
        ScheduledRunState::Launching => "Starting",
        ScheduledRunState::AwaitingInput => "Waiting for input",
    })
}

fn run_failed(run: &FeedRun) -> bool {
    matches!(run.state, Some(ScheduledRunState::Failed | ScheduledRunState::Interrupted))
}

fn run_line(run: &FeedRun, tz: Option<Tz>) -> RunLine {
    RunLine {
        time: clock(run.scheduled_for, tz),
        state: run_state_word(run.state),
        detail: run.detail.clone().filter(|d| !d.trim().is_empty()),
        failed: run_failed(run),
        run_id: run.run_id.clone(),
    }
}

/// Opened sections list their runs oldest first. Stretches of quiet runs fold
/// into one "08:00–14:00 · 37 quiet runs" row; a run that isn't quiet (a
/// failure above all) is always listed. When the feed dropped its oldest
/// runs, a hatched gap row comes first, and those times are never shown as
/// Missing: their outcomes aren't known here.
pub(crate) fn run_list(task_key: &str, runs: &SectionRuns, tz: Option<Tz>, executing_device: &str) -> RunListView {
    let mut sorted: Vec<&FeedRun> = runs.runs.iter().collect();
    sorted.sort_by_key(|r| r.scheduled_for);
    let mut entries = Vec::new();
    let mut stretch: Vec<&FeedRun> = Vec::new();
    let flush = |stretch: &mut Vec<&FeedRun>, entries: &mut Vec<RunEntry>| {
        match stretch.len() {
            0 => {}
            1 => entries.push(RunEntry::Run(run_line(stretch[0], tz))),
            n => {
                let first = clock(stretch[0].scheduled_for, tz);
                let last = clock(stretch[n - 1].scheduled_for, tz);
                entries.push(RunEntry::Quiet {
                    key: format!("{task_key}#{}", stretch[0].scheduled_for),
                    range: format!("{first}\u{2013}{last}"),
                    count: n,
                    runs: stretch.iter().map(|r| run_line(r, tz)).collect(),
                });
            }
        }
        stretch.clear();
    };
    for run in sorted {
        if run.quiet && !run_failed(run) {
            stretch.push(run);
        } else {
            flush(&mut stretch, &mut entries);
            entries.push(RunEntry::Run(run_line(run, tz)));
        }
    }
    flush(&mut stretch, &mut entries);

    let omitted = runs.runs_omitted as usize;
    let (gap, footer) = if omitted > 0 {
        let range = match (runs.omitted_from, runs.omitted_to) {
            (Some(from), Some(to)) => format!(" ({}\u{2013}{})", clock(from, tz), clock(to, tz)),
            _ => String::new(),
        };
        let gap = GapView {
            title: format!("{}{range} aren't listed.", plural(omitted, "earlier run", "earlier runs")),
            lines: vec![
                format!("The briefing keeps the newest {} runs a day.", mast_proto::briefing::limits::MAX_FEED_RUNS),
                "Their outcomes aren't known here, and those times are never shown as Missing.".into(),
            ],
            history: format!("Run history on {executing_device}"),
        };
        let listed = runs.runs.len();
        let footer = format!("{listed} listed + {omitted} not listed = {} runs", listed + omitted);
        (Some(gap), Some(footer))
    } else {
        (None, None)
    };
    RunListView { gap, entries, footer }
}

fn section_view(
    section: &Section,
    runs: Option<&SectionRuns>,
    home_device: Option<&str>,
    tz: Option<Tz>,
    asks: &[EditionAsk],
    ctx: &ViewContext,
) -> SectionView {
    let digest = section.digest.as_ref();
    let key = section.task.key();
    let executing = if section.executing_device_id.is_empty() {
        section.task.device_id.as_str()
    } else {
        section.executing_device_id.as_str()
    };
    let device = (home_device != Some(executing)).then(|| ctx.device(executing));
    let badge = badge(section.outcome, digest.map(|d| d.status));
    let headline = digest
        .map(|d| first_line(&d.headline))
        .filter(|h| !h.is_empty())
        .or_else(|| section.reason.clone())
        .unwrap_or_else(|| badge.word.to_owned());

    let mut chips = Vec::new();
    let total_runs = runs.map_or(0, |r| r.runs.len() + r.runs_omitted as usize);
    if total_runs > 1 {
        if section.runs_expected > 0 && usize::from(section.runs_expected) > total_runs {
            chips.push(format!("{total_runs} of {} runs so far", section.runs_expected));
        } else {
            chips.push(format!("{total_runs} runs"));
        }
    }
    let failed = runs.map_or(0, |r| r.runs.iter().filter(|run| run_failed(run)).count());
    if failed > 0 {
        chips.push(format!("{failed} failed"));
    }
    if let Some(coverage) = digest.and_then(|d| d.coverage.clone()).filter(|c| !c.trim().is_empty()) {
        chips.push(coverage);
    }
    let task_asks = asks
        .iter()
        .filter(|a| matches!(&a.source, mast_proto::briefing::AskSource::Parsed { task } if *task == section.task))
        .count()
        .max(digest.map_or(0, |d| d.asks.len()));
    if task_asks > 0 {
        chips.push(plural(task_asks, "ask", "asks"));
    }
    let links: Vec<LinkView> = digest
        .map(|d| d.links.iter().map(|l| LinkView { text: l.text.clone(), url: l.url.clone() }).collect())
        .unwrap_or_default();
    if !links.is_empty() {
        chips.push(plural(links.len(), "link", "links"));
    }

    let provenance = digest.map(|d| {
        let mut parts = vec![format!("rev {}", d.artifact.revision)];
        if d.artifact.run_at > 0 {
            parts.push(clock(d.artifact.run_at, tz));
        }
        let device = if d.executing_device_id.is_empty() { executing } else { d.executing_device_id.as_str() };
        parts.push(ctx.device(device));
        parts.join(" \u{b7} ")
    });
    let run_list = runs.map(|r| run_list(&key, r, tz, &ctx.device(executing))).unwrap_or_default();
    SectionView {
        key,
        task: section.task.clone(),
        name: if section.task_name.trim().is_empty() { "Untitled task".into() } else { section.task_name.clone() },
        badge,
        device,
        time: section.run_at.map(|ms| clock(ms, tz)),
        headline,
        chips,
        reason: section.reason.clone().filter(|r| !r.trim().is_empty()),
        dependency_note: section.dependency_note.clone(),
        body: digest.and_then(|d| d.body.clone()).filter(|b| !b.trim().is_empty()),
        body_truncated: digest.is_some_and(|d| d.body_truncated),
        links,
        provenance,
        artifact: digest.map(|d| d.artifact.artifact_id.clone()),
        artifact_device: digest.map(|d| {
            if d.artifact.device_id.is_empty() { executing.to_owned() } else { d.artifact.device_id.clone() }
        }),
        runs: run_list,
    }
}

/// One quiet task on the Quiet line: "Overnight watchdog · 36 runs · no stalls".
fn quiet_phrase(section: &SectionView, total_runs: usize) -> String {
    let mut parts = vec![section.name.clone(), plural(total_runs.max(1), "run", "runs")];
    let headline = section.headline.trim().trim_end_matches('.');
    if !headline.is_empty() && headline != section.badge.word {
        parts.push(headline.to_lowercase());
    }
    parts.join(" \u{b7} ")
}

fn ask_views(edition: &BriefingEdition, ctx: &ViewContext) -> Vec<AskView> {
    let names: std::collections::HashMap<&TaskRef, &str> =
        edition.sections.iter().map(|s| (&s.task, s.task_name.as_str())).collect();
    // On Global, an ask from a Space's task names that Space: the Space's
    // sections aren't in the Global edition.
    let space_of = |key: &str| {
        edition
            .spaces
            .iter()
            .find(|row| row.ask_keys.iter().any(|k| k == key))
            .map(|row| if row.space_name.trim().is_empty() { row.space_id.clone() } else { row.space_name.clone() })
    };
    edition
        .asks
        .iter()
        .filter(|a| a.state == mast_proto::briefing::AskState::Open)
        .enumerate()
        .map(|(index, ask)| {
            let (source, soft) = match &ask.source {
                // A task's Required Action names its task; one without a
                // task on a page with a Space status came from that status.
                mast_proto::briefing::AskSource::RequiredAction { task: Some(task), .. } => {
                    (names.get(task).map(|n| (*n).to_owned()).or_else(|| space_of(&ask.key)), false)
                }
                mast_proto::briefing::AskSource::RequiredAction { task: None, .. } => (
                    edition.space_status.as_ref().filter(|_| ask.card.is_some()).map(|_| "Space status".to_owned()),
                    false,
                ),
                mast_proto::briefing::AskSource::Parsed { task } => {
                    (names.get(task).map(|n| (*n).to_owned()).or_else(|| space_of(&ask.key)), true)
                }
                mast_proto::briefing::AskSource::Unknown => (space_of(&ask.key), false),
            };
            let _ = ctx;
            let action_hint = if ask.card.is_some() {
                "Answer it from its Needs you card".to_owned()
            } else if soft {
                match &source {
                    Some(from) => format!("Read from {from}'s report; there's no Needs you card to answer it from yet"),
                    None => "Read from a report; there's no Needs you card to answer it from yet".to_owned(),
                }
            } else {
                "There's no Needs you card to answer it from".to_owned()
            };
            AskView {
                number: index + 1,
                key: ask.key.clone(),
                title: ask.title.clone(),
                detail: ask.detail.clone().filter(|d| !d.trim().is_empty()),
                source,
                actions: ask.actions.clone(),
                soft,
                card: ask.card.clone(),
                action_hint,
            }
        })
        .collect()
}

fn space_row(row: &GlobalSpaceRow, date: NaiveDate, tz: Option<Tz>, ctx: &ViewContext) -> SpaceRowView {
    let device = if row.home_device_name.trim().is_empty() { ctx.device(&row.home_device_id) } else { row.home_device_name.clone() };
    let mut chips = counts_tail(&row.counts);
    if !row.ask_keys.is_empty() {
        chips.push(plural(row.ask_keys.len(), "ask", "asks"));
    }
    let offline_note = (row.home_offline).then(|| {
        if row.edition_date != date {
            format!("{device} is offline. Showing {}; today's edition hasn't been put together yet.", short_date(row.edition_date))
        } else {
            format!("{device} is offline.")
        }
    });
    let _ = tz;
    SpaceRowView {
        space_id: row.space_id.clone(),
        name: row.space_name.clone(),
        device,
        line: row.line.clone(),
        chips,
        offline_note,
    }
}

/// Build the page from an Edition reply.
pub(crate) fn edition_view(reply: &BriefingEditionReply, ctx: &ViewContext) -> EditionView {
    let global = reply.briefing == mast_proto::briefing::GLOBAL_BRIEFING_KEY;
    let greeting = greeting_line(ctx.hour, ctx.first_name);
    let Some(edition) = reply.edition.as_ref() else {
        let kicker = kicker_for(global, ctx.space_name, None, reply.date, ctx);
        return EditionView {
            global,
            kicker,
            greeting,
            need_line: need_line(0),
            summary: String::new(),
            asks: vec![],
            more_asks: 0,
            spaces: vec![],
            space_status: None,
            sections: vec![],
            quiet: None,
            not_running: vec![],
            empty: Some(format!("There's no briefing for {}.", long_date(reply.date))),
        };
    };
    let tz = zone(&edition.timezone);
    let home = match &edition.briefing {
        BriefingScope::Space { home_device_id, .. } => Some(home_device_id.as_str()),
        BriefingScope::Global => None,
    };
    let runs_of = |task: &TaskRef| reply.runs.iter().find(|r| &r.task == task);
    let quiet_keys: std::collections::HashSet<&TaskRef> = edition.quiet.iter().collect();
    let mut sections = Vec::new();
    let mut quiet_sections = Vec::new();
    let mut quiet_phrases = Vec::new();
    for section in &edition.sections {
        let view = section_view(section, runs_of(&section.task), home, tz, &edition.asks, ctx);
        if quiet_keys.contains(&section.task) {
            let total = runs_of(&section.task).map_or(usize::from(section.runs_today), |r| r.runs.len() + r.runs_omitted as usize);
            quiet_phrases.push(quiet_phrase(&view, total));
            quiet_sections.push(view);
        } else {
            sections.push(view);
        }
    }
    let counted = quiet_phrases.len() > QUIET_NAMED;
    let quiet = (!quiet_sections.is_empty()).then(|| QuietView {
        line: if counted { plural(quiet_phrases.len(), "task", "tasks") } else { quiet_phrases.join(" \u{b7} ") },
        phrases: if counted { Vec::new() } else { quiet_phrases.clone() },
        compact_line: plural(quiet_sections.len(), "task", "tasks"),
        sections: quiet_sections,
    });

    let asks = ask_views(edition, ctx);
    let open = asks.len();
    let more_asks = open.saturating_sub(ASKS_SHOWN);
    let asks: Vec<AskView> = asks.into_iter().take(ASKS_SHOWN).collect();

    let summary = if global {
        let mut lead = Vec::new();
        if !edition.spaces.is_empty() {
            lead.push(plural(edition.spaces.len(), "Space", "Spaces"));
        }
        if !edition.sections.is_empty() {
            lead.push(plural(edition.sections.len(), "global task", "global tasks"));
        }
        let mut counts = edition.counts;
        for row in &edition.spaces {
            counts.reported += row.counts.reported;
            counts.failed += row.counts.failed;
            counts.late += row.counts.late;
            counts.missing += row.counts.missing;
            counts.partial += row.counts.partial;
        }
        let mut tail = vec![format!("{} reported", plural(counts.reported as usize, "task", "tasks"))];
        tail.extend(counts_tail(&counts));
        if lead.is_empty() {
            format!("{}.", tail.join(" \u{b7} "))
        } else {
            format!("{}. {}.", lead.join(" and "), tail.join(" \u{b7} "))
        }
    } else {
        let mut parts = vec![format!("{} of {} reported", edition.counts.reported, plural(edition.sections.len(), "task", "tasks"))];
        parts.extend(counts_tail(&edition.counts));
        if edition.assembled_at > 0 {
            let on = home.map(|h| format!(" on {}", ctx.device(h))).unwrap_or_default();
            parts.push(format!("assembled {}{on}", clock(edition.assembled_at, tz)));
        }
        format!("{}.", parts.join(" \u{b7} "))
    };

    let not_running = edition
        .not_running
        .iter()
        .map(|n| format!("{} \u{b7} paused", if n.task_name.trim().is_empty() { "Untitled task" } else { n.task_name.as_str() }))
        .collect();
    let home_name = home.map(|h| ctx.device(h));
    EditionView {
        global,
        kicker: kicker_for(global, ctx.space_name, home_name.as_deref(), edition.edition_date, ctx),
        greeting,
        need_line: need_line(open),
        summary,
        asks,
        more_asks,
        spaces: edition.spaces.iter().map(|row| space_row(row, edition.edition_date, tz, ctx)).collect(),
        space_status: SpaceStatusView::of(edition),
        sections,
        quiet,
        not_running,
        empty: None,
    }
}

fn kicker_for(global: bool, space: Option<&str>, home: Option<&str>, date: NaiveDate, _ctx: &ViewContext) -> String {
    if global {
        return format!("Daily briefing \u{b7} {}", long_date(date));
    }
    let mut parts: Vec<String> = Vec::new();
    parts.extend(space.map(str::to_owned));
    parts.extend(home.map(str::to_owned));
    parts.push(long_date(date));
    parts.join(" \u{b7} ")
}

/// The local wall-clock hour of `now`.
pub(crate) fn local_hour(now: DateTime<Utc>) -> (u32, u32, u32) {
    use chrono::Timelike;
    let local = now.with_timezone(&chrono::Local);
    (local.hour(), local.minute(), local.second())
}

#[cfg(test)]
#[path = "view_tests.rs"]
mod tests;
