//! Daily Briefing writer, assembler and sweep. All data is synthetic.
use super::*;
use mast_proto::briefing::{LinkKind, Link, ParsedAsk, ReportStatus, Retention};
use mast_proto::work_outline::limits::MAX_OP_UTF16_UNITS;
use serde_json::json;

const NY: Tz = chrono_tz::America::New_York;

fn date() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 3).unwrap()
}
/// 2026-12-03 in New York, local "HH:MM" → epoch ms.
fn et(hm: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(&format!("2026-12-03T{hm}:00-05:00")).unwrap().timestamp_millis()
}
fn day() -> (i64, i64) {
    briefing_outcome::edition_day(date(), NY)
}
fn space() -> BriefingScope {
    BriefingScope::Space { home_device_id: "dev".into(), space_id: "sp".into() }
}

fn task(id: &str, name: &str, cron: &str, output: &str) -> ScheduledTask {
    serde_json::from_value(json!({
        // Created today: yesterday has no expected runs.
        "id": id, "revision": 3, "deviceId": "dev", "createdAt": et("00:00"), "updatedAt": 0, "nextDue": null,
        "draft": {
            "name": name, "prompt": "p", "cwd": "/tmp", "spaceId": "sp",
            "config": {"harness": "claude-code", "sandbox": "workspace-write"},
            "schedule": {"type": "cron", "expression": cron, "timezone": "America/New_York"},
            "enabled": true, "graceMinutes": 30, "output": output,
        },
    }))
    .unwrap()
}

fn run(id: &str, task_id: &str, at: i64, state: &str, revision: Option<u32>) -> ScheduledRun {
    let mut value = json!({
        "id": id, "taskId": task_id, "scheduledFor": at, "createdAt": at, "finishedAt": at + 60_000,
        "manual": false, "state": state, "detail": null, "chatId": format!("chat-{id}"), "taskRevision": 3,
        "snapshot": {
            "name": "n", "prompt": "p", "cwd": "/tmp", "spaceId": "sp",
            "config": {"harness": "claude-code", "sandbox": "workspace-write"},
            "schedule": {"type": "once", "at": at}, "graceMinutes": 0,
        },
    });
    if let Some(revision) = revision {
        value["results"] = json!({"artifactId": format!("art-{task_id}"), "title": "Results", "role": "r", "revision": revision});
    }
    serde_json::from_value(value).unwrap()
}

fn binding(task_id: &str, name: &str, cron: &str) -> BriefingBinding {
    BriefingBinding {
        target: BindingTarget::Space { home_device_id: "dev".into(), space_id: "sp".into() },
        ..binding_for(&task(task_id, name, cron, "background"), &BriefingBinding {
            task: TaskRef::new("dev", task_id),
            target: BindingTarget::None,
            task_name: String::new(),
            task_space_id: None,
            schedule: None,
            grace_minutes: 0,
            enabled: false,
            deleted: false,
            output: ScheduledTaskOutput::Background,
            after: vec![],
            always_full: false,
            task_created_at: None,
            task_revision: 0,
            updated_at: 0,
        })
    }
}

fn request(id: &str, task_id: &str, text: &str) -> UserActionRequestView {
    serde_json::from_value(json!({
        "id": id, "workItemId": "wi", "text": text,
        "dedupeKey": format!("{}{id}", ScheduledRunResults::dedupe_prefix(task_id)),
        "options": [{"id": "a", "label": "Approve"}, {"id": "r", "label": "Reject"}],
        "createdAt": 1,
    }))
    .unwrap()
}

/// The store's `runs_belonging`: a manual run by when it was started, any
/// other by its occurrence.
fn belonging(runs: &[ScheduledRun], task_id: &str, from: i64, to: i64) -> Vec<ScheduledRun> {
    runs.iter().filter(|r| r.task_id == task_id && (from..to).contains(&run_time(r))).cloned().collect()
}

struct Fake {
    runs: Vec<ScheduledRun>,
    reports: HashMap<(String, u32), String>,
    messages: HashMap<String, String>,
}

fn make_sources<'a>(
    tasks: Vec<ScheduledTask>,
    runs: &'a dyn Fn(&str, i64, i64) -> Vec<ScheduledRun>,
    report: &'a dyn Fn(&str, u32) -> Option<String>,
    last: &'a dyn Fn(&str) -> Option<String>,
) -> Sources<'a> {
    Sources { tasks, runs, report, last_message: last, required_actions: Vec::new() }
}

fn feed_for(fake: &Fake, binding: &BriefingBinding, previous: Option<&BriefingFeed>, state: &mut PassState) -> Option<BriefingFeed> {
    feed_on(fake, binding, date(), previous, state)
}

fn feed_on(fake: &Fake, binding: &BriefingBinding, date: NaiveDate, previous: Option<&BriefingFeed>, state: &mut PassState) -> Option<BriefingFeed> {
    let day = briefing_outcome::edition_day(date, NY);
    let runs = |task_id: &str, from: i64, to: i64| belonging(&fake.runs, task_id, from, to);
    let report = |id: &str, rev: u32| fake.reports.get(&(id.to_owned(), rev)).cloned();
    let last = |chat: &str| fake.messages.get(chat).cloned();
    let sources = make_sources(Vec::new(), &runs, &report, &last);
    let task_runs = (sources.runs)(&binding.task.task_id, day.0, day.1);
    build_feed(
        &FeedInput {
            binding,
            scope: &space(),
            date,
            day,
            runs: &task_runs,
            headline_task: false,
            open_titles: &[],
            previous,
            now: et("09:00"),
        },
        &sources,
        state,
    )
}

#[test]
fn a_feed_pins_each_run_and_reads_the_last_message_only_for_interactive_tasks() {
    let mut fake = Fake { runs: Vec::new(), reports: HashMap::new(), messages: HashMap::new() };
    fake.runs.push(run("r0", "t1", et("05:45") - 86_400_000, "completed", Some(1)));
    fake.runs.push(run("r1", "t1", et("05:45"), "completed", Some(2)));
    fake.runs.push(run("r2", "t1", et("06:15"), "failed", None));
    fake.runs.push(run("r3", "t1", et("07:00"), "completed", None));
    fake.reports.insert(("art-t1".into(), 2), "Status: partial · Slack missing\n\nTwo PRs merged.\n\nMore below.".into());
    fake.messages.insert("chat-r3".into(), "Done: nothing to report.".into());
    let background = binding("t1", "GitHub", "45 5 * * *");
    let feed = feed_for(&fake, &background, None, &mut PassState::default()).unwrap();
    let ids: Vec<&str> = feed.runs.iter().map(|r| r.run_id.as_str()).collect();
    assert_eq!(ids, ["r1", "r2", "r3"], "yesterday's run is not on today's feed");
    let pin = feed.runs[0].artifact.as_ref().unwrap();
    assert_eq!((pin.artifact_id.as_str(), pin.revision, pin.device_id.as_str()), ("art-t1", 2, "dev"));
    let latest = feed.latest.as_ref().unwrap();
    assert_eq!((latest.artifact.revision, latest.status), (2, ReportStatus::Partial));
    // A Background task's unstamped run gets no last-message fallback.
    assert_eq!(feed.runs[2].source, ReportSource::Stamped);
    assert!(feed.runs[2].artifact.is_none());

    let interactive = BriefingBinding { output: ScheduledTaskOutput::Interactive, ..background };
    let feed = feed_for(&fake, &interactive, None, &mut PassState::default()).unwrap();
    assert_eq!(feed.runs[2].source, ReportSource::LastMessage);
    assert_eq!(feed.latest.as_ref().unwrap().artifact.artifact_id, "", "unpinned");
    assert!(!feed.runs[1].quiet, "a failed run is never quiet");

    // A settled run's last message is read once per run.
    let mut state = PassState::default();
    let first = feed_for(&fake, &interactive, None, &mut state).unwrap();
    fake.messages.clear();
    let again = feed_for(&fake, &interactive, None, &mut state).unwrap();
    assert_eq!(again.latest, first.latest);
    assert_eq!(again.runs[2].source, ReportSource::LastMessage);
    assert_eq!(feed_for(&fake, &interactive, None, &mut PassState::default()).unwrap().runs[2].source, ReportSource::Stamped);
}

