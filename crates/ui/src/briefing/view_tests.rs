use super::*;
use crate::briefing::fixtures;

fn names(id: &str) -> Option<String> {
    Some(
        match id {
            fixtures::LAPTOP => "laptop",
            fixtures::MACBOOK => "MacBook",
            fixtures::DESKTOP => "Desktop",
            _ => return None,
        }
        .to_owned(),
    )
}

fn ctx<'a>(device_name: &'a dyn Fn(&str) -> Option<String>, space: Option<&'a str>) -> ViewContext<'a> {
    ViewContext { device_name, first_name: Some("David"), hour: 7, space_name: space }
}

#[test]
fn the_greeting_follows_the_hour_at_each_boundary() {
    for (hour, want) in [
        (4, "Good evening"),
        (5, "Good morning"),
        (11, "Good morning"),
        (12, "Good afternoon"),
        (16, "Good afternoon"),
        (17, "Good evening"),
        (23, "Good evening"),
        (0, "Good evening"),
    ] {
        assert_eq!(greeting(hour), want, "hour {hour}");
    }
    // 04:59 → 05:00, 11:59 → 12:00, 16:59 → 17:00, 23:00 → 05:00 next day.
    assert_eq!(ms_until_greeting_changes(4, 59, 0), 60_000);
    assert_eq!(ms_until_greeting_changes(11, 59, 30), 30_000);
    assert_eq!(ms_until_greeting_changes(16, 0, 0), 3_600_000);
    assert_eq!(ms_until_greeting_changes(23, 0, 0), 6 * 3_600_000);
    assert_eq!(ms_until_greeting_changes(17, 0, 0), 12 * 3_600_000);
}

#[test]
fn every_outcome_has_a_badge() {
    let cases = [
        (Outcome::Published, None, Tone::Ok, "Reported"),
        (Outcome::Published, Some(ReportStatus::Partial), Tone::Partial, "Partial"),
        (Outcome::Published, Some(ReportStatus::Blocked), Tone::Failed, "Blocked"),
        (Outcome::Partial, None, Tone::Partial, "Partial"),
        (Outcome::Blocked, None, Tone::Failed, "Blocked"),
        (Outcome::Failed, None, Tone::Failed, "Failed"),
        (Outcome::Late, None, Tone::Waiting, "Late"),
        (Outcome::Missing, None, Tone::Failed, "Missing"),
        (Outcome::Skipped, None, Tone::Muted, "Skipped"),
        (Outcome::Paused, None, Tone::Muted, "Paused"),
        (Outcome::ExecutingDeviceOffline, None, Tone::Waiting, "Device offline"),
        (Outcome::NotDue, None, Tone::Muted, "Not due"),
        (Outcome::Unknown, None, Tone::Muted, "Unknown"),
    ];
    for (outcome, status, tone, word) in cases {
        assert_eq!(badge(outcome, status), Badge { tone, word }, "{outcome:?}");
    }
}

#[test]
fn the_global_page_rolls_up_spaces_asks_and_global_tasks() {
    let device_name = names;
    let view = edition_view(&fixtures::global(), &ctx(&device_name, None));
    assert!(view.global);
    assert_eq!(view.kicker, "Daily briefing \u{b7} Thursday 3 December");
    assert_eq!(view.greeting, "Good morning, David.");
    assert_eq!(view.need_line, "5 things need you.");
    assert_eq!(view.summary, "3 Spaces and 1 global task. 11 tasks reported \u{b7} 1 failed \u{b7} 1 late.");
    assert_eq!(view.asks.len(), ASKS_SHOWN);
    assert_eq!(view.more_asks, 2);
    assert!(view.asks[2].soft, "a parsed ask is soft");
    assert!(!view.asks[0].soft);
    assert_eq!(view.spaces.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["Mast", "Personal", "Work"]);
    let personal = &view.spaces[1];
    assert_eq!(
        personal.offline_note.as_deref(),
        Some("Desktop is offline. Showing Wed 2 Dec; today's edition hasn't been put together yet.")
    );
    assert_eq!(view.spaces[0].chips, ["1 failed", "2 asks"]);
    assert_eq!(view.sections.len(), 1);
    assert_eq!(view.sections[0].chips, ["2 links"]);
    // Global sections show the executing device: there's no home device.
    assert_eq!(view.sections[0].device.as_deref(), Some("laptop"));
    assert!(view.space_status.is_none());
}

