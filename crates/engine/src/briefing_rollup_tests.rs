//! Space status and Global roll-up. All data is synthetic.
use super::*;
use mast_proto::briefing::{EditionCounts, FeedDigest, Section, TaskRef};
use serde_json::json;

const NY: Tz = chrono_tz::America::New_York;

fn date() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 3).unwrap()
}

fn project(id: &str, title: &str, depth: u32, goals: Option<&str>) -> ProjectStatus {
    ProjectStatus {
        item_id: id.into(),
        title: title.into(),
        status: WorkItemEffectiveStatus::Active,
        depth,
        pin: goals.map(|_| ArtifactPin { artifact_id: format!("status-{id}"), revision: 2, device_id: "dev".into(), run_at: 1 }),
        goals: goals.map(str::to_owned),
        updated_at: goals.map(|_| 1_796_306_400_000), // 2026-12-03 09:00 ET
    }
}

fn request(id: &str, item: &str, key: Option<&str>, open: bool) -> UserActionRequestView {
    let mut value = json!({
        "id": id, "workItemId": item, "text": format!("Decide {id}"),
        "options": [{"id": "a", "label": "Approve"}],
        "createdAt": 1,
    });
    if let Some(key) = key {
        value["dedupeKey"] = json!(key);
    }
    if !open {
        value["state"] = json!("resolved");
        value["resolution"] = json!({"at": 2});
    }
    serde_json::from_value(value).unwrap()
}

fn subtree(pairs: &[(&str, &[&str])]) -> HashMap<String, HashSet<String>> {
    pairs
        .iter()
        .map(|(id, kids)| {
            let mut ids: HashSet<String> = kids.iter().map(|k| (*k).to_owned()).collect();
            ids.insert((*id).to_owned());
            ((*id).to_owned(), ids)
        })
        .collect()
}

#[test]
fn the_goals_line_is_the_first_content_line_of_its_section() {
    let record = "Updated: 2026-12-03 09:00\n\n## Goals and priorities\n\n- Ship **v0.3.12** this week\n- Then P3\n\n## Active work items and workers\nx\n";
    assert_eq!(goals_line(record).as_deref(), Some("Ship v0.3.12 this week"));
    assert_eq!(goals_line("## Goals and priorities\nNone\n## Decisions\nx"), None);
    assert_eq!(goals_line("## Goals and priorities\n## Decisions\nx"), None);
    assert_eq!(goals_line("no headings here"), None);
    let long = format!("## Goals and priorities\n{}", "word ".repeat(200));
    assert!(goals_line(&long).unwrap().chars().count() <= MAX_GOALS_CHARS);
}

#[test]
fn no_manager_means_no_section() {
    assert_eq!(space_status(&[], &HashMap::new(), &[], NY), None);
}

#[test]
fn the_section_leads_with_the_shallowest_goals_and_lists_each_project() {
    let projects = [
        project("deep", "Deep project", 2, Some("Deep goals")),
        project("top", "Top project", 1, Some("Top goals")),
        project("bare", "Bare project", 1, None),
    ];
    let status = space_status(&projects, &subtree(&[("top", &[]), ("deep", &[]), ("bare", &[])]), &[], NY).unwrap();
    assert_eq!(status.section.summary, "Top goals");
    assert_eq!(status.section.artifact.as_ref().unwrap().artifact_id, "status-top");
    assert_eq!(
        status.section.project_lines,
        [
            "Bare project · active",
            "Top project · active · Top goals (updated Dec 3 09:00)",
            "Deep project · active · Deep goals (updated Dec 3 09:00)",
        ]
    );
    assert!(status.asks.is_empty());

    let none = space_status(&[project("p", "P", 1, None)], &subtree(&[("p", &[])]), &[], NY).unwrap();
    assert_eq!(none.section.summary, "1 managed project; no status record yet");
    assert_eq!(none.section.artifact, None);
}

#[test]
fn project_lines_stop_at_the_cap_with_a_count() {
    let projects: Vec<ProjectStatus> = (0..25).map(|i| project(&format!("p{i:02}"), &format!("P{i:02}"), 1, None)).collect();
    let status = space_status(&projects, &HashMap::new(), &[], NY).unwrap();
    assert_eq!(status.section.project_lines.len(), MAX_PROJECT_LINES + 1);
    assert_eq!(status.section.project_lines.last().unwrap(), "+5 more");
    let long = project("x", &"t".repeat(500), 1, None);
    let status = space_status(&[long], &HashMap::new(), &[], NY).unwrap();
    assert!(status.section.project_lines[0].chars().count() <= MAX_PROJECT_LINE_CHARS);
}

#[test]
fn asks_are_open_requests_under_managed_projects_deduped_by_key() {
    let requests = [
        request("r1", "child", Some("k"), true),
        request("r2", "top", Some("k"), true), // same key: one ask
        request("r3", "top", None, true),      // keyed by id
        request("r4", "top", None, false),     // resolved
        request("r5", "elsewhere", None, true), // not managed
    ];
    let status = space_status(&[project("top", "Top", 1, None)], &subtree(&[("top", &["child"])]), &requests, NY).unwrap();
    assert_eq!(status.asks.iter().map(|a| a.key.as_str()).collect::<Vec<_>>(), ["k", "r3"]);
    assert_eq!(status.asks[0].card.as_deref(), Some("r1"));
    assert_eq!(status.asks[0].actions, ["Approve"]);

    // Applied to an edition, an ask already listed (same key) is not repeated.
    let mut edition = edition_with(&[("k", AskState::Open)]);
    apply_space_status(&mut edition, status);
    assert_eq!(edition.asks.iter().map(|a| a.key.as_str()).collect::<Vec<_>>(), ["k", "r3"]);
    assert!(edition.space_status.is_some());
}