/// A run belongs to its occurrence's day even when it publishes after
/// midnight: its digest stays on that day and never leaks into the next.
#[test]
fn a_run_that_publishes_after_midnight_keeps_its_digest_on_its_own_day() {
    const DAY: i64 = 86_400_000;
    let next_date = date() + Duration::days(1);
    let next_day = briefing_outcome::edition_day(next_date, NY);
    let mut late = run("r-late", "t1", et("23:50"), "completed", Some(1));
    late.finished_at = Some(et("00:10") + DAY);
    let mut fake = Fake { runs: vec![late], reports: HashMap::new(), messages: HashMap::new() };
    fake.reports.insert(("art-t1".into(), 1), "Status: complete\n\nLate night.".into());
    fake.reports.insert(("art-t1".into(), 2), "Status: complete\n\nMorning.".into());
    let b = binding("t1", "T", "50 23 * * *");
    let mut state = PassState::default();
    let on_d = feed_on(&fake, &b, date(), None, &mut state).unwrap();
    assert_eq!(on_d.latest.as_ref().unwrap().artifact.run_at, et("23:50"));
    assert!(feed_on(&fake, &b, next_date, None, &mut state).is_none());
    let headline = |t: &TaskDay| t.latest.as_ref().map(|d| d.headline.clone());

    // Just after midnight: D keeps the digest, D+1 has none yet.
    let feeds = [on_d.clone()];
    assert_eq!(headline(&task_days(vec![b.clone()], &feeds, date(), day())[0]).as_deref(), Some("Late night."));
    assert_eq!(headline(&task_days(vec![b.clone()], &feeds, next_date, next_day)[0]), None);

    // D+1's own run publishes: each day shows its own digest.
    fake.runs.push(run("r-next", "t1", et("06:00") + DAY, "completed", Some(2)));
    let on_next = feed_on(&fake, &b, next_date, None, &mut state).unwrap();
    let feeds = [on_d, on_next];
    let d = task_days(vec![b.clone()], &feeds, date(), day());
    assert_eq!(headline(&d[0]).as_deref(), Some("Late night."));
    assert_eq!(d[0].runs.iter().map(|r| r.run_id.as_str()).collect::<Vec<_>>(), ["r-late"]);
    let d1 = task_days(vec![b], &feeds, next_date, next_day);
    assert_eq!(headline(&d1[0]).as_deref(), Some("Morning."));
    assert_eq!(d1[0].runs.iter().map(|r| r.run_id.as_str()).collect::<Vec<_>>(), ["r-next"]);
}

#[test]
fn a_manual_run_files_under_the_day_it_was_started() {
    let mut manual = run("m1", "t1", et("23:00") - 86_400_000, "completed", Some(1));
    manual.manual = true;
    manual.created_at = et("08:00");
    let fake = Fake { runs: vec![manual], reports: HashMap::new(), messages: HashMap::new() };
    let feed = feed_for(&fake, &binding("t1", "T", "0 6 * * *"), None, &mut PassState::default()).unwrap();
    assert_eq!(feed.runs[0].scheduled_for, et("08:00"));
    assert!(feed.runs[0].manual);
}

/// T1: older stamped revisions can be trimmed from the artifact row. The
/// feed keeps the digest it wrote while the revision was readable.
#[test]
fn a_trimmed_revision_keeps_the_stored_digest() {
    let mut fake = Fake { runs: vec![run("r1", "t1", et("05:45"), "completed", Some(4))], reports: HashMap::new(), messages: HashMap::new() };
    fake.reports.insert(("art-t1".into(), 4), "Status: complete\n\nAll quiet.".into());
    let b = binding("t1", "T", "45 5 * * *");
    let first = feed_for(&fake, &b, None, &mut PassState::default()).unwrap();
    assert_eq!(first.latest.as_ref().unwrap().artifact.revision, 4);
    fake.reports.clear();
    let second = feed_for(&fake, &b, Some(&first), &mut PassState::default()).unwrap();
    assert_eq!(second.latest, first.latest);
    assert_eq!(second.runs, first.runs);
    // With no stored row there is nothing to fall back to.
    let bare = feed_for(&fake, &b, None, &mut PassState::default()).unwrap();
    assert!(bare.latest.is_none());
}

#[test]
fn a_busy_task_feed_fits_the_row_keeping_the_newest_runs() {
    let detail = "\u{1}\"🙂".repeat(400);
    let mut runs = Vec::new();
    for i in 0..150 {
        let mut r = run(&format!("r{i:03}"), "t1", day().0 + i * 9 * 60_000, "failed", None);
        r.detail = Some(detail.clone());
        runs.push(r);
    }
    let fake = Fake { runs, reports: HashMap::new(), messages: HashMap::new() };
    let feed = feed_for(&fake, &binding("t1", "T", "*/9 * * * *"), None, &mut PassState::default()).unwrap();
    assert!(feed.runs.len() <= limits::MAX_FEED_RUNS);
    assert_eq!(feed.runs.len() + feed.runs_omitted as usize, 150);
    assert_eq!(feed.runs.last().unwrap().run_id, "r149");
    assert!(feed.runs[0].detail.as_ref().unwrap().chars().count() <= 4 * limits::MAX_RUN_DETAIL_CHARS);
    assert!(parts_needed(&serde_json::to_string(&feed).unwrap()) <= MAX_PARTS);
    assert_ops_fit(KIND_BRIEFING_FEED, &BriefingFeed::row_key(&feed.task, date(), &space()), &feed);
}

fn assert_ops_fit<T: serde::Serialize>(kind: &str, id: &str, value: &T) {
    let mut doc = mast_doc::RegistryDoc::new("dev");
    assert!(doc.put_briefing_row(kind, id, index(&[(IX_BRIEFING, "space:sp"), (IX_DATE, "2026-12-03")]), value).unwrap());
    let mut ops = 0;
    for op in doc.pending_ops() {
        ops += 1;
        let units = mast_doc::op_utf16_units(op);
        assert!(units <= MAX_OP_UTF16_UNITS, "{}/{} is {units} units", op.kind, op.id);
    }
    assert!(ops >= 1);
    assert_eq!(doc.briefing_row::<Value>(kind, id).unwrap(), Some(serde_json::to_value(value).unwrap()));
}

/// A pin carries the time its run belongs to.
fn pin(task_id: &str, revision: u32, at: i64) -> ArtifactPin {
    ArtifactPin { artifact_id: format!("art-{task_id}"), revision, device_id: "dev".into(), run_at: at }
}

