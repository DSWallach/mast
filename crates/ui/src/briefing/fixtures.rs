//! Fixture editions in the shape of the P3 mockups, for the preview screens
//! and the view tests. No engine involved.

use chrono::{NaiveDate, TimeZone};
use chrono_tz::Tz;
use mast_proto::ScheduledRunState;
use mast_proto::briefing::{
    ArtifactPin, AskSource, AskState, BriefingEdition, BriefingEditionReply, BriefingScope, DayTone, EditionAsk,
    EditionCounts, EditionDay, FeedDigest, FeedRun, GlobalSpaceRow, Link, LinkKind, NotRunning, Outcome, ReportSource,
    ReportStatus, Section, SectionRuns, SpaceStatusSection, TaskRef,
};

pub const TZ: &str = "America/New_York";
pub const LAPTOP: &str = "dev-laptop";
pub const MACBOOK: &str = "dev-macbook";
pub const DESKTOP: &str = "dev-desktop";
pub const MAST_SPACE: &str = "sp-mast";

pub fn day() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 3).unwrap()
}

/// Epoch ms of `hh:mm` on `date` in [`TZ`].
pub fn at(date: NaiveDate, hh: u32, mm: u32) -> i64 {
    let tz: Tz = TZ.parse().unwrap();
    tz.from_local_datetime(&date.and_hms_opt(hh, mm, 0).unwrap()).single().unwrap().timestamp_millis()
}

fn pin(id: &str, revision: u32, device: &str, run_at: i64) -> ArtifactPin {
    ArtifactPin { artifact_id: id.into(), revision, device_id: device.into(), run_at }
}

fn digest(id: &str, revision: u32, device: &str, run_at: i64, headline: &str, body: &str, links: Vec<Link>) -> FeedDigest {
    FeedDigest {
        artifact: pin(id, revision, device, run_at),
        status: ReportStatus::Complete,
        coverage: None,
        headline: headline.into(),
        asks: vec![],
        links,
        body: Some(body.into()),
        body_truncated: false,
        executing_device_id: device.into(),
    }
}

fn link(text: &str, url: &str) -> Link {
    Link { text: text.into(), url: url.into(), kind: LinkKind::Other }
}

#[allow(clippy::too_many_arguments)]
fn section(task: &str, device: &str, name: &str, run_at: i64, runs: u16, outcome: Outcome, reason: Option<&str>, digest: Option<FeedDigest>) -> Section {
    Section {
        task: TaskRef::new(device, task),
        task_name: name.into(),
        executing_device_id: device.into(),
        run_at: Some(run_at),
        runs_today: runs,
        runs_expected: runs,
        outcome,
        reason: reason.map(str::to_owned),
        digest,
        dependency_note: None,
    }
}

fn run(id: &str, at: i64, state: ScheduledRunState, detail: Option<&str>, quiet: bool) -> FeedRun {
    FeedRun {
        run_id: id.into(),
        scheduled_for: at,
        finished_at: Some(at + 60_000),
        state: Some(state),
        detail: detail.map(str::to_owned),
        manual: false,
        quiet,
        artifact: None,
        source: ReportSource::Stamped,
    }
}

fn ask(key: &str, title: &str, detail: Option<&str>, source: AskSource, actions: &[&str], card: Option<&str>) -> EditionAsk {
    EditionAsk {
        key: key.into(),
        source,
        title: title.into(),
        detail: detail.map(str::to_owned),
        actions: actions.iter().map(|a| (*a).to_owned()).collect(),
        state: AskState::Open,
        card: card.map(str::to_owned),
    }
}

fn days() -> Vec<EditionDay> {
    let d = day();
    vec![
        EditionDay { date: d, tone: DayTone::Partial },
        EditionDay { date: d.pred_opt().unwrap(), tone: DayTone::Failed },
        EditionDay { date: d.pred_opt().unwrap().pred_opt().unwrap(), tone: DayTone::Ok },
    ]
}

