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

struct Fake {
    runs: Vec<ScheduledRun>,
    reports: HashMap<(String, u32), String>,
    messages: HashMap<String, String>,
}

fn make_sources<'a>(
    tasks: Vec<ScheduledTask>,
    runs: &'a dyn Fn(&str, i64) -> Vec<ScheduledRun>,
    report: &'a dyn Fn(&str, u32) -> Option<String>,
    last: &'a dyn Fn(&str) -> Option<String>,
) -> Sources<'a> {
    Sources { tasks, runs, report, last_message: last, required_actions: Vec::new() }
}

fn feed_for(fake: &Fake, binding: &BriefingBinding, previous: Option<&BriefingFeed>, state: &mut PassState) -> Option<BriefingFeed> {
    let runs = |task_id: &str, _: i64| fake.runs.iter().filter(|r| r.task_id == task_id).cloned().collect();
    let report = |id: &str, rev: u32| fake.reports.get(&(id.to_owned(), rev)).cloned();
    let last = |chat: &str| fake.messages.get(chat).cloned();
    let sources = make_sources(Vec::new(), &runs, &report, &last);
    let task_runs = (sources.runs)(&binding.task.task_id, 0);
    build_feed(
        &FeedInput {
            binding,
            scope: &space(),
            date: date(),
            day: day(),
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
        artifact: pin(task_id, 1, at + 60_000),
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
    feed_run(run_id, at, ScheduledRunState::Completed, Some(pin(task_id, 1, at + 60_000)), quiet)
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
        TaskDay { binding: q, runs: vec![completed("q", "q1", et("06:00"), true)], latest: Some(digest("q", et("06:00"), "No stalls found.", &[])) },
        TaskDay {
            binding: a,
            runs: vec![completed("a", "a1", et("05:45"), false)],
            latest: Some(digest("a", et("05:45"), "Busy day.", &[("k-vendor", "Pick a vendor"), ("k-deploy", "Approve the deploy.")])),
        },
        TaskDay { binding: f, runs: vec![f_run], latest: None },
        TaskDay { binding: p, runs: vec![], latest: None },
        TaskDay { binding: d, runs: vec![], latest: None },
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
    days.push(TaskDay { binding: binding("h", "Afternoon", "0 14 * * *"), runs: vec![], latest: None });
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
            source: AskSource::RequiredAction { work_item_id: "wi".into(), request_id: format!("rq-{n}") },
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
    let runs = |task_id: &str, before: i64| fake.runs.iter().filter(|r| r.task_id == task_id && r.created_at < before).cloned().collect();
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
    let runs = |task_id: &str, _: i64| fake.runs.iter().filter(|r| r.task_id == task_id).cloned().collect();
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
}