fn feed_run(id: &str, at: i64, state: ScheduledRunState, artifact: Option<ArtifactPin>, quiet: bool) -> FeedRun {
    FeedRun {
        run_id: id.into(),
        scheduled_for: at,
        finished_at: Some(at + 60_000),
        state: Some(state),
        detail: None,
        manual: false,
        quiet,
        artifact,
        source: ReportSource::Stamped,
    }
}

fn digest(task_id: &str, at: i64, headline: &str, asks: &[(&str, &str)]) -> FeedDigest {
    FeedDigest {
        artifact: pin(task_id, 1, at),
        status: ReportStatus::Complete,
        headline: headline.into(),
        asks: asks.iter().map(|(key, text)| ParsedAsk { text: (*text).into(), detail: None, key: (*key).into() }).collect(),
        body: Some(format!("{headline}\n\nbody")),
        executing_device_id: "dev".into(),
        ..Default::default()
    }
}

fn settings() -> BriefingSettings {
    BriefingSettings {
        enabled: true,
        timezone: Some("America/New_York".into()),
        headline_task_id: Some(TaskRef::new("dev", "a")),
        ..BriefingSettings::new(space())
    }
}

fn completed(task_id: &str, run_id: &str, at: i64, quiet: bool) -> FeedRun {
    feed_run(run_id, at, ScheduledRunState::Completed, Some(pin(task_id, 1, at)), quiet)
}

fn sample_days() -> Vec<TaskDay> {
    let a = binding("a", "PA summary", "45 5 * * *");
    let q = binding("q", "Watchdog", "0 6 * * *");
    let f = binding("f", "Dispatcher", "15 6 * * *");
    let p = BriefingBinding { enabled: false, ..binding("p", "Paused task", "0 7 * * *") };
    let d = BriefingBinding { deleted: true, enabled: false, ..binding("d", "Deleted", "0 7 * * *") };
    let mut f_run = feed_run("f1", et("06:15"), ScheduledRunState::Failed, None, false);
    f_run.detail = Some("work item archived".into());
    let f = BriefingBinding { after: vec![TaskRef::new("dev", "a")], ..f };
    vec![
        TaskDay { binding: q, runs: vec![completed("q", "q1", et("06:00"), true)], latest: Some(digest("q", et("06:00"), "No stalls found.", &[])), runs_omitted: 0 },
        TaskDay {
            binding: a,
            runs: vec![completed("a", "a1", et("05:45"), false)],
            latest: Some(digest("a", et("05:45"), "Busy day.", &[("k-vendor", "Pick a vendor"), ("k-deploy", "Approve the deploy.")])),
            runs_omitted: 0,
        },
        TaskDay { binding: f, runs: vec![f_run], latest: None, runs_omitted: 0 },
        TaskDay { binding: p, runs: vec![], latest: None, runs_omitted: 0 },
        TaskDay { binding: d, runs: vec![], latest: None, runs_omitted: 0 },
    ]
}

fn assemble_with(tasks: &[TaskDay], requests: &[UserActionRequestView], previous: &[BriefingEdition], now: i64) -> BriefingEdition {
    let settings = settings();
    let seen: HashMap<String, i64> = [("dev".to_owned(), now)].into();
    assemble(&AssembleInput {
        scope: &space(),
        settings: &settings,
        date: date(),
        tz: NY,
        now,
        tasks,
        device_last_seen: &seen,
        required_actions: requests,
        previous,
    })
}

#[test]
fn assembly_folds_quiet_lists_not_running_and_dedupes_asks() {
    let requests = [request("rq-1", "a", "Approve the deploy")];
    let edition = assemble_with(&sample_days(), &requests, &[], et("09:00"));
    let names: Vec<&str> = edition.sections.iter().map(|s| s.task_name.as_str()).collect();
    assert_eq!(names, ["PA summary", "Watchdog", "Dispatcher"], "headline first, then by time; deleted dropped");
    assert_eq!(edition.headline, Some(TaskRef::new("dev", "a")));
    assert_eq!(edition.quiet, [TaskRef::new("dev", "q")]);
    assert_eq!(edition.not_running.len(), 1);
    assert_eq!(edition.not_running[0].task_name, "Paused task");
    assert_eq!(edition.sections[2].outcome, Outcome::Failed);
    assert!(edition.sections[2].dependency_note.is_none(), "the upstream finished first");
    // The Required Action, then the parsed ask it does not cover.
    let keys: Vec<&str> = edition.asks.iter().map(|a| a.key.as_str()).collect();
    assert_eq!(keys, [requests[0].dedupe_key.as_deref().unwrap(), "k-vendor"]);
    assert_eq!(edition.asks[0].actions, ["Approve", "Reject"]);
    assert_eq!(edition.asks[0].card.as_deref(), Some("rq-1"));
    assert!(edition.ready);
    assert_eq!(edition.timezone, "America/New_York");
    assert_eq!(
        edition.counts,
        EditionCounts { reported: 2, failed: 1, late: 0, missing: 0, partial: 0, asks_open: 2 }
    );
    // A task with an open Required Action is never folded.
    let requests = [request("rq-2", "q", "Restart the watcher")];
    let edition = assemble_with(&sample_days(), &requests, &[], et("09:00"));
    assert!(edition.quiet.is_empty());
}

#[test]
fn a_dependency_that_finished_later_or_failed_is_noted() {
    let mut days = sample_days();
    // The dispatcher now runs at 05:30, before the summary finished.
    days[2].runs[0].scheduled_for = et("05:30");
    let edition = assemble_with(&days, &[], &[], et("09:00"));
    let dispatcher = edition.sections.iter().find(|s| s.task_name == "Dispatcher").unwrap();
    assert_eq!(dispatcher.dependency_note.as_deref(), Some("ran before PA summary finished (05:46)"));
    let mut days = sample_days();
    days[1].runs[0].state = Some(ScheduledRunState::Failed);
    days[1].latest = None;
    let edition = assemble_with(&days, &[], &[], et("09:00"));
    let dispatcher = edition.sections.iter().find(|s| s.task_name == "Dispatcher").unwrap();
    assert_eq!(dispatcher.dependency_note.as_deref(), Some("upstream failed: PA summary"));
}

#[test]
fn ready_by_defaults_to_the_latest_morning_occurrence_plus_grace() {
    let mut days = sample_days();
    days.push(TaskDay { binding: binding("h", "Afternoon", "0 14 * * *"), runs: vec![], latest: None, runs_omitted: 0 });
    let mut settings = settings();
    assert_eq!(ready_by(&settings, &days, date(), NY), Some(et("06:45")), "06:15 + 30 min; 14:00 is after noon");
    settings.ready_by_minutes = Some(7 * 60);
    assert_eq!(ready_by(&settings, &days, date(), NY), Some(et("07:00")));

    // Before ready-by with a morning task still due: not ready.
    let mut days = sample_days();
    days[2].runs.clear();
    assert!(!assemble_with(&days, &[], &[], et("06:20")).ready);
    // Past ready-by: ready, and the unsettled occurrence is Missing.
    let edition = assemble_with(&days, &[], &[], et("06:50"));
    assert!(edition.ready);
    assert_eq!(edition.counts.missing, 1);
    // Everything settled early: ready before ready-by.
    assert!(assemble_with(&sample_days(), &[], &[], et("06:30")).ready);
}

