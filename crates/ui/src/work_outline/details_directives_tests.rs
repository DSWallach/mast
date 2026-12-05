use std::sync::{Arc, Mutex};

use gpui::{AppContext, TestAppContext, VisualTestContext};
use mast_proto::directives::DirectiveDecisionAction;
use mast_rpc::{RpcError, methods};
use serde_json::{Value, json};

use super::*;
use crate::state::AppState;
use crate::work_outline::actions::{FakeCall, WorkOutlineActions};
use crate::work_outline::section_state::DetailKind;
use crate::work_outline::store::{fixture_ids::*, fixture_snapshot};

type Calls = Arc<Mutex<Vec<(String, Value)>>>;
type Extra = Box<dyn Fn(&str, &Value) -> Option<Result<Value, RpcError>> + Send + Sync>;

const DAY: i64 = 24 * 60 * 60 * 1000;

fn view_json(id: &str, state: &str) -> Value {
    let (status, extra) = match state {
        "proposed" => (json!({"state": "proposed"}), json!({"source": {"kind": "agent", "chatId": "c1"}})),
        "provisional" => (
            json!({"state": "active"}),
            json!({"provisional": true, "source": {"kind": "userMessage", "chatId": "c", "messageId": "m"}}),
        ),
        "superseded" => (json!({"state": "superseded", "by": ["z"], "at": 5}), json!({"review": {"at": 1}})),
        "lapsed" => (json!({"state": "rejected", "reason": "unreviewed"}), json!({"source": {"kind": "agent", "chatId": "c1"}})),
        _ => (json!({"state": "active"}), json!({"review": {"at": 1}})),
    };
    let mut value = json!({
        "id": id, "label": format!("D-{id}"), "text": format!("rule {id}"), "createdAt": 1_000,
        "projectItemId": API, "scope": {"scope": "workItem", "workItemId": API}, "status": status,
    });
    for (key, entry) in extra.as_object().unwrap() {
        value[key.as_str()] = entry.clone();
    }
    value
}

fn view(id: &str, state: &str) -> DirectiveView {
    serde_json::from_value(view_json(id, state)).unwrap()
}

fn env() -> RowEnv<'static> {
    RowEnv {
        now_ms: 0,
        chat_title: &|id| (id == "c1").then(|| "Chat one".to_owned()),
        item_title: &|_| None,
        device_name: &|id| id.to_owned(),
        retire_capable: &|_| true,
    }
}

struct Harness {
    details: Entity<WorkItemDetails>,
    state: Entity<AppState>,
    calls: Calls,
    rows: Arc<Mutex<Vec<Value>>>,
    dir: tempfile::TempDir,
}

fn draw(vcx: &mut VisualTestContext) {
    vcx.update(|window, cx| window.draw(cx).clear());
    vcx.run_until_parked();
    vcx.update(|window, cx| window.draw(cx).clear());
}

fn click(vcx: &mut VisualTestContext, selector: &'static str) {
    let at = vcx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is drawn")).center();
    vcx.simulate_click(at, gpui::Modifiers::default());
    vcx.run_until_parked();
    draw(vcx);
}

fn capabilities(ledger: bool) -> Vec<String> {
    if ledger {
        vec![
            mast_proto::capabilities::DIRECTIVE_LEDGER_V1.to_owned(),
            mast_proto::capabilities::DIRECTIVE_RETIRE_V1.to_owned(),
        ]
    } else {
        Vec::new()
    }
}

/// A project page (or a plain item's) over a scripted host whose ledger holds `rows`.
struct Setup {
    item: &'static str,
    ledger: bool,
    stored: Option<&'static str>,
    extra: Extra,
}

impl Setup {
    fn project(extra: Extra) -> Self {
        Self { item: API, ledger: true, stored: None, extra }
    }
}

