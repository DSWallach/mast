//! Expected runs and section outcomes for one edition day (design §9.2).
//!
//! Pure: callers pass the binding, the day's feed runs, the latest digest, the
//! clock and the execution device's last-seen time. Cron expansion reuses the
//! scheduler's evaluator, so DST skips and repeats match what actually runs.
use chrono::{Duration, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use mast_proto::{ScheduledRunState, ScheduledTaskOutput};
use mast_proto::briefing::{BriefingBinding, FeedDigest, FeedRun, Outcome, ReportSource, ReportStatus};

use crate::scheduled_tasks::evaluator::occurrences_between;

const MINUTE_MS: i64 = 60_000;

/// The reason on a Published Interactive run read from its last message.
pub const UNSTAMPED: &str = "unstamped: read from the chat's last message";

/// `[start, end)` of `date` in `tz`, epoch ms. A local midnight that does not
/// exist (DST at midnight) moves to the first local minute that does.
pub fn edition_day(date: NaiveDate, tz: Tz) -> (i64, i64) {
    (local_start(date, tz), local_start(date + Duration::days(1), tz))
}

fn local_start(date: NaiveDate, tz: Tz) -> i64 {
    let mut local = date.and_hms_opt(0, 0, 0).expect("midnight");
    // Gaps are at most a few hours; give up after a day.
    for _ in 0..(24 * 60) {
        if let Some(at) = tz.from_local_datetime(&local).earliest() {
            return at.with_timezone(&Utc).timestamp_millis();
        }
        local += Duration::minutes(1);
    }
    Utc.from_utc_datetime(&date.and_hms_opt(0, 0, 0).expect("midnight")).timestamp_millis()
}

/// The binding's scheduled occurrences inside `day`, oldest first. Paused,
/// deleted and schedule-less bindings expect nothing; occurrences before the
/// task existed are not expected.
pub fn expected_runs(binding: &BriefingBinding, day: (i64, i64)) -> Result<Vec<i64>, String> {
    if !binding.enabled || binding.deleted {
        return Ok(Vec::new());
    }
    let Some(schedule) = &binding.schedule else {
        return Ok(Vec::new());
    };
    let mut out = occurrences_between(schedule, day.0, day.1)?;
    if let Some(created) = binding.task_created_at {
        out.retain(|at| *at >= created);
    }
    Ok(out)
}

/// Everything the state machine needs for one section.
#[derive(Debug, Clone)]
pub struct OutcomeInput<'a> {
    pub binding: &'a BriefingBinding,
    /// The day's runs from the feed row (scheduled and manual).
    pub runs: &'a [FeedRun],
    /// Older runs on the day the feed only counted (a busy task).
    pub runs_omitted: u32,
    pub latest: Option<&'a FeedDigest>,
    /// Edition day bounds from [`edition_day`].
    pub day: (i64, i64),
    /// The briefing's zone, used for reason times.
    pub tz: Tz,
    pub now: i64,
    /// After this instant, unsettled occurrences at or before it are Missing.
    pub ready_by: Option<i64>,
    /// When the execution device was last seen; `None` means never.
    pub device_last_seen: Option<i64>,
}

/// One expected occurrence or one extra (manual or unmatched) run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The occurrence time, or the run's time for an extra run.
    pub at: i64,
    /// `true` for a scheduled occurrence, `false` for an extra run.
    pub expected: bool,
    pub run_id: Option<String>,
    pub outcome: Outcome,
    pub reason: Option<String>,
    run_at: Option<i64>,
    /// Late because it is still in the future.
    future: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionOutcome {
    pub outcome: Outcome,
    pub reason: Option<String>,
    /// The run the outcome describes, when there is one.
    pub run_at: Option<i64>,
    pub runs_today: u16,
    pub runs_expected: u16,
    /// Every entry, oldest first, for counts and the expanded body.
    pub entries: Vec<Entry>,
}