#[test]
fn ask_states_carry_forward_and_resolved_requests_stay_listed() {
    let open = request("rq-1", "a", "Approve the deploy");
    let first = assemble_with(&sample_days(), std::slice::from_ref(&open), &[], et("09:00"));
    let mut stored = first.clone();
    for ask in &mut stored.asks {
        if ask.key == "k-vendor" {
            ask.state = AskState::Dismissed { at: 5 };
        }
    }
    // The Required Action is resolved since.
    let mut resolved = open.clone();
    resolved.state = mast_proto::UserActionRequestState::Resolved;
    resolved.resolution = Some(serde_json::from_value(json!({"at": 77})).unwrap());
    let next = assemble_with(&sample_days(), &[resolved], &[stored], et("10:00"));
    let by_key: HashMap<&str, &AskState> = next.asks.iter().map(|a| (a.key.as_str(), &a.state)).collect();
    assert_eq!(by_key["k-vendor"], &AskState::Dismissed { at: 5 });
    assert_eq!(by_key[open.dedupe_key.as_deref().unwrap()], &AskState::Resolved { at: 77, by: None });
    // "Approve the deploy." is no longer covered by an open Required Action.
    assert_eq!(by_key["k-deploy"], &AskState::Open);
    assert_eq!(next.counts.asks_open, 1);
}

#[test]
fn an_edition_at_every_cap_fits_64_kb_and_the_edge_op_cap() {
    let heavy = "\"\\🙂\u{1}ab ".repeat(limits::MAX_DIGEST_BODY_BYTES / 10);
    let link = Link { text: "l".repeat(limits::MAX_LINK_TEXT_CHARS), url: format!("https://example.test/{}", "u".repeat(1_500)), kind: LinkKind::Pr };
    let ask = ParsedAsk { text: "q".repeat(limits::MAX_ASK_TEXT_CHARS), detail: Some("d".repeat(limits::MAX_ASK_DETAIL_CHARS)), key: "k".into() };
    let mut sections = Vec::new();
    for i in 0..60 {
        let mut d = digest(&format!("t{i}"), et("05:00") + i * 60_000, &"h".repeat(limits::MAX_HEADLINE_CHARS), &[]);
        d.body = Some(if i == 0 { heavy.repeat(8) } else { heavy.clone() });
        d.links = vec![link.clone(); 10];
        d.asks = (0..limits::MAX_ASKS).map(|n| ParsedAsk { key: format!("k{i}-{n}"), ..ask.clone() }).collect();
        d.coverage = Some("c".repeat(limits::MAX_COVERAGE_CHARS));
        sections.push(Section {
            task: TaskRef::new("dev", format!("t{i}")),
            task_name: "n".repeat(200),
            executing_device_id: "dev".into(),
            run_at: Some(et("05:00") + i * 60_000),
            runs_today: 1,
            runs_expected: 1,
            outcome: Outcome::Published,
            reason: Some("r".repeat(limits::MAX_RUN_DETAIL_CHARS)),
            digest: Some(d),
            dependency_note: None,
        });
    }
    let asks: Vec<EditionAsk> = (0..300)
        .map(|n| EditionAsk {
            key: format!("ra-{n}"),
            source: AskSource::RequiredAction { work_item_id: "wi".into(), request_id: format!("rq-{n}"), task: Some(TaskRef::new("dev", format!("task-{n}"))) },
            title: "t".repeat(limits::MAX_ASK_TEXT_CHARS),
            detail: Some("d".repeat(limits::MAX_ASK_DETAIL_CHARS)),
            actions: vec!["Approve".into(), "Reject".into()],
            state: if n % 3 == 0 { AskState::Dismissed { at: 1 } } else { AskState::Open },
            card: Some(format!("rq-{n}")),
        })
        .collect();
    let mut edition = BriefingEdition {
        briefing: space(),
        edition_date: date(),
        timezone: "America/New_York".into(),
        assembled_at: 1,
        ready: true,
        headline: Some(TaskRef::new("dev", "t0")),
        sections,
        quiet: vec![],
        not_running: (0..50).map(|n| NotRunning { task: TaskRef::new("dev", format!("p{n}")), task_name: "p".repeat(200) }).collect(),
        space_status: None,
        asks,
        counts: EditionCounts::default(),
        spaces: vec![],
    };
    fit_edition(&mut edition);
    assert!(edition_bytes(&edition) <= limits::MAX_EDITION_BYTES, "{} bytes", edition_bytes(&edition));
    assert_eq!(edition.sections[0].task, TaskRef::new("dev", "t0"), "sections drop from the end");
    assert!(edition.asks.iter().all(|a| a.state == AskState::Open), "settled asks go before open ones");
    assert_ops_fit(KIND_BRIEFING_EDITION, "space:sp/2026-12-03", &edition);
}

#[test]
fn retention_counts_whole_days() {
    let today = date();
    assert!(!expired(today - Duration::days(30), today, Retention::Days30));
    assert!(expired(today - Duration::days(31), today, Retention::Days30));
    assert!(expired(today - Duration::days(8), today, Retention::Days7));
    assert!(!expired(today - Duration::days(9_000), today, Retention::Forever));
}

fn host() -> (tempfile::TempDir, WorkspaceHost) {
    let dir = tempfile::tempdir().unwrap();
    let host = WorkspaceHost::open(
        std::sync::Arc::new(mast_sync::DocsStore::open(dir.path()).unwrap()),
        crate::workspace_host::WorkspaceHostConfig {
            device_id: "dev".into(),
            device_name: "Dev".into(),
            platform: "linux".into(),
            org_id: "org".into(),
            user_id: "user".into(),
            edge: None,
        },
    )
    .unwrap();
    host.set_briefing_writes(true);
    (dir, host)
}