fn harness(
    cx: &mut TestAppContext,
    rows: Vec<Value>,
    setup: Setup,
    edit_snapshot: impl FnOnce(&mut mast_proto::WorkOutlineSnapshot),
) -> (Harness, &mut VisualTestContext) {
    cx.update(|cx| {
        gpui_base::init(cx);
        cx.set_global(Theme::default());
    });
    let dir = tempfile::tempdir().unwrap();
    if let Some(stored) = setup.stored {
        std::fs::write(dir.path().join(crate::overview_positions::DETAILS_SECTIONS_FILE), stored).unwrap();
    }
    let ledger = Arc::new(Mutex::new(rows));
    let calls: Calls = Arc::default();
    let extra = setup.extra;
    let call: FakeCall = {
        let (ledger, calls) = (ledger.clone(), calls.clone());
        Arc::new(move |method, params| {
            calls.lock().unwrap().push((method.to_owned(), params.clone()));
            if let Some(reply) = extra(method, &params) {
                return reply;
            }
            if method == methods::GET_FRICTION_SETTINGS {
                return Err(RpcError::Failed("Friction settings unavailable".into()));
            }
            Ok(match method {
                methods::LINEAR_LIST_ACCOUNTS => json!([{ "id": "default", "label": "Default", "keySet": false }]),
                methods::LIST_DIRECTIVES => json!({"directives": *ledger.lock().unwrap()}),
                methods::GET_DIRECTIVE_SET => json!({"current": [], "currentHash": "H"}),
                methods::IMPORT_DIRECTIVES => json!({"created": ["x"], "unchanged": 0}),
                methods::LIST_FRICTION_REPORTS | methods::LIST_MODELS => json!([]),
                _ => json!({}),
            })
        })
    };
    let state = cx.new(|_| AppState::new());
    state.update(cx, |state, _| {
        state.data_dir = Some(dir.path().to_path_buf());
        state.local_device_id = Some("dev".into());
        state.devices = vec![mast_proto::Device {
            id: "dev".into(),
            name: "dev".into(),
            platform: "macos".into(),
            last_seen_at: None,
            created_at: None,
            version: None,
            cursor_sdk_version: None,
            capabilities: capabilities(setup.ledger),
        }];
        state.work_outline_actions_override = Some(WorkOutlineActions::scripted(call));
    });
    let item = setup.item;
    let (details, vcx) = cx.add_window_view({
        let state = state.clone();
        move |_, cx| WorkItemDetails::new(state, gpui::WeakEntity::new_invalid(), "s1".into(), item.into(), cx)
    });
    vcx.simulate_resize(gpui::size(gpui::px(900.0), gpui::px(9000.0)));
    let mut snapshot = fixture_snapshot("s1");
    snapshot.items.iter_mut().find(|candidate| candidate.id == API).unwrap().is_project = true;
    edit_snapshot(&mut snapshot);
    set_snapshot(vcx, &details, snapshot);
    draw(vcx);
    (Harness { details, state, calls, rows: ledger, dir }, vcx)
}

/// Hand the page a new snapshot, as the Overview does every frame.
fn set_snapshot(vcx: &mut VisualTestContext, details: &Entity<WorkItemDetails>, snapshot: mast_proto::WorkOutlineSnapshot) {
    details.update(vcx, |details, cx| {
        details.set_data(Some(Arc::new(snapshot)), Arc::default());
        cx.notify();
    });
    draw(vcx);
}

/// The project's snapshot with the skip-review rule `on`.
fn snapshot_with_rule(on: bool) -> mast_proto::WorkOutlineSnapshot {
    let mut snapshot = fixture_snapshot("s1");
    for item in &mut snapshot.items {
        if item.id == API {
            item.is_project = true;
            item.directive_auto_accept = on;
        }
    }
    snapshot
}

impl Harness {
    fn calls_of(&self, method: &str) -> Vec<Value> {
        self.calls.lock().unwrap().iter().filter(|(m, _)| m == method).map(|(_, p)| p.clone()).collect()
    }

    fn mutations(&self, op: &str) -> Vec<Value> {
        self.calls_of(methods::WORK_OUTLINE_MUTATE).into_iter().filter(|p| p["op"] == op).collect()
    }

    fn open(&self, vcx: &mut VisualTestContext) {
        self.details.update(vcx, |details, cx| details.reveal_section("directives", cx));
        draw(vcx);
    }

    fn is_open(&self, vcx: &mut VisualTestContext) -> bool {
        self.details.read_with(vcx, |details, cx| details.section_is_open("directives", cx))
    }
}

fn quiet() -> Extra {
    Box::new(|_, _| None)
}

