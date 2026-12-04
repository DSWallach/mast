//! P0 edge cases for expected runs and the §9.2 state machine. Task letters
//! follow the P0 fixture list; all data is synthetic.
use super::*;
use mast_proto::briefing::{ArtifactPin, BindingTarget, TaskRef};
use mast_proto::briefing::ReportSource;
use mast_proto::{ScheduledTaskOutput, TaskSchedule};

const NY: Tz = chrono_tz::America::New_York;

fn ms(s: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(s).unwrap().timestamp_millis()
}
/// 2026-12-03 (Thursday) in New York, local "HH:MM" → epoch ms.
fn et(hm: &str) -> i64 {
    ms(&format!("2026-12-03T{hm}:00-05:00"))
}
fn day() -> (i64, i64) {
    edition_day(NaiveDate::from_ymd_opt(2026, 12, 3).unwrap(), NY)
}
fn cron(expr: &str) -> Option<TaskSchedule> {
    Some(TaskSchedule::Cron { expression: expr.into(), timezone: "America/New_York".into() })
}
fn binding(schedule: Option<TaskSchedule>, grace: u32) -> BriefingBinding {
    BriefingBinding {
        task: TaskRef::new("dev-a", "task-1"),
        target: BindingTarget::Global,
        task_name: "Task".into(),
        task_space_id: None,
        schedule,
        grace_minutes: grace,
        enabled: true,
        deleted: false,
        output: Default::default(),
        after: vec![],
        always_full: false,
        task_created_at: None,
        task_revision: 1,
        updated_at: 0,
    }
}
/// A run; a completed one carries its stamped artifact (revision 1).
fn run(at: i64, state: ScheduledRunState) -> FeedRun {
    let r = FeedRun {
        run_id: format!("run-{at}"),
        scheduled_for: at,
        finished_at: (!state.active()).then_some(at + 5 * MINUTE_MS),
        state: Some(state),
        ..FeedRun::default()
    };
    if state == ScheduledRunState::Completed { with_artifact(r, 1) } else { r }
}
fn manual(at: i64, state: ScheduledRunState) -> FeedRun {
    FeedRun { manual: true, ..run(at, state) }
}
fn failed(at: i64, detail: &str) -> FeedRun {
    FeedRun { detail: Some(detail.into()), ..run(at, ScheduledRunState::Failed) }
}