#[tokio::test]
async fn a_pass_writes_bound_feeds_and_the_home_edition_once_and_sweeps() {
    let (_dir, ws) = host();
    let now = et("09:00");
    let mut t = task("t1", "GitHub briefing", "45 5 * * *", "background");
    let unbound = task("t2", "Not bound", "0 6 * * *", "background");
    let fake = Fake {
        runs: vec![run("r1", "t1", et("05:45"), "completed", Some(1)), run("u1", "t2", et("06:00"), "completed", None)],
        reports: [(("art-t1".to_owned(), 1), "Status: complete\n\nTwo PRs merged.".to_owned())].into(),
        messages: HashMap::new(),
    };
    let runs = |task_id: &str, from: i64, to: i64| belonging(&fake.runs, task_id, from, to);
    let report = |id: &str, rev: u32| fake.reports.get(&(id.to_owned(), rev)).cloned();
    let last = |_: &str| None;

    // The Space briefing is off: the binding is written, no feed.
    let mut s = settings();
    s.enabled = false;
    ws.put_briefing_row(KIND_BRIEFING_SETTINGS, &space().key(), BTreeMap::new(), &s).unwrap();
    let target = BindingTarget::Space { home_device_id: "dev".into(), space_id: "sp".into() };
    let written = set_binding(&ws, &t, target.clone(), vec![], false, now).unwrap();
    assert_eq!((written.task_name.as_str(), written.grace_minutes, written.enabled), ("GitHub briefing", 30, true));
    let foreign = ScheduledTask { device_id: "other".into(), ..t.clone() };
    assert!(set_binding(&ws, &foreign, target.clone(), vec![], false, now).is_err());
    // An expired edition from earlier.
    let old_date = date() - Duration::days(45);
    let old_id = BriefingEdition::row_key(&space(), old_date);
    let old = BriefingEdition { edition_date: old_date, ..assemble_with(&[], &[], &[], now) };
    ws.put_briefing_row(KIND_BRIEFING_EDITION, &old_id, index(&[(IX_BRIEFING, "space:sp"), (IX_DATE, &date_key(old_date))]), &old).unwrap();

    let mut state = PassState::default();
    let sources = make_sources(vec![t.clone(), unbound.clone()], &runs, &report, &last);
    let first = run_pass(&ws, &sources, &mut state, now);
    assert_eq!((first.bindings, first.feeds, first.editions, first.deleted), (0, 0, 0, 1));
    assert_eq!(ws.briefing_row::<BriefingEdition>(KIND_BRIEFING_EDITION, &old_id), Ok(None));

    // Turned on: one feed (today), one edition (today), nothing for t2.
    s.enabled = true;
    ws.put_briefing_row(KIND_BRIEFING_SETTINGS, &space().key(), BTreeMap::new(), &s).unwrap();
    let second = run_pass(&ws, &sources, &mut state, now);
    assert_eq!((second.bindings, second.feeds, second.editions, second.failed), (0, 1, 1, 0));
    assert_eq!(ws.briefing_row_ids(KIND_BRIEFING_BINDING, |_| true), ["dev/t1"]);
    let edition = space_edition(&ws, "sp", Some(date()), now).unwrap().unwrap();
    assert_eq!(edition.sections.len(), 1);
    assert_eq!(edition.sections[0].outcome, Outcome::Published);
    assert_eq!(edition.sections[0].digest.as_ref().unwrap().headline, "Two PRs merged.");
    assert_eq!(edition.counts.reported, 1);

    // Idle: nothing changes, nothing is written.
    let generation = ws.briefing_generation();
    let idle = run_pass(&ws, &sources, &mut state, now + 60_000);
    assert_eq!(idle, PassReport::default());
    assert_eq!(ws.briefing_generation(), generation);

    // A rename refreshes the binding; a deleted task marks it deleted and
    // drops it from the next edition.
    t.draft.name = "GitHub".into();
    let sources = make_sources(vec![t.clone()], &runs, &report, &last);
    assert_eq!(run_pass(&ws, &sources, &mut state, now).bindings, 1);
    let sources = make_sources(vec![], &runs, &report, &last);
    assert_eq!(run_pass(&ws, &sources, &mut state, now).bindings, 1);
    let binding: BriefingBinding = ws.briefing_row(KIND_BRIEFING_BINDING, "dev/t1").unwrap().unwrap();
    assert!(binding.deleted && !binding.enabled);
    // It ran today, so today's section stays.
    assert_eq!(space_edition(&ws, "sp", Some(date()), now).unwrap().unwrap().sections.len(), 1);
}

#[tokio::test]
async fn the_global_edition_is_assembled_from_global_feeds_without_storing_it() {
    let (_dir, ws) = host();
    let now = et("09:00");
    let t = task("g1", "Calendar", "0 6 * * *", "background");
    set_binding(&ws, &t, BindingTarget::Global, vec![], false, now).unwrap();
    let mut s = BriefingSettings::new(BriefingScope::Global);
    s.enabled = true;
    s.timezone = Some("America/New_York".into());
    ws.put_briefing_row(KIND_BRIEFING_SETTINGS, "global", BTreeMap::new(), &s).unwrap();
    let fake = Fake { runs: vec![run("r1", "g1", et("06:00"), "completed", Some(1))], reports: [(("art-g1".to_owned(), 1), "One meeting.".to_owned())].into(), messages: HashMap::new() };
    let runs = |task_id: &str, from: i64, to: i64| belonging(&fake.runs, task_id, from, to);
    let report = |id: &str, rev: u32| fake.reports.get(&(id.to_owned(), rev)).cloned();
    let last = |_: &str| None;
    let sources = make_sources(vec![t], &runs, &report, &last);
    let pass = run_pass(&ws, &sources, &mut PassState::default(), now);
    assert_eq!((pass.feeds, pass.editions), (1, 0), "Global is never stored");
    let edition = global_edition(&ws, Some(date()), now);
    assert_eq!(edition.briefing, BriefingScope::Global);
    assert_eq!(edition.sections.len(), 1);
    assert_eq!(edition.sections[0].task_name, "Calendar");
    assert!(ws.briefing_row_ids(KIND_BRIEFING_EDITION, |_| true).is_empty());

    // An agent sees only its own Space's sections, with the whole counts.
    let mut other = task("g2", "Other Space", "0 7 * * *", "background");
    other.draft.space_id = Some("sp-other".into());
    set_binding(&ws, &other, BindingTarget::Global, vec![], false, now).unwrap();
    let fake = Fake {
        runs: vec![run("r1", "g1", et("06:00"), "completed", Some(1)), run("r2", "g2", et("07:00"), "completed", Some(1))],
        reports: [(("art-g1".to_owned(), 1), "One meeting.".to_owned()), (("art-g2".to_owned(), 1), "Elsewhere.".to_owned())].into(),
        messages: HashMap::new(),
    };
    let runs = |task_id: &str, from: i64, to: i64| belonging(&fake.runs, task_id, from, to);
    let sources = make_sources(vec![task("g1", "Calendar", "0 6 * * *", "background"), other], &runs, &report, &last);
    run_pass(&ws, &sources, &mut PassState::default(), now);
    assert_eq!(global_edition(&ws, Some(date()), now).sections.len(), 2);
    let mine = global_edition_for_space(&ws, "sp", Some(date()), now);
    assert_eq!(mine.sections.iter().map(|s| s.task_name.as_str()).collect::<Vec<_>>(), ["Calendar"]);
    assert_eq!(mine.counts.reported, 2);
    assert!(global_edition_for_space(&ws, "sp-none", Some(date()), now).sections.is_empty());
}