/// The Global roll-up page (mockup 1 A).
pub fn global() -> BriefingEditionReply {
    let d = day();
    let calendar = section(
        "calendar",
        LAPTOP,
        "Personal calendar sync",
        at(d, 6, 0),
        1,
        Outcome::Published,
        None,
        Some(digest(
            "art-cal",
            41,
            LAPTOP,
            at(d, 6, 0),
            "4 events today; nothing overlaps.",
            "09:30 Standup · 12:00 Lunch with Sam · 15:00 1:1 · 18:30 Gym",
            vec![link("Calendar", "https://calendar.example.test/today"), link("Gym booking", "https://gym.example.test/b/1")],
        )),
    );
    let asks = vec![
        ask(
            "p3-mockups",
            "Approve the Daily Briefing P3 mockups",
            Some("The P3 UI waits on your sign-off (D-79)."),
            AskSource::RequiredAction { work_item_id: "wi-1".into(), request_id: "ra-1".into(), task: None },
            &["Open"],
            Some("ra-1"),
        ),
        ask(
            "codespaces",
            "Codespaces dispatcher published nothing at 05:15 ET",
            Some("It started before the GitHub briefing had finished."),
            AskSource::RequiredAction { work_item_id: "wi-2".into(), request_id: "ra-2".into(), task: None },
            &["Open run"],
            Some("ra-2"),
        ),
        ask(
            "q1-freeze",
            "Reply to the platform team about the Q1 freeze date",
            None,
            AskSource::Parsed { task: TaskRef::new(MACBOOK, "pa-summary") },
            &["Make a card"],
            None,
        ),
        ask("extra-1", "Review the token report", None, AskSource::Unknown, &[], None),
        ask("extra-2", "Rotate the staging key", None, AskSource::Unknown, &[], None),
    ];
    let space = |id: &str, name: &str, device: &str, device_name: &str, line: &str, counts: EditionCounts, asks: usize, offline: bool, date: NaiveDate| GlobalSpaceRow {
        space_id: id.into(),
        space_name: name.into(),
        home_device_id: device.into(),
        home_device_name: device_name.into(),
        edition_date: date,
        line: line.into(),
        ask_keys: (0..asks).map(|i| format!("{id}-{i}")).collect(),
        counts,
        home_offline: offline,
    };
    let edition = BriefingEdition {
        briefing: BriefingScope::Global,
        edition_date: d,
        timezone: TZ.into(),
        assembled_at: at(d, 7, 5),
        ready: true,
        headline: None,
        sections: vec![calendar],
        quiet: vec![],
        not_running: vec![],
        space_status: None,
        asks,
        counts: EditionCounts { reported: 1, asks_open: 5, ..Default::default() },
        spaces: vec![
            space(MAST_SPACE, "Mast", LAPTOP, "laptop", "Space status: Daily Briefing waits on the P3 sign-off. Watchdog quiet.", EditionCounts { reported: 4, failed: 1, ..Default::default() }, 2, false, d),
            space("sp-personal", "Personal", DESKTOP, "Desktop", "2 of 2 reported", EditionCounts { reported: 2, ..Default::default() }, 0, true, d.pred_opt().unwrap()),
            space("sp-work", "Work", MACBOOK, "MacBook", "Three PRs wait on your review; the Q1 freeze date needs a reply.", EditionCounts { reported: 4, late: 1, ..Default::default() }, 3, false, d),
        ],
    };
    BriefingEditionReply { briefing: "global".into(), date: d, edition: Some(edition), runs: vec![], dates: days(), writes_enabled: false }
}

/// The Overnight watchdog's 144 runs, 96 kept: 48 dropped (00:00–07:50),
/// two failures at 14:10 and 14:20, the rest quiet.
pub fn watchdog_runs(date: NaiveDate) -> SectionRuns {
    let runs = (0..96)
        .map(|i| {
            let minute = 8 * 60 + i * 10;
            let at = at(date, minute / 60, minute % 60);
            match minute {
                850 => run("r-1410", at, ScheduledRunState::Failed, Some("stalled worker on slot b; restart failed"), false),
                860 => run("r-1420", at, ScheduledRunState::Failed, Some("published nothing"), false),
                _ => run(&format!("r-{minute}"), at, ScheduledRunState::Completed, None, true),
            }
        })
        .collect();
    SectionRuns {
        task: TaskRef::new(LAPTOP, "watchdog"),
        runs,
        runs_omitted: 48,
        omitted_from: Some(at(date, 0, 0)),
        omitted_to: Some(at(date, 7, 50)),
    }
}