#[test]
fn the_space_page_lists_tasks_quiet_and_not_running() {
    let device_name = names;
    let view = edition_view(&fixtures::space(), &ctx(&device_name, Some("Mast")));
    assert!(!view.global);
    assert_eq!(view.kicker, "Mast \u{b7} laptop \u{b7} Thursday 3 December");
    assert_eq!(view.need_line, "2 things need you.");
    assert_eq!(view.summary, "4 of 5 tasks reported \u{b7} 1 failed \u{b7} assembled 07:05 on laptop.");
    assert_eq!(view.sections.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["Desktop build cleanup", "Build-queue nudger", "Overnight watchdog"]);
    let cleanup = &view.sections[0];
    assert_eq!(cleanup.badge.tone, Tone::Failed);
    assert_eq!(cleanup.headline, "Failed: the run's work item was archived or deleted.");
    assert_eq!(cleanup.device, None, "the home device isn't named");
    assert_eq!(cleanup.chips, ["1 failed", "1 ask"]);
    assert_eq!(view.sections[1].provenance.as_deref(), Some("rev 7 \u{b7} 06:30 \u{b7} laptop"));
    assert_eq!(view.sections[2].chips, ["144 runs", "2 failed"]);
    let quiet = view.quiet.as_ref().unwrap();
    assert_eq!(quiet.line, "Codespace watcher \u{b7} 42 runs \u{b7} no stalls found \u{b7} Scheduler smoke test \u{b7} 1 run \u{b7} passed");
    assert_eq!(quiet.compact_line, "2 tasks");
    assert_eq!(quiet.sections[1].device.as_deref(), Some("MacBook"));
    assert_eq!(view.not_running, ["Weekly release notes \u{b7} paused"]);
    assert!(matches!(view.space_status, Some(SpaceStatusView::Normal { .. })));
}

#[test]
fn a_feed_over_96_runs_starts_with_the_gap_row() {
    let runs = fixtures::watchdog_runs(fixtures::day());
    let list = run_list("k", &runs, zone(fixtures::TZ), "laptop");
    let gap = list.gap.as_ref().unwrap();
    assert_eq!(gap.title, "48 earlier runs (00:00\u{2013}07:50) aren't listed.");
    assert_eq!(gap.lines[0], "The briefing keeps the newest 96 runs a day.");
    assert_eq!(gap.lines[1], "Their outcomes aren't known here, and those times are never shown as Missing.");
    assert_eq!(gap.history, "Run history on laptop");
    assert_eq!(list.footer.as_deref(), Some("96 listed + 48 not listed = 144 runs"));
    // Quiet stretches fold; both failures are listed; nothing reads Missing.
    let shape: Vec<String> = list
        .entries
        .iter()
        .map(|e| match e {
            RunEntry::Quiet { range, count, .. } => format!("{range} \u{b7} {count} quiet runs"),
            RunEntry::Run(run) => format!("{} {}", run.time, run.state.unwrap_or("")),
        })
        .collect();
    assert_eq!(
        shape,
        ["08:00\u{2013}14:00 \u{b7} 37 quiet runs", "14:10 Failed", "14:20 Failed", "14:30\u{2013}23:50 \u{b7} 57 quiet runs"]
    );
    assert!(list.entries.iter().all(|e| !matches!(e, RunEntry::Run(r) if r.state == Some("Missing"))));
}

#[test]
fn the_gap_leaves_out_a_range_it_cant_know() {
    let mut runs = fixtures::watchdog_runs(fixtures::day());
    runs.omitted_from = None;
    runs.omitted_to = None;
    let list = run_list("k", &runs, zone(fixtures::TZ), "laptop");
    assert_eq!(list.gap.unwrap().title, "48 earlier runs aren't listed.");
    runs.runs_omitted = 0;
    let list = run_list("k", &runs, zone(fixtures::TZ), "laptop");
    assert!(list.gap.is_none() && list.footer.is_none());
}

#[test]
fn a_failed_run_is_never_folded_into_a_quiet_stretch() {
    let mut runs = fixtures::watchdog_runs(fixtures::day());
    // A failure marked quiet by an older peer still shows.
    runs.runs[10].quiet = true;
    runs.runs[10].state = Some(ScheduledRunState::Failed);
    let list = run_list("k", &runs, zone(fixtures::TZ), "laptop");
    assert!(list.entries.iter().any(|e| matches!(e, RunEntry::Run(r) if r.time == "09:40" && r.failed)));
}

#[test]
fn many_quiet_tasks_are_counted_not_named() {
    let mut reply = fixtures::space();
    let edition = reply.edition.as_mut().unwrap();
    let base = edition.sections[3].clone();
    for i in 0..5 {
        let mut s = base.clone();
        s.task.task_id = format!("q{i}");
        s.task_name = format!("Quiet {i}");
        edition.quiet.push(s.task.clone());
        edition.sections.push(s);
    }
    let device_name = names;
    let view = edition_view(&reply, &ctx(&device_name, Some("Mast")));
    assert_eq!(view.quiet.unwrap().line, "7 tasks");
}

#[test]
fn the_space_status_section_has_four_states() {
    let mut reply = fixtures::space();
    let edition = reply.edition.as_mut().unwrap();
    assert!(matches!(SpaceStatusView::of(edition), Some(SpaceStatusView::Normal { .. })));
    edition.space_status = Some(mast_proto::briefing::SpaceStatusSection { artifact: None, summary: NO_STATUS_YET.into(), project_lines: vec![] });
    assert_eq!(SpaceStatusView::of(edition), Some(SpaceStatusView::NotYet));
    // Normal has no card title: the section heading already says "Space status".
    let normal = SpaceStatusView::Normal { summary: "s".into(), project_lines: vec![], artifact: None };
    assert_eq!(normal.title(), None);
    edition.space_status = None;
    assert_eq!(SpaceStatusView::of(edition), None);
    for (state, title) in [
        (SpaceStatusView::NotYet, "No Space status yet"),
        (SpaceStatusView::Off, "The Space Manager is off"),
        (SpaceStatusView::Invalid, "The Space status record can't be read"),
    ] {
        assert_eq!(state.title(), Some(title));
        assert!(!state.body().is_empty());
    }
}