/// A task that runs every 5 minutes has more runs a day than the paginated
/// history held. Yesterday's feed is rewritten after this morning's runs and
/// still counts all of yesterday; the editions count what the feeds dropped.
#[tokio::test]
async fn a_busy_task_keeps_yesterday_whole_after_this_mornings_runs() {
    const DAY: i64 = 86_400_000;
    const FIVE_MIN: i64 = 300_000;
    let (_dir, ws) = host();
    let mut t = task("t1", "Watcher", "*/5 * * * *", "background");
    t.created_at = et("00:00") - 2 * DAY;
    ws.put_briefing_row(KIND_BRIEFING_SETTINGS, &space().key(), BTreeMap::new(), &settings()).unwrap();
    let target = BindingTarget::Space { home_device_id: "dev".into(), space_id: "sp".into() };
    set_binding(&ws, &t, target, vec![], false, et("00:00")).unwrap();
    let yesterday = date() - Duration::days(1);
    let mut fake = Fake { runs: Vec::new(), reports: HashMap::new(), messages: HashMap::new() };
    for i in 0..288 {
        let at = day().0 - DAY + i * FIVE_MIN;
        fake.runs.push(run(&format!("y{i:03}"), "t1", at, "completed", Some(1)));
    }
    // Yesterday's last run is still going when the first pass looks.
    let last = fake.runs.last_mut().unwrap();
    last.state = ScheduledRunState::Running;
    last.finished_at = None;
    let report = |_: &str, _: u32| None;
    let no_message = |_: &str| None;
    let mut state = PassState::default();
    {
        let runs = |task_id: &str, from: i64, to: i64| belonging(&fake.runs, task_id, from, to);
        let sources = make_sources(vec![t.clone()], &runs, &report, &no_message);
        assert_eq!(run_pass(&ws, &sources, &mut state, et("00:01")).failed, 0);
    }
    // It settles; by 09:00 there are 109 runs today.
    let last = fake.runs.last_mut().unwrap();
    last.state = ScheduledRunState::Completed;
    last.finished_at = Some(et("00:02"));
    for i in 0..=108 {
        fake.runs.push(run(&format!("t{i:03}"), "t1", day().0 + i * FIVE_MIN, "completed", Some(1)));
    }
    let runs = |task_id: &str, from: i64, to: i64| belonging(&fake.runs, task_id, from, to);
    let sources = make_sources(vec![t.clone()], &runs, &report, &no_message);
    let pass = run_pass(&ws, &sources, &mut state, et("09:01"));
    assert_eq!((pass.feeds, pass.failed), (2, 0), "yesterday's feed is rewritten");

    let feed = |d: NaiveDate| -> BriefingFeed {
        ws.briefing_row(KIND_BRIEFING_FEED, &BriefingFeed::row_key(&TaskRef::new("dev", "t1"), d, &space())).unwrap().unwrap()
    };
    let y = feed(yesterday);
    assert_eq!(y.runs.len() + y.runs_omitted as usize, 288);
    assert_eq!(y.runs.last().unwrap().state, Some(ScheduledRunState::Completed));
    let today = feed(date());
    assert_eq!(today.runs.len() + today.runs_omitted as usize, 109);

    for (d, count) in [(yesterday, 288), (date(), 109)] {
        let edition = space_edition(&ws, "sp", Some(d), et("09:01")).unwrap().unwrap();
        assert_eq!(edition.sections.len(), 1, "{d}");
        assert_eq!(edition.sections[0].runs_today, count, "{d}");
        assert_eq!(edition.sections[0].outcome, Outcome::Published, "{d}");
        assert_eq!(edition.counts.missing, 0, "{d}: dropped runs are not missing");
    }
}

#[tokio::test]
async fn the_pass_has_work_only_with_own_bindings_or_a_home_briefing() {
    let (_dir, ws) = host();
    assert!(!has_briefing_work(&ws));
    let elsewhere = BriefingSettings { enabled: true, ..BriefingSettings::new(BriefingScope::Space { home_device_id: "other".into(), space_id: "sp2".into() }) };
    ws.put_briefing_row(KIND_BRIEFING_SETTINGS, "space:sp2", BTreeMap::new(), &elsewhere).unwrap();
    assert!(!has_briefing_work(&ws), "another device's briefing");
    ws.put_briefing_row(KIND_BRIEFING_SETTINGS, &space().key(), BTreeMap::new(), &settings()).unwrap();
    assert!(has_briefing_work(&ws), "a home briefing");

    let (_dir, ws) = host();
    set_binding(&ws, &task("t1", "T", "0 6 * * *", "background"), BindingTarget::Global, vec![], false, 0).unwrap();
    assert!(has_briefing_work(&ws), "an own binding");
}

fn device_row(id: &str, name: &str, last_seen: i64) -> mast_proto::Device {
    serde_json::from_value(json!({
        "id": id, "name": name, "platform": "linux",
        "lastSeenAt": Utc.timestamp_millis_opt(last_seen).unwrap().to_rfc3339(),
    }))
    .unwrap()
}

/// §9.6: an opted-in Space gets a Global row; an offline home shows its
/// last edition, marked; a Space left out of Global, or turned off, has no
/// row.
#[tokio::test]
async fn the_global_edition_rolls_up_opted_in_spaces() {
    let (_dir, ws) = host();
    let now = et("09:00");
    for (id, name) in [("sp", "Mast"), ("sp2", "Notes"), ("sp3", "Hidden")] {
        ws.create_space(id, "dev", &format!("/w/{id}"), Some(name.into()), false).unwrap();
    }
    ws.upsert_device_row(&device_row("home", "Desktop", now - 3_600_000));
    let remote = BriefingScope::Space { home_device_id: "home".into(), space_id: "sp2".into() };
    let mut s2 = BriefingSettings { enabled: true, ..BriefingSettings::new(remote.clone()) };
    ws.put_briefing_row(KIND_BRIEFING_SETTINGS, &remote.key(), BTreeMap::new(), &s2).unwrap();
    let old_date = date() - Duration::days(2);
    let mut old = BriefingEdition { briefing: remote.clone(), edition_date: old_date, ..assemble_with(&[], &[], &[], now) };
    old.counts.reported = 0;
    let ix = index(&[(IX_BRIEFING, "space:sp2"), (IX_DATE, &date_key(old_date))]);
    ws.put_briefing_row(KIND_BRIEFING_EDITION, &BriefingEdition::row_key(&remote, old_date), ix, &old).unwrap();
    let hidden = BriefingScope::Space { home_device_id: "dev".into(), space_id: "sp3".into() };
    let s3 = BriefingSettings { enabled: true, include_in_global: false, ..BriefingSettings::new(hidden.clone()) };
    ws.put_briefing_row(KIND_BRIEFING_SETTINGS, &hidden.key(), BTreeMap::new(), &s3).unwrap();
    ws.put_briefing_row(KIND_BRIEFING_SETTINGS, &space().key(), BTreeMap::new(), &settings()).unwrap();

    let global = global_edition(&ws, Some(date()), now);
    let rows: Vec<(&str, &str, bool, NaiveDate)> =
        global.spaces.iter().map(|r| (r.space_id.as_str(), r.space_name.as_str(), r.home_offline, r.edition_date)).collect();
    assert_eq!(rows, [("sp", "Mast", false, date()), ("sp2", "Notes", true, old_date)]);
    assert_eq!(global.spaces[0].line, "No edition yet");
    assert_eq!(global.spaces[1].home_device_name, "Desktop");
    assert!(ws.briefing_row_ids(KIND_BRIEFING_EDITION, |f| field_is(f, IX_BRIEFING, "global")).is_empty());

    // An agent in sp sees only sp's row.
    let mine = global_edition_for_space(&ws, "sp", Some(date()), now);
    assert_eq!(mine.spaces.iter().map(|r| r.space_id.as_str()).collect::<Vec<_>>(), ["sp"]);

    // Turned off: no row.
    s2.enabled = false;
    ws.put_briefing_row(KIND_BRIEFING_SETTINGS, &remote.key(), BTreeMap::new(), &s2).unwrap();
    assert_eq!(global_edition(&ws, Some(date()), now).spaces.len(), 1);
}