#[test]
fn section_summary_chips() {
    let rows = vec![view("a", "approved"), view("b", "approved"), view("c", "provisional"), view("d", "proposed"), view("e", "superseded")];
    let labels = |chips: &[SummaryChip]| chips.iter().map(|chip| chip.label.to_string()).collect::<Vec<_>>();
    let chips = summary_for(&Load::Ready, &rows, Some("abcdef0123"));
    assert_eq!(labels(&chips), ["2 active", "1 provisional", "1 proposed", "rev abcdef01"]);
    assert_eq!(chips[1].tone, SummaryTone::Attention, "rows that await review carry the attention tone");
    assert_eq!(labels(&summary_for(&Load::Ready, &[], None)), ["0 active"]);
    assert!(summary_for(&Load::Loading, &[], None).is_empty(), "no chips while the first read is out");
    assert_eq!(labels(&summary_for(&Load::HostTooOld("x".into()), &[], None)), ["update needed"]);
    assert_eq!(labels(&summary_for(&Load::Failed("x".into()), &[], None)), ["unavailable"]);
    assert_eq!(labels(&summary_for(&Load::Failed("x".into()), &rows, None)), ["2 active", "1 provisional", "1 proposed"], "a failed reload keeps the rows already held");
}

#[test]
fn rows_list_pending_first_and_keep_retired_ones_apart() {
    let rows = vec![view("a", "approved"), view("e", "superseded"), view("b", "provisional"), view("d", "proposed"), view("f", "lapsed")];
    let (visible, retired) = visible_and_retired(&rows);
    let ids = |list: &[&DirectiveView]| list.iter().map(|view| view.id.clone()).collect::<Vec<_>>();
    assert_eq!(ids(&visible), ["b", "d", "a"], "rows to review first, then what is in force");
    assert_eq!(ids(&retired), ["e", "f"]);
    assert_eq!(shown_count(6, false), COLLAPSED_ROWS);
    assert_eq!(shown_count(3, false), 3);
    assert_eq!(shown_count(6, true), 6);
}

#[test]
fn a_row_model_carries_everything_the_row_draws() {
    let rows = vec![view("b", "provisional"), view("d", "proposed")];
    let user = row_model(&rows[0], &rows, &env());
    assert_eq!((user.label.as_str(), user.slug, user.kind), ("D-b", "provisional", "rule"));
    assert_eq!(user.source.split(" \u{00b7} ").next(), Some("David (cited)"));
    assert_eq!(user.timer.as_ref().map(|chip| chip.kind), Some(model::TimerKind::Provisional));
    assert!(user.actions.has(RowAction::Approve) && user.actions.has(RowAction::Edit) && user.actions.has(RowAction::Reject));
    let agent = row_model(&rows[1], &rows, &env());
    assert_eq!(agent.source.split(" \u{00b7} ").next(), Some("Chat one (no David message)"));
    assert_eq!(agent.state, "proposed \u{00b7} not in force");
    let mut with_copy = view("a", "superseded");
    with_copy.copies = vec![serde_json::from_value(json!({
        "id": "c1", "directiveId": "a", "kind": "repoDoc", "locator": "/x/y.md", "deviceId": "dev-9",
        "state": {"kind": "owed", "deviceId": "dev-9"}, "recordedAt": 1,
    }))
    .unwrap()];
    let row = row_model(&with_copy, &[with_copy.clone()], &env());
    assert_eq!(row.chips.len(), 1);
    assert_eq!(row.chips[0].chip.label, "doc owes an update");
    assert_eq!(row.chips[0].owed.as_ref().map(|owed| owed.key.as_str()), Some("directive:a"), "Dismiss knows which update to drop");
}

#[gpui::test]
fn a_plain_item_has_no_directives_section(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, Vec::new(), Setup { item: UI, ..Setup::project(quiet()) }, |_| {});
    assert!(vcx.debug_bounds("detail-section-instructions").is_some(), "the page is drawn");
    assert!(vcx.debug_bounds("detail-section-directives").is_none());
    assert!(harness.calls_of(methods::LIST_DIRECTIVES).is_empty(), "and nothing is read for it");
}

#[gpui::test]
fn the_section_is_closed_by_default_and_follows_the_instructions_section(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, vec![view_json("a", "approved")], Setup::project(quiet()), |_| {});
    let section = vcx.debug_bounds("detail-section-directives").expect("a project has the section");
    let instructions = vcx.debug_bounds("detail-section-instructions").unwrap();
    let proposals_after = vcx.debug_bounds("detail-section-effective");
    assert!(section.origin.y > instructions.origin.y, "directly after Instructions");
    if let Some(effective) = proposals_after {
        assert!(section.origin.y < effective.origin.y);
    }
    assert!(!harness.is_open(vcx), "nothing to review: it stays closed");
    assert!(vcx.debug_bounds("directives-chips").is_none());
    click(vcx, "detail-section-directives-toggle");
    assert!(harness.is_open(vcx));
    assert!(vcx.debug_bounds("directives-chips").is_some());
    assert!(vcx.debug_bounds("directives-row-D-a").is_some());
}