/// The Mast Space page (mockup 1 A, right) with the watchdog's feed over
/// 96 runs (mockup 2 A) and two quiet tasks (mockup 3 A).
pub fn space() -> BriefingEditionReply {
    let d = day();
    let cleanup = section(
        "cleanup",
        LAPTOP,
        "Desktop build cleanup",
        at(d, 3, 0),
        1,
        Outcome::Failed,
        Some("Failed: the run's work item was archived or deleted."),
        None,
    );
    let nudger = section(
        "nudger",
        LAPTOP,
        "Build-queue nudger",
        at(d, 6, 30),
        1,
        Outcome::Published,
        None,
        Some(digest(
            "art-nudge",
            7,
            LAPTOP,
            at(d, 6, 30),
            "Nudged 2 stuck builds; both finished.",
            "Nudged remote-cargo slots **b** and `d`; <b>both</b> builds completed by 06:41 (<code>cargo nextest</code>). See [the queue](https://ci.internal.example/queue).",
            vec![
                link("github.com/acme/api", "https://github.com/acme/api/pull/4182"),
                link("intranet status", "https://intranet.acme.test/status"),
                link("github.com login", "https://github.com@evil.test/login"),
            ],
        )),
    );
    let mut watchdog = section(
        "watchdog",
        LAPTOP,
        "Overnight watchdog",
        at(d, 23, 50),
        144,
        Outcome::Published,
        None,
        Some(digest("art-watch", 312, LAPTOP, at(d, 23, 50), "2 stalls at 14:10 and 14:20; the rest were quiet.", "Newest result (23:50): no stalled workers.", vec![])),
    );
    watchdog.runs_expected = 144;
    let quiet_watch = section(
        "quiet-watch",
        LAPTOP,
        "Codespace watcher",
        at(d, 6, 50),
        42,
        Outcome::Published,
        None,
        Some(digest("art-cw", 1180, LAPTOP, at(d, 6, 50), "No stalls found.", "No stalls found.", vec![])),
    );
    let smoke = section(
        "smoke",
        MACBOOK,
        "Scheduler smoke test",
        at(d, 4, 0),
        1,
        Outcome::Published,
        None,
        Some(digest("art-smoke", 3, MACBOOK, at(d, 4, 0), "Passed.", "Passed.", vec![])),
    );
    let scope = BriefingScope::Space { home_device_id: LAPTOP.into(), space_id: MAST_SPACE.into() };
    let edition = BriefingEdition {
        briefing: scope,
        edition_date: d,
        timezone: TZ.into(),
        assembled_at: at(d, 7, 5),
        ready: true,
        headline: None,
        sections: vec![cleanup, nudger, watchdog, quiet_watch.clone(), smoke.clone()],
        quiet: vec![quiet_watch.task.clone(), smoke.task.clone()],
        not_running: vec![NotRunning { task: TaskRef::new(LAPTOP, "notes"), task_name: "Weekly release notes".into() }],
        space_status: Some(SpaceStatusSection {
            artifact: Some(pin("art-status", 12, LAPTOP, at(d, 6, 0))),
            summary: "Daily Briefing waits on the P3 sign-off. Watchdog quiet.".into(),
            project_lines: vec![
                "Daily Briefing · review · 14/18 done · 1 open action".into(),
                "UI overhaul · building · 22/30 done".into(),
            ],
        }),
        asks: vec![
            ask(
                "p3-mockups",
                "Approve the Daily Briefing P3 mockups",
                None,
                AskSource::RequiredAction { work_item_id: "wi-1".into(), request_id: "ra-1".into(), task: None },
                &["Open"],
                Some("ra-1"),
            ),
            ask(
                "cleanup",
                "Desktop build cleanup failed: work item archived or deleted",
                None,
                AskSource::Parsed { task: TaskRef::new(LAPTOP, "cleanup") },
                &["Fix in editor"],
                None,
            ),
        ],
        counts: EditionCounts { reported: 4, failed: 1, asks_open: 2, ..Default::default() },
        spaces: vec![],
    };
    let one = |task: &str, device: &str, at: i64| SectionRuns {
        task: TaskRef::new(device, task),
        runs: vec![run(&format!("{task}-1"), at, ScheduledRunState::Completed, None, true)],
        runs_omitted: 0,
        omitted_from: None,
        omitted_to: None,
    };
    let quiet_runs = SectionRuns {
        task: TaskRef::new(LAPTOP, "quiet-watch"),
        runs: (0..42).map(|i| run(&format!("cw-{i}"), at(d, 0, 0) + i64::from(i) * 600_000, ScheduledRunState::Completed, None, true)).collect(),
        runs_omitted: 0,
        omitted_from: None,
        omitted_to: None,
    };
    BriefingEditionReply {
        briefing: format!("space:{MAST_SPACE}"),
        date: d,
        edition: Some(edition),
        runs: vec![
            SectionRuns {
                runs: vec![run("cleanup-1", at(d, 3, 0), ScheduledRunState::Failed, Some("The scheduler could not publish: work item archived or deleted."), false)],
                ..one("cleanup", LAPTOP, 0)
            },
            one("nudger", LAPTOP, at(d, 6, 30)),
            watchdog_runs(d),
            quiet_runs,
            one("smoke", MACBOOK, at(d, 4, 0)),
        ],
        dates: days(),
        writes_enabled: false,
    }
}