#[test]
fn an_earlier_edition_keeps_its_stored_section_and_still_open_asks() {
    let mut stored = edition_with(&[]);
    stored.space_status = Some(SpaceStatusSection { artifact: None, summary: "then".into(), project_lines: vec![] });
    stored.asks = vec![ra_ask("k1", "r1"), ra_ask("k2", "r2")];
    let mut edition = edition_with(&[]);
    carry_space_status(&mut edition, &stored, &[request("r1", "top", Some("k1"), true), request("r2", "top", Some("k2"), false)]);
    assert_eq!(edition.space_status.as_ref().unwrap().summary, "then");
    assert_eq!(edition.asks.iter().map(|a| a.key.as_str()).collect::<Vec<_>>(), ["k1"]);
}

fn ra_ask(key: &str, request_id: &str) -> EditionAsk {
    EditionAsk {
        key: key.into(),
        source: AskSource::RequiredAction { work_item_id: "top".into(), request_id: request_id.into() },
        title: key.into(),
        detail: None,
        actions: vec![],
        state: AskState::Open,
        card: Some(request_id.into()),
    }
}

fn edition_with(asks: &[(&str, AskState)]) -> BriefingEdition {
    BriefingEdition {
        briefing: BriefingScope::Global,
        edition_date: date(),
        timezone: "America/New_York".into(),
        assembled_at: 0,
        ready: true,
        headline: None,
        sections: vec![],
        quiet: vec![],
        not_running: vec![],
        space_status: None,
        asks: asks.iter().map(|(k, s)| EditionAsk { state: s.clone(), ..ra_ask(k, k) }).collect(),
        counts: EditionCounts::default(),
        spaces: vec![],
    }
}

fn section(task: &str, headline: &str) -> Section {
    Section {
        task: TaskRef::new("dev", task),
        task_name: task.into(),
        executing_device_id: "dev".into(),
        run_at: None,
        runs_today: 1,
        runs_expected: 1,
        outcome: mast_proto::briefing::Outcome::Published,
        reason: None,
        digest: Some(FeedDigest { headline: headline.into(), ..Default::default() }),
        dependency_note: None,
    }
}

fn space_input(id: &str, name: &str, edition: Option<BriefingEdition>, offline: bool) -> SpaceInput {
    SpaceInput {
        space_id: id.into(),
        space_name: name.into(),
        home_device_id: "home".into(),
        home_device_name: "Desktop".into(),
        home_offline: offline,
        edition,
    }
}

#[test]
fn the_roll_up_has_one_row_per_space_and_counts_asks_once() {
    let mut global = edition_with(&[("shared", AskState::Open)]);
    let mut a = edition_with(&[("shared", AskState::Open), ("a1", AskState::Open), ("gone", AskState::Dismissed { at: 1 })]);
    a.sections = vec![section("t1", "Two PRs merged\nmore"), section("t2", "x")];
    a.headline = Some(TaskRef::new("dev", "t1"));
    a.counts = EditionCounts { reported: 2, failed: 1, ..Default::default() };
    // "done" was resolved after the offline home stored its edition.
    let mut b = edition_with(&[("a1", AskState::Open), ("done", AskState::Open)]);
    b.edition_date = date() - Duration::days(2);
    b.sections = vec![section("t3", "y"), section("t4", "z"), section("t5", "w")];
    b.counts = EditionCounts { reported: 1, missing: 2, ..Default::default() };
    roll_up(
        &mut global,
        vec![
            space_input("sb", "beta", Some(b), true),
            space_input("sa", "Alpha", Some(a), false),
            space_input("sc", "Gamma", None, false),
        ],
        &[request("shared", "x", None, true), request("a1", "x", None, true), request("done", "x", None, false)],
    );
    let rows: Vec<(&str, &str, bool)> = global.spaces.iter().map(|r| (r.space_id.as_str(), r.line.as_str(), r.home_offline)).collect();
    assert_eq!(rows, [("sa", "Two PRs merged", false), ("sb", "1 of 3 reported", true), ("sc", "No edition yet", false)]);
    assert_eq!(global.spaces[0].ask_keys, ["shared", "a1"]);
    assert_eq!(global.spaces[0].counts.failed, 1);
    assert_eq!(global.spaces[1].edition_date, date() - Duration::days(2));
    assert_eq!(global.spaces[1].counts.missing, 2);
    assert_eq!(global.spaces[1].ask_keys, ["a1"]);
    assert_eq!(global.spaces[2].edition_date, date());
    assert_eq!(global.asks.iter().map(|a| a.key.as_str()).collect::<Vec<_>>(), ["shared", "a1"]);
    assert_eq!(global.counts.asks_open, 2);
}

#[test]
fn a_home_is_offline_when_unseen_for_ten_minutes_unless_it_is_this_device() {
    let now = 100 * 60_000;
    assert!(!home_offline("me", "me", None, now));
    assert!(home_offline("me", "home", None, now));
    assert!(!home_offline("me", "home", Some(now - HOME_OFFLINE_MS), now));
    assert!(home_offline("me", "home", Some(now - HOME_OFFLINE_MS - 1), now));
}