#[gpui::test]
fn empty_state_offers_scan(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, Vec::new(), Setup::project(quiet()), |_| {});
    harness.open(vcx);
    assert!(vcx.debug_bounds("directives-scan").is_some(), "an empty set offers a scan");
    assert!(vcx.debug_bounds("directives-skip-review").is_some(), "the rule can be set before any row exists");
    click(vcx, "directives-scan");
    let imports = harness.calls_of(methods::IMPORT_DIRECTIVES);
    assert_eq!(imports.len(), 1);
    assert_eq!((imports[0]["spaceId"].as_str(), imports[0]["projectItemId"].as_str()), (Some("s1"), Some(API)));
    assert!(vcx.debug_bounds("directives-scan-note").is_some(), "it says what it found");

    // With rows the project page no longer offers the scan.
    harness.rows.lock().unwrap().push(view_json("a", "approved"));
    harness.details.update(vcx, |details, cx| {
        let store = details.directives.store().unwrap();
        store.update(cx, |store, cx| store.reload(cx));
    });
    draw(vcx);
    assert!(vcx.debug_bounds("directives-scan").is_none());
    assert!(vcx.debug_bounds("directives-open-diff").is_some());
}

#[gpui::test]
fn retired_disclosure(cx: &mut TestAppContext) {
    let mut rows: Vec<Value> = ["a", "b", "c", "d", "e", "f"].iter().map(|id| view_json(id, "approved")).collect();
    rows.push(view_json("s", "superseded"));
    rows.push(view_json("l", "lapsed"));
    let (harness, vcx) = harness(cx, rows, Setup::project(quiet()), |_| {});
    harness.open(vcx);
    for shown in ["D-a", "D-b", "D-c", "D-d"] {
        assert!(row_selector_drawn(vcx, shown), "{shown} is in the first four");
    }
    assert!(!row_selector_drawn(vcx, "D-e"), "only four rows until Show all");
    assert!(vcx.debug_bounds("directives-show-all").is_some());
    click(vcx, "directives-show-all");
    assert!(row_selector_drawn(vcx, "D-f"), "Show all 6");
    assert!(vcx.debug_bounds("directives-show-all").is_none());

    assert!(vcx.debug_bounds("directives-retired-toggle").is_some(), "Retired (2)");
    assert!(!row_selector_drawn(vcx, "D-s") && !row_selector_drawn(vcx, "D-l"), "retired rows hide behind the disclosure");
    click(vcx, "directives-retired-toggle");
    assert!(row_selector_drawn(vcx, "D-s") && row_selector_drawn(vcx, "D-l"));
    assert!(vcx.debug_bounds("directives-row-D-l-accept").is_some(), "a lapsed row offers Accept anyway");
    assert!(vcx.debug_bounds("directives-row-D-l-state-lapsed").is_some());
    assert!(vcx.debug_bounds("directives-row-D-a-state-active").is_some());
    click(vcx, "directives-retired-toggle");
    assert!(!row_selector_drawn(vcx, "D-s"));
}

fn row_selector_drawn(vcx: &mut VisualTestContext, label: &str) -> bool {
    let selector: &'static str = Box::leak(format!("directives-row-{label}").into_boxed_str());
    vcx.debug_bounds(selector).is_some()
}

#[gpui::test]
fn skip_review_toggle_sends_op(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, vec![view_json("a", "approved")], Setup::project(quiet()), |_| {});
    harness.open(vcx);
    assert!(vcx.debug_bounds("directives-skip-review").is_some());
    assert!(vcx.debug_bounds("directives-skip-review-on").is_none(), "off until the item says it is on");
    click(vcx, "directives-skip-review");
    let sent = harness.mutations("setDirectiveAutoAccept");
    assert_eq!(sent.len(), 1);
    assert_eq!((sent[0]["workItemId"].as_str(), sent[0]["enabled"].as_bool()), (Some(API), Some(true)));
    assert!(sent[0]["operationId"].as_str().is_some_and(|id| !id.is_empty()));

    // The engine's snapshot says it is on: the marker follows the data, not the click.
    set_snapshot(vcx, &harness.details, snapshot_with_rule(true));
    assert!(vcx.debug_bounds("directives-skip-review-on").is_some());
    click(vcx, "directives-skip-review");
    let sent = harness.mutations("setDirectiveAutoAccept");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1]["enabled"].as_bool(), Some(false), "a click on an enabled rule turns it off");
    assert_ne!(sent[0]["operationId"], sent[1]["operationId"], "each click is a new operation");
}