/// Deleting a Space removes its briefing rows and points its bindings back
/// at no briefing; editions whose settings are gone are swept by the device
/// that wrote them once past the default retention.
#[tokio::test]
async fn a_deleted_space_takes_its_briefing_rows_and_bindings_with_it() {
    let (_dir, ws) = host();
    let now = et("09:00");
    ws.create_space("sp", "dev", "/w/sp", None, false).unwrap();
    ws.create_space("sp9", "dev", "/w/sp9", None, false).unwrap();
    ws.put_briefing_row(KIND_BRIEFING_SETTINGS, &space().key(), BTreeMap::new(), &settings()).unwrap();
    let t = task("t1", "GitHub", "45 5 * * *", "background");
    let target = BindingTarget::Space { home_device_id: "dev".into(), space_id: "sp".into() };
    set_binding(&ws, &t, target, vec![], false, now).unwrap();
    let ix = |d: NaiveDate, key: &str| index(&[(IX_BRIEFING, key), (IX_DATE, &date_key(d))]);
    let edition = BriefingEdition { briefing: space(), ..assemble_with(&[], &[], &[], now) };
    ws.put_briefing_row(KIND_BRIEFING_EDITION, &BriefingEdition::row_key(&space(), date()), ix(date(), "space:sp"), &edition).unwrap();
    // sp9 never had settings: its old edition is an orphan.
    let orphan_scope = BriefingScope::Space { home_device_id: "dev".into(), space_id: "sp9".into() };
    let orphan_old = date() - Duration::days(40);
    let orphan_new = date() - Duration::days(3);
    for d in [orphan_old, orphan_new] {
        let e = BriefingEdition { briefing: orphan_scope.clone(), edition_date: d, ..edition.clone() };
        ws.put_briefing_row(KIND_BRIEFING_EDITION, &BriefingEdition::row_key(&orphan_scope, d), ix(d, "space:sp9"), &e).unwrap();
    }

    ws.delete_space("sp").unwrap();
    assert_eq!(ws.briefing_row::<BriefingSettings>(KIND_BRIEFING_SETTINGS, "space:sp"), Ok(None));
    assert!(ws.briefing_row_ids(KIND_BRIEFING_EDITION, |f| field_is(f, IX_BRIEFING, "space:sp")).is_empty());

    let fake = Fake { runs: vec![], reports: HashMap::new(), messages: HashMap::new() };
    let runs = |task_id: &str, from: i64, to: i64| belonging(&fake.runs, task_id, from, to);
    let report = |_: &str, _: u32| None;
    let last = |_: &str| None;
    let sources = make_sources(vec![t], &runs, &report, &last);
    let pass = run_pass(&ws, &sources, &mut PassState::default(), now);
    assert_eq!((pass.bindings, pass.deleted), (1, 1));
    let binding: BriefingBinding = ws.briefing_row(KIND_BRIEFING_BINDING, "dev/t1").unwrap().unwrap();
    assert_eq!(binding.target, BindingTarget::None);
    assert_eq!(
        ws.briefing_row_ids(KIND_BRIEFING_EDITION, |_| true),
        [BriefingEdition::row_key(&orphan_scope, orphan_new)]
    );
}

/// The `Briefing` RPC: settings default until stored, a binding exists only
/// after an explicit `setBinding` on the task's own device, and bad input is
/// refused.
#[tokio::test]
async fn the_briefing_rpc_reads_and_writes_settings_and_bindings() {
    let (_dir, ws) = host();
    let now = et("09:00");
    ws.create_space("sp", "dev", "/w/sp", None, false).unwrap();
    let t = task("t1", "GitHub", "45 5 * * *", "background");
    let tasks = || Ok(vec![t.clone()]);
    let call = |request: serde_json::Value| handle_request(&ws, &tasks, serde_json::from_value(request).unwrap(), now);

    let read = call(json!({"action": "settings", "briefing": "space:sp"})).unwrap();
    assert_eq!(read["stored"], json!(false));
    assert_eq!(read["settings"]["scope"]["homeDeviceId"], json!("dev"));
    assert_eq!(read["settings"]["enabled"], json!(false));
    assert!(call(json!({"action": "settings", "briefing": "space:nope"})).is_err());
    assert!(call(json!({"action": "settings", "briefing": "bogus"})).is_err());
    assert_eq!(call(json!({"action": "bindings"})).unwrap()["bindings"], json!([]), "nothing is bound implicitly");

    let mut settings = serde_json::from_value::<BriefingSettings>(read["settings"].clone()).unwrap();
    settings.enabled = true;
    settings.include_space_status = true;
    let stored = call(json!({"action": "setSettings", "settings": settings})).unwrap();
    assert_eq!((stored["stored"].clone(), stored["settings"]["updatedAt"].clone()), (json!(true), json!(now)));
    let back: BriefingSettings = ws.briefing_row(KIND_BRIEFING_SETTINGS, "space:sp").unwrap().unwrap();
    assert!(back.enabled && back.include_space_status);
    let bad_zone = BriefingSettings { timezone: Some("Mars/Base".into()), ..back.clone() };
    assert!(call(json!({"action": "setSettings", "settings": bad_zone})).is_err());
    let bad_ready = BriefingSettings { ready_by_minutes: Some(1440), ..back.clone() };
    assert!(call(json!({"action": "setSettings", "settings": bad_ready})).is_err());
    let no_space = BriefingSettings::new(BriefingScope::Space { home_device_id: "dev".into(), space_id: "gone".into() });
    assert!(call(json!({"action": "setSettings", "settings": no_space})).is_err());
    let unknown_home = BriefingSettings::new(BriefingScope::Space { home_device_id: "ghost".into(), space_id: "sp".into() });
    let refused = call(json!({"action": "setSettings", "settings": unknown_home})).unwrap_err();
    assert!(refused.contains("no registered device"), "{refused}");

    let target = json!({"kind": "space", "homeDeviceId": "dev", "spaceId": "sp"});
    let bound = call(json!({"action": "setBinding", "taskId": "t1", "target": target})).unwrap();
    assert_eq!(bound["taskName"], json!("GitHub"));
    assert!(call(json!({"action": "setBinding", "taskId": "t9", "target": target})).is_err());
    let missing = json!({"kind": "space", "homeDeviceId": "dev", "spaceId": "gone"});
    assert!(call(json!({"action": "setBinding", "taskId": "t1", "target": missing})).is_err());
    let listed = call(json!({"action": "bindings", "briefing": "space:sp"})).unwrap();
    assert_eq!(listed["bindings"].as_array().unwrap().len(), 1);
    assert_eq!(call(json!({"action": "bindings", "briefing": "global"})).unwrap()["bindings"], json!([]));

    // Unbinding keeps the row, pointing at no briefing.
    call(json!({"action": "setBinding", "taskId": "t1"})).unwrap();
    let binding: BriefingBinding = ws.briefing_row(KIND_BRIEFING_BINDING, "dev/t1").unwrap().unwrap();
    assert_eq!(binding.target, BindingTarget::None);
}