struct Case {
    name: &'static str,
    binding: BriefingBinding,
    runs: Vec<FeedRun>,
    latest: Option<FeedDigest>,
    now: i64,
    ready_by: Option<i64>,
    seen: Option<i64>,
    /// `None` = section dropped.
    want: Option<(Outcome, Option<&'static str>, u16, u16)>,
}
fn case(name: &'static str, binding: BriefingBinding, runs: Vec<FeedRun>, now: i64) -> Case {
    Case { name, binding, runs, latest: None, now, ready_by: None, seen: Some(now), want: None }
}
impl Case {
    fn want(mut self, outcome: Outcome, reason: Option<&'static str>, today: u16, expected: u16) -> Self {
        self.want = Some((outcome, reason, today, expected));
        self
    }
}

fn digest(run: &FeedRun, status: ReportStatus, coverage: Option<&str>) -> FeedDigest {
    FeedDigest {
        artifact: run.artifact.clone().unwrap(),
        status,
        coverage: coverage.map(Into::into),
        ..FeedDigest::default()
    }
}
fn with_artifact(mut r: FeedRun, revision: u32) -> FeedRun {
    r.artifact = Some(ArtifactPin { artifact_id: "art".into(), revision, device_id: "dev-a".into(), run_at: r.scheduled_for });
    r
}

#[test]
fn state_table() {
    use Outcome::*;
    use ScheduledRunState as S;
    let daily = || binding(cron("0 5 * * *"), 30);
    let partial_run = with_artifact(run(et("05:00"), S::Completed), 4);
    let once_today = Some(TaskSchedule::Once { at: et("14:00") });
    let once_tomorrow = Some(TaskSchedule::Once { at: ms("2026-12-04T14:00:00-05:00") });

    let mut cases = vec![
        // D: the 05:15 dispatcher failed and published nothing.
        case("D failed", binding(cron("15 5 * * *"), 30), vec![failed(et("05:15"), "published nothing")], et("08:00"))
            .want(Failed, Some("published nothing"), 1, 1),
        // R: the run failed because its work item went away.
        case("R failed", daily(), vec![failed(et("05:00"), "work item archived or deleted")], et("08:00"))
            .want(Failed, Some("work item archived or deleted"), 1, 1),
        case("Interrupted is Failed", daily(), vec![run(et("05:00"), S::Interrupted)], et("08:00"))
            .want(Failed, Some("run failed"), 1, 1),
        // C: still running well past grace stays Late, never Missing.
        case("C running", daily(), vec![run(et("05:00"), S::Running)], et("07:00"))
            .want(Late, Some("running since 05:00"), 1, 1),
        case("queued", daily(), vec![run(et("05:00"), S::Queued)], et("05:01"))
            .want(Late, Some("running since 05:00"), 1, 1),
        case("within grace", daily(), vec![], et("05:10"))
            .want(Late, Some("due 05:00 · within grace until 05:30"), 0, 1),
        case("not yet due", daily(), vec![], et("04:00")).want(Late, Some("due 05:00"), 0, 1),
        // G: no run, device seen after the occurrence.
        case("G missing", daily(), vec![], et("06:00")).want(Missing, Some("no run at 05:00 (grace 30 min)"), 0, 1),
        Case { seen: Some(et("04:10")), ..case("device offline", daily(), vec![], et("06:00")) }
            .want(ExecutingDeviceOffline, Some("device offline since 04:10"), 0, 1),
        Case { seen: Some(ms("2026-12-01T22:00:00-05:00")), ..case("offline for days", daily(), vec![], et("06:00")) }
            .want(ExecutingDeviceOffline, Some("device offline since Tue 1 Dec 22:00"), 0, 1),
        Case { seen: None, ..case("never seen", daily(), vec![], et("06:00")) }
            .want(ExecutingDeviceOffline, Some("device not seen"), 0, 1),
        // Grace 0 still gets the one-minute launch window.
        case("grace 0 in window", binding(cron("0 5 * * *"), 0), vec![], et("05:00") + 30_000)
            .want(Late, Some("due 05:00 · within grace until 05:01"), 0, 1),
        case("grace 0 missing", binding(cron("0 5 * * *"), 0), vec![], et("05:02"))
            .want(Missing, Some("no run at 05:00 (grace 0 min)"), 0, 1),
        // One-time tasks: only on their day, never Missing later.
        case("once other day", binding(once_tomorrow, 30), vec![], et("23:00")).want(NotDue, None, 0, 0),
        case("once missing", binding(once_today.clone(), 30), vec![], et("15:00"))
            .want(Missing, Some("no run at 14:00 (grace 30 min)"), 0, 1),
        case("once published", binding(once_today, 30), vec![run(et("14:00"), S::Completed)], et("15:00"))
            .want(Published, None, 1, 1),
        case("once yesterday", binding(Some(TaskSchedule::Once { at: ms("2026-12-02T14:00:00-05:00") }), 30), vec![], et("15:00"))
            .want(NotDue, None, 0, 0),
        // Paused and deleted.
        case("paused", BriefingBinding { enabled: false, ..daily() }, vec![], et("08:00")).want(Paused, None, 0, 0),
        case("paused with manual run", BriefingBinding { enabled: false, ..daily() }, vec![manual(et("07:00"), S::Completed)], et("08:00"))
            .want(Published, None, 1, 0),
        case("deleted", BriefingBinding { deleted: true, ..daily() }, vec![], et("08:00")),
        // Completed but nothing stamped: the run published nothing.
        case("completed without artifact", daily(), vec![FeedRun { artifact: None, ..run(et("05:00"), S::Completed) }], et("06:00"))
            .want(Failed, Some("published nothing"), 1, 1),
        // D3: an Interactive run read from its last message is Published,
        // unstamped; a Background run with the same marker still published nothing.
        case(
            "interactive last message",
            BriefingBinding { output: ScheduledTaskOutput::Interactive, ..daily() },
            vec![FeedRun { artifact: None, source: ReportSource::LastMessage, ..run(et("05:00"), S::Completed) }],
            et("06:00"),
        )
        .want(Published, Some(UNSTAMPED), 1, 1),
        case(
            "background without pin",
            BriefingBinding { output: ScheduledTaskOutput::Background, ..daily() },
            vec![FeedRun { artifact: None, source: ReportSource::LastMessage, ..run(et("05:00"), S::Completed) }],
            et("06:00"),
        )
        .want(Failed, Some("published nothing"), 1, 1),
        case(
            "interactive stamped source without pin",
            BriefingBinding { output: ScheduledTaskOutput::Interactive, ..daily() },
            vec![FeedRun { artifact: None, ..run(et("05:00"), S::Completed) }],
            et("06:00"),
        )
        .want(Failed, Some("published nothing"), 1, 1),
        case("deleted after running", BriefingBinding { deleted: true, ..daily() }, vec![run(et("05:00"), S::Completed)], et("08:00"))
            .want(Published, None, 1, 0),
        // N: manual-only task.
        case("N manual", binding(None, 30), vec![manual(et("10:00"), S::Completed)], et("11:00")).want(Published, None, 1, 0),
        case("N idle", binding(None, 30), vec![], et("11:00")).want(NotDue, None, 0, 0),
        // A manual run near the occurrence covers it: never Missing.
        case("manual covers", daily(), vec![manual(et("05:20"), S::Completed)], et("07:00")).want(Published, None, 1, 1),
        case("manual too early", daily(), vec![manual(et("03:00"), S::Completed)], et("07:00"))
            .want(Missing, Some("no run at 05:00 (grace 30 min)"), 1, 1),
        // A manual run still active at the occurrence: the scheduler records
        // the occurrence Skipped, so it is never Missing.
        case(
            "manual active at occurrence",
            daily(),
            vec![
                FeedRun { finished_at: Some(et("05:40")), ..manual(et("04:00"), S::Completed) },
                FeedRun { detail: Some("Previous edition is still active".into()), ..run(et("05:00"), S::Skipped) },
            ],
            et("07:00"),
        )
        .want(Skipped, Some("Previous edition is still active"), 2, 1),
        // Skipped and cancelled.
        case("skipped", daily(), vec![FeedRun { detail: Some("overlapping run".into()), ..run(et("05:00"), S::Skipped) }], et("06:00"))
            .want(Skipped, Some("overlapping run"), 1, 1),
        case("cancelled", daily(), vec![run(et("05:00"), S::Cancelled)], et("06:00")).want(Skipped, Some("cancelled"), 1, 1),
        case("unknown state", daily(), vec![FeedRun { state: None, ..run(et("05:00"), S::Completed) }], et("06:00"))
            .want(Unknown, None, 1, 1),
        // Partial and Blocked come from the run's own digest only.
        Case { latest: Some(digest(&partial_run, ReportStatus::Partial, Some("DMs unavailable"))), ..case("partial", daily(), vec![partial_run.clone()], et("06:00")) }
            .want(Partial, Some("DMs unavailable"), 1, 1),
        Case { latest: Some(digest(&partial_run, ReportStatus::Blocked, Some("token expired"))), ..case("blocked", daily(), vec![partial_run.clone()], et("06:00")) }
            .want(Blocked, Some("token expired"), 1, 1),
        Case {
            latest: Some(digest(&with_artifact(run(et("05:00"), S::Completed), 3), ReportStatus::Partial, None)),
            ..case("stale digest", daily(), vec![partial_run.clone()], et("06:00"))
        }
        .want(Published, None, 1, 1),
        // ready_by turns an in-grace occurrence Missing; active runs stay Late.
        Case { ready_by: Some(et("05:45")), ..case("ready_by missing", binding(cron("0 5 * * *"), 120), vec![], et("06:00")) }
            .want(Missing, Some("no run at 05:00 (grace 120 min)"), 0, 1),
        Case { ready_by: Some(et("05:45")), ..case("ready_by running", binding(cron("0 5 * * *"), 120), vec![run(et("05:00"), S::Running)], et("06:00")) }
            .want(Late, Some("running since 05:00"), 1, 1),
        Case { ready_by: Some(et("05:45")), ..case("after ready_by", binding(cron("0 13 * * *"), 30), vec![], et("13:10")) }
            .want(Late, Some("due 13:00 · within grace until 13:30"), 0, 1),
        // Created after today's occurrence: nothing expected.
        case("created later", BriefingBinding { task_created_at: Some(et("06:00")), ..daily() }, vec![], et("07:00"))
            .want(NotDue, None, 0, 0),
        // A scheduled run for a time that is no longer an occurrence (edited
        // schedule) still counts.
        case("schedule edited", binding(cron("0 9 * * *"), 30), vec![run(et("05:00"), S::Completed)], et("06:00"))
            .want(Published, None, 1, 1),
        // Cross-zone: a Los Angeles 02:00 task on a New York briefing.
        case(
            "cross-zone",
            binding(Some(TaskSchedule::Cron { expression: "0 2 * * *".into(), timezone: "America/Los_Angeles".into() }), 30),
            vec![],
            et("06:00"),
        )
        .want(Missing, Some("no run at 05:00 (grace 30 min)"), 0, 1),
    ];

    // H: every 30 minutes 09:00–17:30, quiet runs through 12:00, 12:30 in grace.
    let h = binding(cron("*/30 9-17 * * 1-5"), 30);
    let h_runs: Vec<FeedRun> = (0..7)
        .map(|i| FeedRun { quiet: true, ..run(et("09:00") + i * 30 * MINUTE_MS, S::Completed) })
        .collect();
    cases.push(case("H in grace", h.clone(), h_runs.clone(), et("12:40")).want(Published, None, 7, 18));
    let mut h_failed = h_runs.clone();
    h_failed.push(failed(et("12:30"), "tool error"));
    cases.push(case("H newest failed", h.clone(), h_failed, et("12:40")).want(Failed, Some("tool error"), 8, 18));
    cases.push(case("H missed one", h, h_runs, et("13:10")).want(Missing, Some("no run at 12:30 (grace 30 min)"), 7, 18));

    for c in cases {
        let input = OutcomeInput {
            binding: &c.binding,
            runs: &c.runs,
            runs_omitted: 0,
            latest: c.latest.as_ref(),
            day: day(),
            tz: NY,
            now: c.now,
            ready_by: c.ready_by,
            device_last_seen: c.seen,
        };
        let got = evaluate(&input).unwrap().map(|s| (s.outcome, s.reason, s.runs_today, s.runs_expected));
        let want = c.want.map(|(o, r, t, e)| (o, r.map(String::from), t, e));
        assert_eq!(got, want, "{}", c.name);
    }
}

#[test]
fn entries_count_every_occurrence() {
    let b = binding(cron("*/30 9-17 * * 1-5"), 30);
    let runs = vec![
        run(et("09:00"), ScheduledRunState::Completed),
        failed(et("09:30"), "x"),
        manual(et("11:40"), ScheduledRunState::Completed),
    ];
    let input = OutcomeInput {
        binding: &b,
        runs: &runs,
        runs_omitted: 0,
        latest: None,
        day: day(),
        tz: NY,
        now: et("12:00"),
        ready_by: None,
        device_last_seen: Some(et("12:00")),
    };
    let s = evaluate(&input).unwrap().unwrap();
    let count = |o: Outcome| s.entries.iter().filter(|e| e.outcome == o).count();
    // 09:00 published, 09:30 failed, 10:00–11:00 missing, 11:30 covered by
    // the manual run, 12:00 in grace, 12:30–17:30 future.
    assert_eq!(count(Outcome::Published), 2);
    assert_eq!(count(Outcome::Failed), 1);
    assert_eq!(count(Outcome::Missing), 3);
    assert_eq!(count(Outcome::Late), 12);
    assert_eq!(s.entries.len(), 18);
    assert!(s.entries.iter().all(|e| e.expected));
    assert_eq!(s.outcome, Outcome::Published);
    assert_eq!(s.run_at, Some(et("11:40") + 5 * MINUTE_MS));
}

#[test]
fn omitted_runs_count_and_are_not_reported_missing() {
    // Every 5 minutes from midnight; the feed kept only 06:00–06:55 and
    // counted the 72 runs before.
    let b = binding(cron("*/5 * * * *"), 0);
    let runs: Vec<FeedRun> = (0..12).map(|i| run(et("06:00") + i * 5 * MINUTE_MS, ScheduledRunState::Completed)).collect();
    let input = OutcomeInput {
        binding: &b,
        runs: &runs,
        runs_omitted: 72,
        latest: None,
        day: day(),
        tz: NY,
        now: et("07:01"),
        ready_by: None,
        device_last_seen: Some(et("07:01")),
    };
    let s = evaluate(&input).unwrap().unwrap();
    assert_eq!(s.runs_today, 84);
    assert_eq!(s.entries.iter().filter(|e| e.outcome == Outcome::Missing).count(), 0);
    assert_eq!(s.entries.first().map(|e| e.at), Some(et("06:00")));
}

#[test]
fn edition_days_and_dst() {
    let hourly = binding(cron("0 * * * *"), 30);
    let date = |m, d| NaiveDate::from_ymd_opt(2026, m, d).unwrap();
    // (date, day length in hours, hourly occurrences)
    for (d, hours, expected) in [(date(12, 3), 24, 24), (date(3, 8), 23, 23), (date(11, 1), 25, 24)] {
        let (start, end) = edition_day(d, NY);
        assert_eq!((end - start) / (60 * MINUTE_MS), hours, "{d}");
        assert_eq!(expected_runs(&hourly, (start, end)).unwrap().len(), expected, "{d}");
    }
    assert_eq!(day(), (ms("2026-12-03T05:00:00Z"), ms("2026-12-04T05:00:00Z")));
    // Spring forward skips 02:30; fall back runs 01:30 once.
    let spring = edition_day(date(3, 8), NY);
    assert!(expected_runs(&binding(cron("30 2 * * *"), 30), spring).unwrap().is_empty());
    let fall = edition_day(date(11, 1), NY);
    assert_eq!(expected_runs(&binding(cron("30 1 * * *"), 30), fall).unwrap(), vec![ms("2026-11-01T05:30:00Z")]);
    // A Tokyo task on a New York day: 19:00 JST on 3 and 4 December fall at
    // 05:00 ET on the 3rd and 4th, so one lands inside.
    let tokyo = binding(Some(TaskSchedule::Cron { expression: "0 19 * * *".into(), timezone: "Asia/Tokyo".into() }), 30);
    assert_eq!(expected_runs(&tokyo, day()).unwrap(), vec![et("05:00")]);
    // Paused, deleted and schedule-less bindings expect nothing.
    for b in [
        BriefingBinding { enabled: false, ..hourly.clone() },
        BriefingBinding { deleted: true, ..hourly.clone() },
        binding(None, 30),
    ] {
        assert!(expected_runs(&b, day()).unwrap().is_empty());
    }
    assert!(expected_runs(&binding(cron("bad"), 30), day()).is_err());
}