#[gpui::test]
fn each_toggle_click_uses_a_new_operation_id_and_a_retry_reuses_it(cx: &mut TestAppContext) {
    let failures = Arc::new(Mutex::new(4_usize));
    let left = failures.clone();
    let extra: Extra = Box::new(move |method, params| {
        if method != methods::WORK_OUTLINE_MUTATE || params["op"] != "setDirectiveAutoAccept" {
            return None;
        }
        let mut left = left.lock().unwrap();
        (*left > 0).then(|| {
            *left -= 1;
            Err(RpcError::Transport("reset".into()))
        })
    });
    let (harness, vcx) = harness(cx, Vec::new(), Setup::project(extra), |_| {});
    harness.open(vcx);
    click(vcx, "directives-skip-review");
    let first = harness.mutations("setDirectiveAutoAccept");
    assert_eq!(first.len(), 4, "the wrapper retries a transport failure with one id");
    assert!(first.iter().all(|params| params["operationId"] == first[0]["operationId"]));
    click(vcx, "directives-skip-review");
    let second = harness.mutations("setDirectiveAutoAccept");
    assert_eq!(second.last().unwrap()["operationId"], first[0]["operationId"], "the click that failed is retried with its id");
    // The toggle now succeeded; a click on the opposite value is a new operation.
    set_snapshot(vcx, &harness.details, snapshot_with_rule(true));
    click(vcx, "directives-skip-review");
    let third = harness.mutations("setDirectiveAutoAccept");
    assert_ne!(third.last().unwrap()["operationId"], first[0]["operationId"]);
    assert_eq!(third.last().unwrap()["enabled"].as_bool(), Some(false));
}

#[gpui::test]
fn open_diff_opens_modal(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, vec![view_json("a", "approved")], Setup::project(quiet()), |_| {});
    harness.open(vcx);
    let events: Arc<Mutex<Vec<DetailsEvent>>> = Arc::default();
    let sink = events.clone();
    vcx.update(|_, cx| {
        cx.subscribe(&harness.details, move |_, event: &DetailsEvent, _| sink.lock().unwrap().push(event.clone())).detach();
    });
    click(vcx, "directives-open-diff");
    assert_eq!(
        events.lock().unwrap().as_slice(),
        [DetailsEvent::OpenDirectiveDiff { space_id: "s1".into(), item_id: API.into() }],
        "the diff view is asked for by project"
    );
}

#[gpui::test]
fn never_forced_open_and_collapses(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, vec![view_json("p", "proposed")], Setup::project(quiet()), |_| {});
    assert!(harness.is_open(vcx), "rows await review, so it opened for this page");
    click(vcx, "detail-section-directives-toggle");
    assert!(!harness.is_open(vcx), "a user who collapses it keeps it collapsed");
    // Another read, another frame: the pending row does not reopen it.
    harness.details.update(vcx, |details, cx| {
        let store = details.directives.store().unwrap();
        store.update(cx, |store, cx| store.reload(cx));
    });
    draw(vcx);
    assert!(!harness.is_open(vcx));
    let kind = DetailKind::Project;
    let stored = harness.details.read_with(vcx, |details, _| details.sections.choice(kind, "directives"));
    assert_eq!(stored, Some(false), "the collapse is the stored choice");
    assert!(!crate::work_outline::section_state::default_open(kind, "directives"), "the registry default stays closed");
    assert!(harness.dir.path().join(crate::overview_positions::DETAILS_SECTIONS_FILE).exists());
}

#[gpui::test]
fn reveals_once_per_open_without_a_stored_choice(cx: &mut TestAppContext) {
    // No stored choice and a row to review: open for the session, never written.
    let (harness, vcx) = harness(cx, vec![view_json("p", "proposed")], Setup::project(quiet()), |_| {});
    assert!(harness.is_open(vcx));
    assert!(harness.details.read_with(vcx, |details, _| details.directives.revealed()));
    let on_disk = crate::overview_positions::load_string_set(harness.dir.path(), crate::overview_positions::DETAILS_SECTIONS_FILE);
    assert!(on_disk.is_empty(), "a reveal is for the session only: {on_disk:?}");
    assert!(vcx.debug_bounds("directives-row-D-p").is_some());
}