/// Until `briefing-v1` is advertised, nothing writes briefing rows: the RPC
/// refuses settings and bindings, a pass writes and sweeps nothing, and
/// reads still answer.
#[tokio::test]
async fn briefing_writes_are_refused_until_briefing_v1_is_advertised() {
    use mast_proto::briefing::BriefingRequest;
    use crate::workspace_host::BRIEFING_NOT_ENABLED;
    let (_dir, ws) = host();
    ws.set_briefing_writes(false);
    let now = et("09:00");
    let tasks = || -> Result<Vec<ScheduledTask>, String> { Ok(vec![]) };
    let settings = BriefingSettings::new(BriefingScope::Global);
    let refused = handle_request(&ws, &tasks, BriefingRequest::SetSettings { settings: settings.clone() }, now);
    assert_eq!(refused.unwrap_err(), BRIEFING_NOT_ENABLED);
    let refused = handle_request(
        &ws,
        &tasks,
        BriefingRequest::SetBinding { task_id: "t1".into(), target: BindingTarget::None, after: vec![], always_full: false },
        now,
    );
    assert_eq!(refused.unwrap_err(), BRIEFING_NOT_ENABLED);
    assert_eq!(ws.put_briefing_row(KIND_BRIEFING_SETTINGS, "global", BTreeMap::new(), &settings).unwrap_err(), BRIEFING_NOT_ENABLED);
    assert!(handle_request(&ws, &tasks, BriefingRequest::Settings { briefing: "global".into() }, now).is_ok());
    assert!(handle_request(&ws, &tasks, BriefingRequest::Bindings { briefing: None }, now).is_ok());

    // A row written while enabled is neither swept nor deleted once off.
    ws.set_briefing_writes(true);
    ws.put_briefing_row(KIND_BRIEFING_SETTINGS, "global", BTreeMap::new(), &settings).unwrap();
    ws.set_briefing_writes(false);
    assert!(!ws.delete_briefing_row(KIND_BRIEFING_SETTINGS, "global"));
    let before = ws.briefing_generation();
    let runs = |_: &str, _: i64, _: i64| -> Vec<ScheduledRun> { Vec::new() };
    let report = |_: &str, _: u32| -> Option<String> { None };
    let last = |_: &str| -> Option<String> { None };
    let sources = make_sources(vec![], &runs, &report, &last);
    let mut state = PassState::default();
    assert_eq!(run_pass(&ws, &sources, &mut state, now + 2 * RETENTION_EVERY_MS), PassReport::default());
    assert_eq!(ws.briefing_generation(), before);
    assert!(ws.briefing_row::<BriefingSettings>(KIND_BRIEFING_SETTINGS, "global").unwrap().is_some());
}

#[test]
fn an_edition_with_only_a_space_status_section_is_written() {
    let now = et("09:00");
    let mut edition = assemble_with(&[], &[], &[], now);
    assert!(!has_content(&edition));
    edition.space_status =
        Some(mast_proto::briefing::SpaceStatusSection { artifact: None, summary: "1 managed project; no status record yet".into(), project_lines: vec![] });
    assert!(has_content(&edition));
}

/// The Briefing page's `edition` read: a Space's stored edition with its
/// sections' runs (dropped runs counted, with the times they most likely
/// had) and the picker's days; Global is assembled here. It answers while
/// writes are off.
#[tokio::test]
async fn the_edition_read_returns_the_edition_its_runs_and_days() {
    use mast_proto::briefing::{BriefingEditionReply, BriefingRequest, DayTone};
    let (_dir, ws) = host();
    let now = et("23:55");
    ws.create_space("sp", "dev", "/w/sp", None, false).unwrap();
    ws.put_briefing_row(KIND_BRIEFING_SETTINGS, &space().key(), BTreeMap::new(), &settings()).unwrap();
    // Every 10 minutes: 144 occurrences, the newest 96 kept.
    let b = binding("w", "Watchdog", "*/10 * * * *");
    ws.put_briefing_row(KIND_BRIEFING_BINDING, &b.task.key(), index(&[(IX_BRIEFING, "space:sp")]), &b).unwrap();
    let start = et("08:00");
    let runs: Vec<FeedRun> = (0..96).map(|i| completed("w", &format!("w{i}"), start + i * 600_000, true)).collect();
    let feed = BriefingFeed {
        task: b.task.clone(),
        briefing: space(),
        edition_date: date(),
        runs,
        runs_omitted: 48,
        latest: Some(digest("w", et("23:50"), "No stalled workers.", &[])),
        updated_at: now,
    };
    let feed_id = BriefingFeed::row_key(&b.task, date(), &space());
    let day_key = date_key(date());
    ws.put_briefing_row(KIND_BRIEFING_FEED, &feed_id, index(&[(IX_BRIEFING, "space:sp"), (IX_DATE, &day_key)]), &feed).unwrap();
    let tasks = vec![TaskDay { binding: b.clone(), runs: feed.runs.clone(), latest: feed.latest.clone(), runs_omitted: 48 }];
    let edition = assemble_with(&tasks, &[], &[], now);
    let id = BriefingEdition::row_key(&space(), date());
    ws.put_briefing_row(KIND_BRIEFING_EDITION, &id, index(&[(IX_BRIEFING, "space:sp"), (IX_DATE, &day_key)]), &edition).unwrap();
    let yesterday = date() - Duration::days(1);
    let mut failed = BriefingEdition { edition_date: yesterday, ..edition.clone() };
    failed.counts.failed = 1;
    ws.put_briefing_row(
        KIND_BRIEFING_EDITION,
        &BriefingEdition::row_key(&space(), yesterday),
        index(&[(IX_BRIEFING, "space:sp"), (IX_DATE, &date_key(yesterday))]),
        &failed,
    )
    .unwrap();

    ws.set_briefing_writes(false);
    let no_tasks = || -> Result<Vec<ScheduledTask>, String> { Ok(vec![]) };
    let read = |briefing: &str, date: Option<NaiveDate>| -> Result<BriefingEditionReply, String> {
        let value = handle_request(&ws, &no_tasks, BriefingRequest::Edition { briefing: briefing.into(), date }, now)?;
        Ok(serde_json::from_value(value).unwrap())
    };
    let reply = read("space:sp", None).unwrap();
    assert_eq!(reply.date, date());
    assert!(!reply.writes_enabled);
    assert_eq!(reply.edition.as_ref().unwrap().sections.len(), 1);
    let runs = &reply.runs[0];
    assert_eq!((runs.runs.len(), runs.runs_omitted), (96, 48));
    assert_eq!((runs.omitted_from, runs.omitted_to), (Some(et("00:00")), Some(et("07:50"))));
    assert_eq!(
        reply.dates.iter().map(|d| (d.date, d.tone)).collect::<Vec<_>>(),
        vec![(date(), DayTone::Ok), (yesterday, DayTone::Failed)]
    );
    // A day with nothing stored.
    let empty = read("space:sp", Some(date() - Duration::days(5))).unwrap();
    assert!(empty.edition.is_none() && empty.runs.is_empty());
    // Global is assembled here and rolls up the Space.
    let global = read("global", Some(date())).unwrap();
    let spaces = &global.edition.unwrap().spaces;
    assert_eq!(spaces.iter().map(|s| s.space_id.as_str()).collect::<Vec<_>>(), vec!["sp"]);
    assert!(global.dates.iter().any(|d| d.date == date()));
    assert!(read("space:nope", None).is_err());
}

#[test]
fn omitted_runs_are_dated_only_when_the_schedule_accounts_for_them() {
    let b = binding("w", "Watchdog", "*/10 * * * *");
    let kept = vec![completed("w", "w1", et("08:00"), true)];
    let task = |runs_omitted| TaskDay { binding: b.clone(), runs: kept.clone(), latest: None, runs_omitted };
    assert_eq!(omitted_range(&task(0), day()), (None, None));
    assert_eq!(omitted_range(&task(3), day()), (Some(et("07:30")), Some(et("07:50"))));
    // More dropped runs than the schedule has before 08:00 (manual runs).
    assert_eq!(omitted_range(&task(49), day()), (None, None));
}