/// The section's outcome for the day, or `None` when the section is dropped
/// (a deleted task with no runs that day).
pub fn evaluate(input: &OutcomeInput<'_>) -> Result<Option<SectionOutcome>, String> {
    let b = input.binding;
    let runs: Vec<&FeedRun> = input.runs.iter().collect();
    if b.deleted && runs.is_empty() {
        return Ok(None);
    }
    let counted = runs.len().saturating_add(input.runs_omitted as usize);
    let runs_today = u16::try_from(counted).unwrap_or(u16::MAX);
    if !b.enabled && runs.is_empty() {
        return Ok(Some(SectionOutcome {
            outcome: Outcome::Paused,
            reason: None,
            run_at: None,
            runs_today: 0,
            runs_expected: 0,
            entries: Vec::new(),
        }));
    }
    let occurrences = expected_runs(b, input.day)?;
    let grace_ms = i64::from(b.grace_minutes) * MINUTE_MS;

    // Scheduled runs claim their exact occurrence first; manual runs (and
    // scheduled runs that match nothing, e.g. after a schedule edit) then
    // cover the nearest unclaimed occurrence within grace.
    let mut claimed: Vec<Option<usize>> = vec![None; occurrences.len()];
    let mut used = vec![false; runs.len()];
    for (ri, run) in runs.iter().enumerate() {
        if run.manual {
            continue;
        }
        if let Some(oi) = occurrences.iter().position(|o| *o == run.scheduled_for)
            && claimed[oi].is_none()
        {
            claimed[oi] = Some(ri);
            used[ri] = true;
        }
    }
    let window = grace_ms.max(MINUTE_MS);
    for (ri, run) in runs.iter().enumerate() {
        if used[ri] {
            continue;
        }
        let best = occurrences
            .iter()
            .enumerate()
            .filter(|(oi, o)| claimed[*oi].is_none() && (run.scheduled_for - **o).abs() <= window)
            .min_by_key(|(_, o)| (run.scheduled_for - **o).abs())
            .map(|(oi, _)| oi);
        if let Some(oi) = best {
            claimed[oi] = Some(ri);
            used[ri] = true;
        }
    }

    // A feed that dropped its oldest runs cannot show what happened before
    // the oldest one it kept; those occurrences are not reported missing.
    let covered_before = (input.runs_omitted > 0).then(|| runs.iter().map(|r| r.scheduled_for).min()).flatten();
    let mut entries = Vec::new();
    for (oi, at) in occurrences.iter().enumerate() {
        if claimed[oi].is_none() && covered_before.is_some_and(|first| *at < first) {
            continue;
        }
        entries.push(match claimed[oi] {
            Some(ri) => run_entry(*at, true, runs[ri], input),
            None => missing_entry(*at, grace_ms, input),
        });
    }
    for (ri, run) in runs.iter().enumerate() {
        if !used[ri] {
            entries.push(run_entry(run.scheduled_for, false, run, input));
        }
    }
    entries.sort_by_key(|e| (e.at, !e.expected));

    let runs_expected = u16::try_from(occurrences.len()).unwrap_or(u16::MAX);
    let (outcome, reason, run_at) = summarize(&entries);
    Ok(Some(SectionOutcome { outcome, reason, run_at, runs_today, runs_expected, entries }))
}

fn summarize(entries: &[Entry]) -> (Outcome, Option<String>, Option<i64>) {
    let due: Vec<&Entry> = entries.iter().filter(|e| !e.future).collect();
    let Some(newest) = due.last() else {
        // Nothing due yet: the next occurrence, or nothing today.
        return match entries.first() {
            Some(next) => (Outcome::Late, next.reason.clone(), None),
            None => (Outcome::NotDue, None, None),
        };
    };
    // A late (in grace or still running) newest entry gives way to the newest
    // settled one, so a running H keeps showing its last published run.
    let pick = if newest.outcome == Outcome::Late {
        due.iter().rev().find(|e| e.outcome != Outcome::Late).unwrap_or(newest)
    } else {
        newest
    };
    (pick.outcome, pick.reason.clone(), pick.run_at)
}