#[gpui::test]
fn a_stored_choice_is_never_overridden_by_a_reveal(cx: &mut TestAppContext) {
    let setup = Setup { stored: Some(r#"["closed:project:directives"]"#), ..Setup::project(quiet()) };
    let (harness, vcx) = harness(cx, vec![view_json("p", "proposed")], setup, |_| {});
    assert!(!harness.is_open(vcx), "the user closed it before: a pending row does not reopen it");
    assert!(vcx.debug_bounds("directives-chips").is_none());
    assert!(vcx.debug_bounds("detail-section-directives-toggle").is_some(), "the header and its chips stay readable");

    let setup = Setup { stored: Some(r#"["open:project:directives"]"#), ..Setup::project(quiet()) };
    let (harness, vcx) = self::harness(cx, Vec::new(), setup, |_| {});
    assert!(harness.is_open(vcx), "an opened section stays open, with or without rows");
}

#[gpui::test]
fn a_project_with_nothing_to_review_is_not_revealed(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, vec![view_json("a", "approved"), view_json("s", "superseded")], Setup::project(quiet()), |_| {});
    assert!(!harness.is_open(vcx));
    assert!(!harness.details.read_with(vcx, |details, _| details.directives.revealed()));
}

#[gpui::test]
fn old_host(cx: &mut TestAppContext) {
    let setup = Setup { ledger: false, ..Setup::project(quiet()) };
    let (harness, vcx) = harness(cx, Vec::new(), setup, |_| {});
    assert!(vcx.debug_bounds("detail-section-directives").is_some(), "the section stays drawn");
    assert!(harness.calls_of(methods::LIST_DIRECTIVES).is_empty(), "a host that cannot answer is not asked");
    harness.open(vcx);
    assert!(vcx.debug_bounds("directives-old-host").is_some(), "it says to update Mast on that device");
    assert!(vcx.debug_bounds("directives-scan").is_none());
}

#[gpui::test]
fn stale_retire(cx: &mut TestAppContext) {
    let moved: Extra = Box::new(|method, _| {
        (method == methods::REVIEW_DIRECTIVES).then(|| Err(RpcError::Failed("work-outline/invalid: Directive D-a is not in force".into())))
    });
    let (harness, vcx) = harness(cx, vec![view_json("a", "approved")], Setup::project(moved), |_| {});
    harness.open(vcx);
    assert!(vcx.debug_bounds("directives-row-D-a-retire").is_some(), "an approved row offers Retire");
    assert!(vcx.debug_bounds("directives-row-D-a-edit").is_some());
    assert!(vcx.debug_bounds("directives-row-D-a-reject").is_none(), "an approved row is never rejected");
    // Another device retired it first.
    harness.rows.lock().unwrap()[0] = view_json("a", "superseded");
    click(vcx, "directives-row-D-a-retire");
    let reviews = harness.calls_of(methods::REVIEW_DIRECTIVES);
    assert_eq!(reviews.len(), 1, "no retry");
    assert_eq!(reviews[0]["decisions"][0]["action"], "retire");
    assert_eq!(reviews[0]["decisions"][0]["directiveId"], "a");
    assert!(harness.calls_of(methods::LIST_DIRECTIVES).len() >= 2, "it reloads to show the row's real state");
    // The row now reads as retired, behind the disclosure, with a one-line message gone from the table.
    assert!(!row_selector_drawn(vcx, "D-a"));
    assert!(vcx.debug_bounds("directives-retired-toggle").is_some());
}

#[gpui::test]
fn edit_saves_and_cancel_writes_nothing(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, vec![view_json("p", "proposed")], Setup::project(quiet()), |_| {});
    assert!(vcx.debug_bounds("directives-row-D-p-edit").is_some());
    click(vcx, "directives-row-D-p-edit");
    assert!(vcx.debug_bounds("directives-row-D-p-save").is_some(), "Edit opens an inline field");
    click(vcx, "directives-row-D-p-cancel");
    assert!(harness.calls_of(methods::REVIEW_DIRECTIVES).is_empty(), "Cancel writes nothing");
    assert!(vcx.debug_bounds("directives-row-D-p-save").is_none());

    click(vcx, "directives-row-D-p-edit");
    let set_text = |vcx: &mut VisualTestContext, text: String| {
        harness.details.update(vcx, |details, cx| {
            let input = details.directives.edit.as_ref().unwrap().input.clone();
            input.update(cx, |input, cx| input.set_text(text, cx));
        });
    };
    set_text(vcx, "x".repeat(401));
    click(vcx, "directives-row-D-p-save");
    assert!(harness.calls_of(methods::REVIEW_DIRECTIVES).is_empty(), "more than 400 characters is refused before it is sent");
    assert!(vcx.debug_bounds("directives-row-D-p-save").is_some(), "the field stays open");

    set_text(vcx, "Use spaces, not tabs".into());
    click(vcx, "directives-row-D-p-save");
    let reviews = harness.calls_of(methods::REVIEW_DIRECTIVES);
    assert_eq!(reviews.len(), 1, "Save sends one edit");
    let decision = &reviews[0]["decisions"][0];
    assert_eq!((decision["action"].as_str(), decision["text"].as_str(), decision["directiveId"].as_str()), (Some("edit"), Some("Use spaces, not tabs"), Some("p")));
    assert!(decision.get("supersedes").is_none(), "an edit keeps the row's links");
    assert!(vcx.debug_bounds("directives-row-D-p-save").is_none(), "the field closes on the reply");
}

#[gpui::test]
fn a_dropped_row_in_the_disclosure_acts_on_its_replacer(cx: &mut TestAppContext) {
    let mut replacer = view_json("z", "provisional");
    replacer["label"] = json!("D-z");
    let (harness, vcx) = harness(cx, vec![view_json("s", "superseded"), replacer], Setup::project(quiet()), |_| {});
    harness.open(vcx);
    click(vcx, "directives-retired-toggle");
    assert!(vcx.debug_bounds("directives-row-D-s-approve").is_some(), "Confirm acts on the replacer");
    click(vcx, "directives-row-D-s-reject");
    let reviews = harness.calls_of(methods::REVIEW_DIRECTIVES);
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0]["decisions"][0]["directiveId"], "z", "Undo rejects the replacer, not the dropped row");
    assert_eq!(reviews[0]["decisions"][0]["action"], serde_json::to_value(DirectiveDecisionAction::Reject).unwrap());
}

