//! Space status and Global roll-up. All data is synthetic.
use super::*;
use mast_proto::briefing::{EditionCounts, FeedDigest, Section, TaskRef};
use serde_json::json;

const NY: Tz = chrono_tz::America::New_York;

fn date() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 3).unwrap()
}

fn request(id: &str, item: &str, key: Option<&str>, open: bool) -> UserActionRequestView {
    let mut value = json!({
        "id": id, "workItemId": item, "text": format!("Decide {id}"),
        "options": [{"id": "a", "label": "Approve"}],
        "createdAt": 1, "chatId": "sm",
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

fn record(value: serde_json::Value) -> mast_proto::SpaceStatus {
    mast_proto::validate_space_status(&value.to_string()).unwrap()
}

fn role(current: &str, chain: &[&str]) -> StandingRole {
    StandingRole {
        id: "space-manager:sp".into(),
        role: mast_proto::StandingRoleKind::SpaceManager,
        scope_item_id: "sp".into(),
        current_chat_id: Some(current.into()),
        chain: chain.iter().map(|c| (*c).to_owned()).collect(),
        fallback_chain: vec![],
        state: Default::default(),
        worker_model: None,
        read_only: None,
        disabled_at_ms: None,
    }
}

/// Revisions newest first, each `(id, at, by chat, by kind)`.
fn artifact(id: &str, role: Option<&str>, item: Option<&str>, revisions: &[(u32, i64, &str, &str)]) -> ArtifactView {
    serde_json::from_value(json!({
        "id": id, "spaceId": "sp", "deviceId": "dev", "role": role, "workItemId": item,
        "currentRevision": revisions.first().map_or(0, |r| r.0),
        "revisions": revisions.iter().map(|(n, at, chat, kind)| json!({
            "id": n, "at": at, "by": {"kind": kind, "deviceId": "dev", "chatId": chat},
        })).collect::<Vec<_>>(),
    }))
    .unwrap()
}

/// Space Manager `sm` (formerly `sm0`); no outline items.
fn sm() -> StandingRole {
    role("sm", &["sm0", "sm"])
}

fn ask_scope<'a>(role: &'a StandingRole, requests: &'a [UserActionRequestView]) -> AskScope<'a> {
    AskScope { role, items: &[], requests }
}

fn pin() -> ArtifactPin {
    ArtifactPin { artifact_id: "status".into(), revision: 3, device_id: "dev".into(), run_at: 1 }
}

#[test]
fn the_section_is_the_space_managers_summary_and_one_line_per_project() {
    let status = record(json!({
        "updatedAtMs": 1_796_306_400_000_i64, // 2026-12-03 09:00 ET
        "summary": "Ship **v0.3.15** today.\nThen P3.",
        "projects": [
            {"itemId": "a", "name": "Daily Briefing", "state": "active", "done": 3, "total": 5,
             "blockers": ["review pending"], "openActions": 2,
             "lastDigest": {"atMs": 1_796_306_400_000_i64, "text": "x"}},
            {"itemId": "b", "name": "Bugs", "state": "waiting on the user", "openActions": 1,
             "staleSinceMs": 1_796_306_400_000_i64},
            {"itemId": "c", "name": "", "state": ""},
        ],
    }));
    let out = space_status(StatusRecord::Read(&status), Some(pin()), &ask_scope(&sm(), &[]), NY);
    assert_eq!(out.section.summary, "Ship v0.3.15 today. Then P3.");
    assert_eq!(out.section.artifact, Some(pin()));
    assert_eq!(
        out.section.project_lines,
        [
            "Daily Briefing · active · 3/5 done · blocked: review pending · 2 open actions (updated Dec 3 09:00)",
            "Bugs · waiting on the user · 1 open action · quiet since Dec 3 09:00",
            "c",
        ]
    );
    assert!(out.asks.is_empty());

    let bare = record(json!({"updatedAtMs": 1_796_306_400_000_i64}));
    let empty = space_status(StatusRecord::Read(&bare), None, &ask_scope(&sm(), &[]), NY);
    assert_eq!(empty.section.summary, "0 projects as of Dec 3 09:00");
}

#[test]
fn no_record_yet_still_shows_the_section() {
    let requests = [request("r1", "x", Some("k"), true)];
    let out = space_status(StatusRecord::Missing, Some(pin()), &ask_scope(&sm(), &requests), NY);
    assert_eq!(out.section.summary, NO_STATUS_YET);
    assert!(out.section.project_lines.is_empty() && out.asks.is_empty() && out.section.artifact.is_none());
}

#[test]
fn an_unreadable_record_says_so_and_keeps_its_pin() {
    let requests = [request("r1", "x", Some("k"), true)];
    let out = space_status(StatusRecord::Unreadable, Some(pin()), &ask_scope(&sm(), &requests), NY);
    assert_eq!(out.section.summary, STATUS_UNREADABLE);
    assert_ne!(out.section.summary, NO_STATUS_YET);
    assert_eq!(out.section.artifact, Some(pin()));
    assert!(out.section.project_lines.is_empty() && out.asks.is_empty());
}

#[test]
fn project_lines_stop_at_the_cap_with_a_count() {
    let projects: Vec<_> = (0..25).map(|i| json!({"itemId": format!("p{i:02}"), "name": format!("P{i:02}")})).collect();
    let many = record(json!({"updatedAtMs": 1, "projects": projects}));
    let out = space_status(StatusRecord::Read(&many), None, &ask_scope(&sm(), &[]), NY);
    assert_eq!(out.section.project_lines.len(), MAX_PROJECT_LINES + 1);
    assert_eq!(out.section.project_lines.last().unwrap(), "+5 more");
    let long = record(json!({"updatedAtMs": 1, "summary": "s ".repeat(400), "projects": [{"itemId": "x", "name": "t".repeat(500)}]}));
    let out = space_status(StatusRecord::Read(&long), None, &ask_scope(&sm(), &[]), NY);
    assert!(out.section.project_lines[0].chars().count() <= MAX_PROJECT_LINE_CHARS);
    assert!(out.section.summary.chars().count() <= MAX_SUMMARY_CHARS);
}

#[test]
fn asks_are_the_space_managers_asks_that_are_still_open_required_actions() {
    let status = record(json!({
        "updatedAtMs": 1,
        "asks": [
            {"title": "Approve the release", "detail": "v0.3.15", "dedupeKey": "k", "actions": ["Ship", "Hold"]},
            {"title": "", "dedupeKey": "r3"},      // an action without a key, matched by id
            {"title": "Answered", "dedupeKey": "done"},
            {"title": "Never asked", "dedupeKey": "nowhere"},
        ],
    }));
    let requests = [
        request("r2", "top", Some("k"), true),
        request("r1", "child", Some("k"), true), // same key, older: the card
        request("r3", "top", None, true),
        request("r4", "top", Some("done"), false),
    ];
    let mut requests = requests.to_vec();
    requests[1].created_at = 0;
    let out = space_status(StatusRecord::Read(&status), None, &ask_scope(&sm(), &requests), NY);
    assert_eq!(out.asks.iter().map(|a| a.key.as_str()).collect::<Vec<_>>(), ["k", "r3"]);
    assert_eq!(out.asks[0].card.as_deref(), Some("r1"));
    assert_eq!(out.asks[0].title, "Approve the release");
    assert_eq!(out.asks[0].detail.as_deref(), Some("v0.3.15"));
    assert_eq!(out.asks[0].actions, ["Ship", "Hold"]);
    // Empty fields fall back to the Required Action's own.
    assert_eq!(out.asks[1].title, "Decide r3");
    assert_eq!(out.asks[1].actions, ["Approve"]);
    assert_eq!(
        out.asks[1].source,
        AskSource::RequiredAction { work_item_id: "top".into(), request_id: "r3".into(), task: None }
    );

    // Applied to an edition, an ask already listed (same key) is not repeated.
    let mut edition = edition_with(&[("k", AskState::Open)]);
    apply_space_status(&mut edition, out);
    assert_eq!(edition.asks.iter().map(|a| a.key.as_str()).collect::<Vec<_>>(), ["k", "r3"]);
    assert!(edition.space_status.is_some());
}

#[test]
fn asks_link_only_the_space_managers_requests_inside_the_named_project() {
    let tree = [("pa", None), ("pa-child", Some("pa")), ("pb", None), ("pb-child", Some("pb")), ("sm-item", None)];
    let items: Vec<mast_proto::WorkItemView> = tree
        .iter()
        .map(|(id, parent)| json!({"id": id, "spaceId": "sp", "parentWorkItemId": parent}))
        .map(|v| serde_json::from_value(v).unwrap())
        .collect();
    let status = record(json!({
        "updatedAtMs": 1,
        "projects": [{"itemId": "pa", "name": "A"}, {"itemId": "pb", "name": "B"}],
        "asks": [
            {"title": "Other chat's key", "dedupeKey": "shared"},
            {"title": "A only", "dedupeKey": "a-key", "project": "pa"},
            {"title": "Own item", "dedupeKey": "own", "project": "pb"},
            {"title": "Former holder", "dedupeKey": "former"},
        ],
    }));
    let by = |mut r: UserActionRequestView, chat: &str, at: i64| {
        r.chat_id = chat.into();
        r.created_at = at;
        r
    };
    let requests = [
        // Older, same key, but raised by another chat: never linked.
        by(request("x1", "pa", Some("shared"), true), "worker", 0),
        by(request("s1", "pa", Some("shared"), true), "sm", 5),
        // Older, same key, but under project B: never linked to an A ask.
        by(request("x2", "pb-child", Some("a-key"), true), "sm", 0),
        by(request("s2", "pa-child", Some("a-key"), true), "sm", 5),
        // On the Space Manager's own item (no project): still linked.
        by(request("s3", "sm-item", Some("own"), true), "sm", 5),
        // A system request with the key: never linked.
        by(request("x4", "pa", Some("former"), true), "", 0),
        by(request("s4", "pa", Some("former"), true), "sm0", 5),
    ];
    let scope = AskScope { role: &sm(), items: &items, requests: &requests };
    let out = space_status(StatusRecord::Read(&status), None, &scope, NY);
    let cards: Vec<_> = out.asks.iter().map(|a| (a.key.as_str(), a.card.as_deref().unwrap())).collect();
    assert_eq!(cards, [("shared", "s1"), ("a-key", "s2"), ("own", "s3"), ("former", "s4")]);

    // An ask naming project A with only a project-B request is dropped.
    let only_b = [by(request("x2", "pb-child", Some("a-key"), true), "sm", 0)];
    let scope = AskScope { role: &sm(), items: &items, requests: &only_b };
    assert!(space_status(StatusRecord::Read(&status), None, &scope, NY).asks.is_empty());
}

#[test]
fn only_revisions_by_a_space_manager_chat_are_trusted() {
    let sm = role("sm2", &["sm1", "sm2"]);
    // Newest by a worker, then by the former holder: the former holder's counts.
    let a = artifact("a", Some("space-status"), None, &[(3, 30, "worker", "agent"), (2, 20, "sm1", "agent")]);
    assert_eq!(trusted_space_status_revision(&sm, &a), Some(2));
    // A user edit, or a chat outside the chain, never counts.
    let b = artifact("b", Some("space-status"), None, &[(1, 10, "sm2", "user"), (0, 5, "other", "agent")]);
    assert_eq!(trusted_space_status_revision(&sm, &b), None);
}

#[test]
fn the_newest_trusted_space_level_record_is_read() {
    let sm = role("sm2", &["sm1", "sm2"]);
    let artifacts = [
        artifact("old", Some("space-status"), None, &[(1, 10, "sm1", "agent")]),
        artifact("new", Some("Space-Status"), None, &[(4, 40, "intruder", "agent"), (2, 20, "sm2", "agent")]),
        artifact("on-item", Some("space-status"), Some("wi"), &[(9, 90, "sm2", "agent")]),
        artifact("other-role", Some("manager-status"), None, &[(9, 90, "sm2", "agent")]),
        artifact("forged", Some("space-status"), None, &[(9, 90, "intruder", "agent")]),
    ];
    let (artifact, revision) = newest_space_status(&sm, &artifacts).unwrap();
    assert_eq!((artifact.id.as_str(), revision.id, revision.at), ("new", 2, 20));

    let mut archived = artifacts.to_vec();
    archived[1].archived_at = Some(50);
    assert_eq!(newest_space_status(&sm, &archived).map(|(a, _)| a.id.as_str()), Some("old"));
    assert!(newest_space_status(&role("x", &["x"]), &artifacts).is_none());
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
        source: AskSource::RequiredAction { work_item_id: "top".into(), request_id: request_id.into(), task: None },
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