fn run_entry(at: i64, expected: bool, run: &FeedRun, input: &OutcomeInput<'_>) -> Entry {
    let run_at = Some(run.finished_at.unwrap_or(run.scheduled_for));
    let (outcome, reason) = match run.state {
        Some(state) if state.active() => {
            (Outcome::Late, Some(format!("running since {}", hhmm(run.scheduled_for, input.tz))))
        }
        Some(ScheduledRunState::Failed | ScheduledRunState::Interrupted) => {
            (Outcome::Failed, Some(run.detail.clone().unwrap_or_else(|| "run failed".into())))
        }
        Some(ScheduledRunState::Skipped) => {
            (Outcome::Skipped, Some(run.detail.clone().unwrap_or_else(|| "skipped".into())))
        }
        Some(ScheduledRunState::Cancelled) => (Outcome::Skipped, Some("cancelled".into())),
        Some(ScheduledRunState::Completed) => published(run, input.binding.output, input.latest),
        // A state from a newer peer: report it, never guess.
        Some(_) | None => (Outcome::Unknown, run.detail.clone()),
    };
    Entry { at, expected, run_id: Some(run.run_id.clone()), outcome, reason, run_at, future: false }
}

/// A completed run with no stamped artifact published nothing and is Failed
/// (§9.2), except an Interactive task's run whose report is its last chat
/// message (D3): that is Published, labelled unstamped. Otherwise the run
/// reads its status from the latest digest when that digest is this run's
/// report, and is plainly Published when it is not.
fn published(run: &FeedRun, output: ScheduledTaskOutput, latest: Option<&FeedDigest>) -> (Outcome, Option<String>) {
    if run.artifact.is_none() {
        if output == ScheduledTaskOutput::Interactive && run.source == ReportSource::LastMessage {
            return (Outcome::Published, Some(UNSTAMPED.into()));
        }
        return (Outcome::Failed, Some("published nothing".into()));
    }
    let digest = latest.filter(|d| {
        run.artifact.as_ref().is_some_and(|pin| {
            pin.artifact_id == d.artifact.artifact_id && pin.revision == d.artifact.revision
        })
    });
    match digest.map(|d| (d.status, d)) {
        Some((ReportStatus::Partial, d)) => (Outcome::Partial, d.coverage.clone()),
        Some((ReportStatus::Blocked, d)) => (Outcome::Blocked, d.coverage.clone()),
        _ => (Outcome::Published, None),
    }
}

fn missing_entry(at: i64, grace_ms: i64, input: &OutcomeInput<'_>) -> Entry {
    let tz = input.tz;
    let entry = |outcome, reason: String, future| Entry {
        at,
        expected: true,
        run_id: None,
        outcome,
        reason: Some(reason),
        run_at: None,
        future,
    };
    if input.now < at {
        return entry(Outcome::Late, format!("due {}", hhmm(at, tz)), true);
    }
    // Grace 0 still gets the scheduler's one-minute launch window.
    let grace_end = at + grace_ms.max(MINUTE_MS);
    let past_ready_by = input.ready_by.is_some_and(|r| at <= r && input.now >= r);
    if input.now < grace_end && !past_ready_by {
        return entry(
            Outcome::Late,
            format!("due {} · within grace until {}", hhmm(at, tz), hhmm(grace_end, tz)),
            false,
        );
    }
    match input.device_last_seen {
        Some(seen) if seen >= at => entry(
            Outcome::Missing,
            format!("no run at {} (grace {} min)", hhmm(at, tz), input.binding.grace_minutes),
            false,
        ),
        Some(seen) => entry(
            Outcome::ExecutingDeviceOffline,
            format!("device offline since {}", when(seen, at, tz)),
            false,
        ),
        None => entry(Outcome::ExecutingDeviceOffline, "device not seen".into(), false),
    }
}

fn hhmm(ms: i64, tz: Tz) -> String {
    match Utc.timestamp_millis_opt(ms).single() {
        Some(t) => t.with_timezone(&tz).format("%H:%M").to_string(),
        None => "--:--".into(),
    }
}

/// "HH:MM" on the same local day as `reference`, otherwise "Mon 1 Dec HH:MM".
fn when(ms: i64, reference: i64, tz: Tz) -> String {
    let (Some(t), Some(r)) =
        (Utc.timestamp_millis_opt(ms).single(), Utc.timestamp_millis_opt(reference).single())
    else {
        return "--:--".into();
    };
    let (t, r) = (t.with_timezone(&tz), r.with_timezone(&tz));
    if t.date_naive() == r.date_naive() {
        t.format("%H:%M").to_string()
    } else {
        t.format("%a %-d %b %H:%M").to_string()
    }
}

#[cfg(test)]
#[path = "briefing_outcome_tests.rs"]
mod tests;