#[gpui::test]
fn dismiss_buttons_send_the_calls_for_owed_and_orphaned_copies(cx: &mut TestAppContext) {
    let mut old = view_json("s", "superseded");
    old["copies"] = json!([
        {"id": "c1", "directiveId": "s", "kind": "repoDoc", "locator": "/x/a.md", "deviceId": "dev",
         "state": {"kind": "owed", "deviceId": "dev"}, "recordedAt": 1},
        {"id": "c2", "directiveId": "s", "kind": "repoDoc", "locator": "/x/b.md", "deviceId": "gone",
         "state": {"kind": "orphanedDevice", "deviceId": "gone"}, "recordedAt": 2},
    ]);
    let (harness, vcx) = harness(cx, vec![old], Setup::project(quiet()), |_| {});
    harness.open(vcx);
    click(vcx, "directives-retired-toggle");
    click(vcx, "directives-row-D-s-dismiss-0");
    let owed = harness.calls_of(methods::DISMISS_OWED_UPDATE);
    assert_eq!(owed.len(), 1);
    assert_eq!((owed[0]["key"].as_str(), owed[0]["projectItemId"].as_str()), (Some("directive:s"), Some(API)));
    click(vcx, "directives-row-D-s-dismiss-1");
    let copies = harness.calls_of(methods::DISMISS_DIRECTIVE_COPY);
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0]["copyId"], "c2");
    let note = harness.details.read_with(vcx, |details, cx| {
        details.directives.store().unwrap().read(cx).note("copy:c2").map(str::to_owned)
    });
    assert_eq!(note.as_deref(), Some("Dismissed"));
}

#[gpui::test]
fn which_holds_pairs_are_drawn_with_a_choice_per_side(cx: &mut TestAppContext) {
    let pair = json!({
        "left": {"label": "instruction", "text": "use tabs"},
        "right": {"directiveId": "p", "label": "D-p", "text": "use spaces"},
    });
    let with_pairs: Extra = Box::new(move |method, _| {
        (method == methods::LIST_DIRECTIVES).then(|| Ok(json!({"directives": [view_json("p", "proposed")], "conflictPairs": [pair.clone()]})))
    });
    let (harness, vcx) = harness(cx, Vec::new(), Setup::project(with_pairs), |_| {});
    harness.open(vcx);
    assert!(vcx.debug_bounds("directives-conflict-0").is_some());
    click(vcx, "directives-conflict-0-left");
    let reviews = harness.calls_of(methods::REVIEW_DIRECTIVES);
    assert_eq!(reviews[0]["decisions"][0]["directiveId"], "p");
    assert_eq!(reviews[0]["decisions"][0]["action"], "reject", "choosing the instruction rejects the pending row");
}