#[test]
fn a_day_without_an_edition_says_so() {
    let mut reply = fixtures::space();
    reply.edition = None;
    let device_name = names;
    let view = edition_view(&reply, &ctx(&device_name, Some("Mast")));
    assert_eq!(view.empty.as_deref(), Some("There's no briefing for Thursday 3 December."));
    assert_eq!(view.kicker, "Mast \u{b7} Thursday 3 December");
    assert_eq!(view.need_line, "Nothing needs you.");
}

#[test]
fn a_task_ask_names_its_task_not_the_space_status() {
    let mut reply = fixtures::space();
    let edition = reply.edition.as_mut().unwrap();
    assert!(edition.space_status.is_some(), "the page has a Space Manager's status");
    let mut task_ask = edition.asks[0].clone();
    task_ask.key = "watchdog-ra".into();
    task_ask.title = "Restart the stalled worker on slot b".into();
    task_ask.source = mast_proto::briefing::AskSource::RequiredAction {
        work_item_id: "wi-9".into(),
        request_id: "ra-9".into(),
        task: Some(mast_proto::briefing::TaskRef::new(fixtures::LAPTOP, "watchdog")),
    };
    task_ask.card = Some("ra-9".into());
    edition.asks.push(task_ask);
    let device_name = names;
    let view = edition_view(&reply, &ctx(&device_name, Some("Mast")));
    assert_eq!(view.asks[0].source.as_deref(), Some("Space status"), "a status ask keeps its chip");
    assert_eq!(view.asks[2].source.as_deref(), Some("Overnight watchdog"));
    assert!(!view.asks[2].soft);
}

#[test]
fn the_day_arrows_step_from_a_day_with_no_edition() {
    let d = |day| NaiveDate::from_ymd_opt(2026, 12, day).unwrap();
    // Newest first, with no edition on the 2nd.
    let dates = [d(4), d(3), d(1)];
    assert_eq!(neighbour_days(&dates, Some(d(3))), (Some(d(1)), Some(d(4))));
    assert_eq!(neighbour_days(&dates, Some(d(2))), (Some(d(1)), Some(d(3))));
    assert_eq!(neighbour_days(&dates, Some(d(4))), (Some(d(3)), None));
    assert_eq!(neighbour_days(&dates, Some(d(1))), (None, Some(d(3))));
    assert_eq!(neighbour_days(&dates, None), (None, None));
}

#[test]
fn the_page_wakes_within_a_minute_and_just_after_midnight() {
    assert_eq!(ms_until_refresh(9, 0, 0), MAX_WAIT_MS);
    assert_eq!(ms_until_refresh(23, 59, 50), 11_000);
    assert_eq!(ms_until_refresh(0, 0, 0), MAX_WAIT_MS);
    assert!(ms_until_greeting_changes(17, 0, 0).min(MAX_WAIT_MS) <= MAX_WAIT_MS);
}

#[test]
fn section_selectors_carry_the_device() {
    let a = selector_key(&mast_proto::briefing::TaskRef::new("laptop", "t1").key());
    let b = selector_key(&mast_proto::briefing::TaskRef::new("desktop", "t1").key());
    assert_ne!(a, b);
    assert_eq!(a, "laptop-t1");
}

#[test]
fn quiet_tasks_are_listed_as_separate_phrases() {
    let device_name = names;
    let view = edition_view(&fixtures::space(), &ctx(&device_name, Some("Mast")));
    let quiet = view.quiet.unwrap();
    assert_eq!(quiet.phrases, ["Codespace watcher \u{b7} 42 runs \u{b7} no stalls found", "Scheduler smoke test \u{b7} 1 run \u{b7} passed"]);
}

#[test]
fn a_space_ask_on_global_names_its_space_and_soft_asks_explain_their_buttons() {
    let mut reply = fixtures::global();
    let edition = reply.edition.as_mut().unwrap();
    let row = edition.spaces[0].clone();
    let mut soft = edition.asks[0].clone();
    soft.key = "parsed-space-ask".into();
    soft.card = None;
    soft.source = mast_proto::briefing::AskSource::Parsed {
        task: mast_proto::briefing::TaskRef::new(fixtures::LAPTOP, "not-a-global-task"),
    };
    edition.asks.insert(0, soft);
    edition.spaces[0].ask_keys.push("parsed-space-ask".into());
    let device_name = names;
    let view = edition_view(&reply, &ctx(&device_name, None));
    let ask = &view.asks[0];
    assert!(ask.soft);
    assert_eq!(ask.source.as_deref(), Some(row.space_name.as_str()));
    assert!(!ask.action_hint.contains("Answer it from its Needs you card"), "{}", ask.action_hint);
    assert!(ask.action_hint.contains("no Needs you card"));
}