#[gpui::test]
fn the_space_root_lists_its_rows_and_always_offers_the_scan(cx: &mut TestAppContext) {
    let mut root_row = view_json("r", "approved");
    root_row["scope"] = json!({"scope": "spaceRoot"});
    root_row["projectItemId"] = Value::Null;
    let setup = Setup { item: SPACE_ROOT_ITEM_ID_FOR_TESTS, ..Setup::project(quiet()) };
    let (harness, vcx) = harness(cx, vec![root_row, view_json("a", "approved")], setup, |_| {});
    assert!(vcx.debug_bounds("detail-section-directives").is_some(), "the Space root page has the section");
    harness.open(vcx);
    assert!(vcx.debug_bounds("directives-row-D-r").is_some());
    assert!(vcx.debug_bounds("directives-row-D-a").is_none(), "a project's row is not the Space's");
    assert!(vcx.debug_bounds("directives-scan").is_some());
    assert!(vcx.debug_bounds("directives-skip-review").is_none(), "the rule belongs to a project");
    assert!(vcx.debug_bounds("directives-open-diff").is_none());
    let list = harness.calls_of(methods::LIST_DIRECTIVES);
    assert!(list[0].get("workItemId").is_none());
    let _ = harness.state.clone();
}

const SPACE_ROOT_ITEM_ID_FOR_TESTS: &str = super::super::SPACE_ROOT_ITEM_ID;

#[gpui::test]
fn a_failed_dismiss_is_shown_beside_its_chip(cx: &mut TestAppContext) {
    let mut old = view_json("s", "superseded");
    old["copies"] = json!([
        {"id": "c1", "directiveId": "s", "kind": "repoDoc", "locator": "/x/a.md", "deviceId": "dev",
         "state": {"kind": "owed", "deviceId": "dev"}, "recordedAt": 1},
        {"id": "c2", "directiveId": "s", "kind": "repoDoc", "locator": "/x/b.md", "deviceId": "gone",
         "state": {"kind": "orphanedDevice", "deviceId": "gone"}, "recordedAt": 2},
    ]);
    let refuse: Extra = Box::new(|method, _| {
        (method == methods::DISMISS_OWED_UPDATE || method == methods::DISMISS_DIRECTIVE_COPY)
            .then(|| Err(RpcError::Failed("directives/notHostedHere: this device does not host that document's ledger".into())))
    });
    let (harness, vcx) = harness(cx, vec![old], Setup::project(refuse), |_| {});
    harness.open(vcx);
    click(vcx, "directives-retired-toggle");
    assert!(vcx.debug_bounds("directives-row-D-s-dismiss-0-error").is_none());
    click(vcx, "directives-row-D-s-dismiss-0");
    assert!(vcx.debug_bounds("directives-row-D-s-dismiss-0-error").is_some(), "the owed document's refusal is shown");
    click(vcx, "directives-row-D-s-dismiss-1");
    assert!(vcx.debug_bounds("directives-row-D-s-dismiss-1-error").is_some(), "a refused copy dismiss is shown too");
}

#[gpui::test]
fn a_which_holds_pair_is_dismissed_for_the_session(cx: &mut TestAppContext) {
    let pair = json!({
        "left": {"label": "instruction", "text": "use tabs"},
        "right": {"directiveId": "p", "label": "D-p", "text": "use spaces"},
    });
    let with_pairs: Extra = Box::new(move |method, _| {
        (method == methods::LIST_DIRECTIVES).then(|| Ok(json!({"directives": [view_json("p", "proposed")], "conflictPairs": [pair.clone()]})))
    });
    let (harness, vcx) = harness(cx, Vec::new(), Setup::project(with_pairs), |_| {});
    harness.open(vcx);
    assert!(vcx.debug_bounds("directives-conflict-0").is_some());
    click(vcx, "directives-conflict-0-dismiss");
    assert!(vcx.debug_bounds("directives-conflict-0").is_none(), "the pair is hidden");
    assert!(harness.calls_of(methods::REVIEW_DIRECTIVES).is_empty(), "nothing is written");
}
