use std::sync::{Arc, Mutex};

use gpui::{AppContext, TestAppContext, VisualTestContext};
use mast_rpc::{RpcError, methods};
use serde_json::{Value, json};

use super::*;
use crate::state::AppState;
use crate::work_outline::actions::{FakeCall, WorkOutlineActions};
use crate::work_outline::store::fixture_ids::*;

type Calls = Arc<Mutex<Vec<(String, Value)>>>;
type Extra = Box<dyn Fn(&str, &Value) -> Option<Result<Value, RpcError>> + Send + Sync>;

const NOW: i64 = 1_800_000_000_000;
const HOUR: i64 = 3_600_000;

fn row_json(id: &str, label: &str, state: &str, age_ms: i64) -> Value {
    let (status, extra) = match state {
        "proposed" => (json!({"state": "proposed"}), json!({"source": {"kind": "agent", "chatId": "c1"}})),
        "provisional" => (
            json!({"state": "active"}),
            json!({"provisional": true, "source": {"kind": "userMessage", "chatId": "c", "messageId": "m"}}),
        ),
        "superseded" => (json!({"state": "superseded", "by": ["u"], "at": 5}), json!({"review": {"at": 1}})),
        "expired" => (json!({"state": "expired", "reason": "item done"}), json!({"review": {"at": 1}})),
        "lapsed" => (json!({"state": "rejected", "reason": "unreviewed"}), json!({"source": {"kind": "agent", "chatId": "c1"}})),
        _ => (json!({"state": "active"}), json!({"review": {"at": 1}})),
    };
    let mut value = json!({
        "id": id, "label": label, "text": format!("rule {id}"), "createdAt": NOW - age_ms,
        "projectItemId": API, "scope": {"scope": "workItem", "workItemId": API}, "status": status,
    });
    for (key, entry) in extra.as_object().unwrap() {
        value[key.as_str()] = entry.clone();
    }
    value
}

fn ledger() -> Vec<Value> {
    let mut old = row_json("s", "D-7", "superseded", 9_000);
    old["copies"] = json!([
        {"id": "c1", "directiveId": "s", "kind": "repoDoc", "locator": "/x/doc.md", "deviceId": "dev-2",
         "state": {"kind": "owed", "deviceId": "dev-2"}, "recordedAt": 1},
        {"id": "c2", "directiveId": "s", "kind": "repoDoc", "locator": "/x/gone.md", "deviceId": "gone",
         "state": {"kind": "orphanedDevice", "deviceId": "gone"}, "recordedAt": 2},
        {"id": "c3", "directiveId": "s", "kind": "repoDoc", "locator": "/x/done.md", "deviceId": "dev",
         "state": {"kind": "retired", "deviceId": "dev"}, "recordedAt": 3},
    ]);
    vec![
        row_json("u", "D-21", "provisional", 3_000),
        row_json("a", "D-22", "proposed", 1_500),
        row_json("c", "D-5", "provisional", 4_000),
        old,
        row_json("e", "D-12", "expired", 9_000),
        row_json("k", "D-1", "approved", 9_000),
    ]
}

fn diff() -> Value {
    json!({
        "baseRevisionId": "r7",
        "added": ["u", "a"],
        "dropped": [
            {"id": "s", "label": "D-7", "text": "old slots", "status": {"state": "superseded", "by": ["u"], "at": 5}},
            {"id": "e", "label": "D-12", "text": "flag model", "status": {"state": "expired", "reason": "item done"}},
        ],
        "changed": [{"id": "c", "label": "D-5", "oldText": "no names", "newText": "rule c"}],
        "carried": ["k"],
    })
}

struct Harness {
    view: Entity<DirectiveDiffView>,
    calls: Calls,
    rows: Arc<Mutex<Vec<Value>>>,
}

fn draw(vcx: &mut VisualTestContext) {
    vcx.update(|window, cx| window.draw(cx).clear());
    vcx.run_until_parked();
    vcx.update(|window, cx| window.draw(cx).clear());
}

fn click(vcx: &mut VisualTestContext, selector: &str) {
    let selector: &'static str = Box::leak(selector.to_owned().into_boxed_str());
    let at = vcx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is drawn")).center();
    vcx.simulate_click(at, gpui::Modifiers::default());
    vcx.run_until_parked();
    draw(vcx);
}

/// The table scrolls inside a 520px area at the top of the dialog; the pairs
/// and the scan button sit below its fold, where a click lands on clipped
/// content. Wheel inside the scroll area (not the dialog's centre, which is
/// past it), then click.
fn click_below_the_fold(vcx: &mut VisualTestContext, selector: &str) {
    let area = vcx.debug_bounds("directive-diff-scroll-area").expect("the scroll area is drawn");
    vcx.simulate_event(gpui::ScrollWheelEvent {
        position: area.center(),
        delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(-10_000.0))),
        ..Default::default()
    });
    vcx.run_until_parked();
    draw(vcx);
    let target = vcx.debug_bounds(Box::leak(selector.to_owned().into_boxed_str())).expect("the control is drawn").center();
    eprintln!("MEASURE area={area:?} target={target:?}");
    assert!(area.contains(&target), "{selector} is inside the scroll area after the wheel");
    click(vcx, selector);
}

fn drawn(vcx: &mut VisualTestContext, selector: &str) -> bool {
    let selector: &'static str = Box::leak(selector.to_owned().into_boxed_str());
    vcx.debug_bounds(selector).is_some()
}

fn quiet() -> Extra {
    Box::new(|_, _| None)
}

fn harness(cx: &mut TestAppContext, extra: Extra) -> (Harness, &mut VisualTestContext) {
    cx.update(|cx| {
        gpui_base::init(cx);
        cx.set_global(Theme::default());
    });
    let rows = Arc::new(Mutex::new(ledger()));
    let calls: Calls = Arc::default();
    let pair = json!({
        "left": {"label": "instruction", "text": "use tabs"},
        "right": {"directiveId": "a", "label": "D-22", "text": "use spaces"},
    });
    let call: FakeCall = {
        let (rows, calls) = (rows.clone(), calls.clone());
        Arc::new(move |method, params| {
            calls.lock().unwrap().push((method.to_owned(), params.clone()));
            if let Some(reply) = extra(method, &params) {
                return reply;
            }
            Ok(match method {
                methods::LIST_DIRECTIVES => json!({
                    "directives": *rows.lock().unwrap(),
                    "conflictPairs": [pair.clone()],
                    "approvedBase": {"revisionId": "r7", "generation": 7, "approvedAt": NOW - 30 * HOUR},
                }),
                methods::GET_DIRECTIVE_SET => {
                    json!({"revision": {"id": "r9", "generation": 9, "hash": "h9"}, "current": [], "currentHash": "H9"})
                }
                methods::COMPARE_DIRECTIVE_SETS => diff(),
                methods::IMPORT_DIRECTIVES => json!({"created": ["x"], "unchanged": 0}),
                methods::REVIEW_DIRECTIVES => {
                    for decision in params["decisions"].as_array().cloned().unwrap_or_default() {
                        let mut rows = rows.lock().unwrap();
                        if let Some(row) = rows.iter_mut().find(|row| row["id"] == decision["directiveId"])
                            && decision["action"] == "approve"
                        {
                            row["status"] = json!({"state": "active"});
                            row["review"] = json!({"at": 1});
                        }
                    }
                    json!({})
                }
                _ => json!({}),
            })
        })
    };
    let state = cx.new(|_| AppState::new());
    state.update(cx, |state, _| {
        state.local_device_id = Some("dev".into());
        let device = |id: &str| mast_proto::Device {
            id: id.into(),
            name: id.into(),
            platform: "macos".into(),
            last_seen_at: None,
            created_at: None,
            version: None,
            cursor_sdk_version: None,
            capabilities: vec![
                mast_proto::capabilities::DIRECTIVE_LEDGER_V1.to_owned(),
                mast_proto::capabilities::DIRECTIVE_RETIRE_V1.to_owned(),
            ],
        };
        state.devices = vec![device("dev"), device("dev-2")];
        state.work_outline_actions_override = Some(WorkOutlineActions::scripted(call));
    });
    let store = cx.update(|cx| store_for(&state, "s1", Some(API), cx));
    store.update(cx, |store, _| store.set_clock(Arc::new(|| NOW)));
    let (view, vcx) = cx.add_window_view({
        let state = state.clone();
        move |_, cx| DirectiveDiffView::new(state, gpui::WeakEntity::new_invalid(), "s1".into(), API.into(), cx)
    });
    vcx.simulate_resize(gpui::size(gpui::px(900.0), gpui::px(2400.0)));
    draw(vcx);
    (Harness { view, calls, rows }, vcx)
}

impl Harness {
    fn calls_of(&self, method: &str) -> Vec<Value> {
        self.calls.lock().unwrap().iter().filter(|(m, _)| m == method).map(|(_, p)| p.clone()).collect()
    }

    fn reload(&self, vcx: &mut VisualTestContext) {
        self.view.update(vcx, |view, cx| {
            let store = view.store();
            store.update(cx, |store, cx| store.reload(cx));
        });
        draw(vcx);
    }
}

#[test]
fn table_rows_follow_the_mockup() {
    let views: Vec<DirectiveView> = ledger().into_iter().map(|value| serde_json::from_value(value).unwrap()).collect();
    let diff: mast_proto::directives::DirectiveDiff = serde_json::from_value(diff()).unwrap();
    let rows = rows::diff_rows(&diff, &views, i64::MIN);
    let table: Vec<TableRow> = rows.iter().map(table_row).collect();
    let by_label = |label: &str| table[rows.iter().position(|row| row.label == label).unwrap()].clone();
    let replaced = by_label("D-7");
    assert_eq!(replaced.id_label, "D-7 \u{2192} D-21", "a replaced row reads old to new");
    assert_eq!(replaced.left.as_deref(), Some("old slots"));
    assert!(replaced.left_struck);
    assert_eq!(replaced.right, "rule u");
    assert_eq!(by_label("D-12").right, "\u{2014} expired (item done)");
    let new = by_label("D-21");
    assert_eq!((new.left, new.right.as_str()), (None, "rule u"), "a new row has a dash on the left");
    assert!(by_label("D-22").proposed, "a proposal says so");
    let changed = by_label("D-5");
    assert_eq!((changed.left.as_deref(), changed.right.as_str()), (Some("no names"), "rule c"));
}

#[gpui::test]
fn groups_new_dropped_changed_carried(cx: &mut TestAppContext) {
    let (_harness, vcx) = harness(cx, quiet());
    for selector in [
        "directive-diff-dialog",
        "directive-diff-crumbs",
        "directive-diff-base-chip",
        "directive-diff-now-chip",
        "directive-diff-show-carried",
        "directive-diff-close",
        "directive-diff-note",
        "directive-diff-live-chats",
        "directive-chip-new",
        "directive-chip-merged",
        "directive-diff-row-D-21",
        "directive-diff-row-D-22",
        "directive-diff-row-D-7",
        "directive-diff-row-D-12",
        "directive-diff-row-D-5",
        "directive-diff-row-D-21-state-provisional",
        "directive-diff-row-D-22-state-proposed",
        "directive-diff-row-D-12-state-expired",
    ] {
        assert!(drawn(vcx, selector), "{selector}");
    }
    assert!(!drawn(vcx, "directive-diff-row-D-1"), "carried rows are hidden by default");
    click(vcx, "directive-diff-show-carried");
    assert!(drawn(vcx, "directive-diff-row-D-1"), "Show carried lists them");
    click(vcx, "directive-diff-show-carried");
    assert!(!drawn(vcx, "directive-diff-row-D-1"));
}

#[gpui::test]
fn copy_state_chips(cx: &mut TestAppContext) {
    let (_harness, vcx) = harness(cx, quiet());
    assert!(drawn(vcx, "directive-diff-row-D-7-dismiss-0"), "an owed document can be dismissed");
    assert!(drawn(vcx, "directive-diff-row-D-7-dismiss-1"), "so can a copy on a device that is not paired");
    assert!(!drawn(vcx, "directive-diff-row-D-7-dismiss-2"), "a retired copy has nothing to dismiss");
    assert!(!drawn(vcx, "directive-diff-row-D-21-dismiss-0"), "a row with no copies has no chips");
}

#[gpui::test]
fn dismiss_copy_and_owed(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, quiet());
    click(vcx, "directive-diff-row-D-7-dismiss-0");
    let owed = harness.calls_of(methods::DISMISS_OWED_UPDATE);
    assert_eq!(owed.len(), 1, "one call per click");
    assert_eq!((owed[0]["key"].as_str(), owed[0]["projectItemId"].as_str()), (Some("directive:s"), Some(API)));
    click(vcx, "directive-diff-row-D-7-dismiss-1");
    let copies = harness.calls_of(methods::DISMISS_DIRECTIVE_COPY);
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0]["copyId"], "c2");
    let note = harness.view.read_with(vcx, |view, cx| view.store().read(cx).note("copy:c2").map(str::to_owned));
    assert_eq!(note.as_deref(), Some("Dismissed"));
}

#[gpui::test]
fn a_failed_dismiss_is_shown_beside_its_chip(cx: &mut TestAppContext) {
    let refuse: Extra = Box::new(|method, _| {
        (method == methods::DISMISS_OWED_UPDATE || method == methods::DISMISS_DIRECTIVE_COPY)
            .then(|| Err(RpcError::Failed("directives/notHostedHere: this device does not host that document's ledger".into())))
    });
    let (_harness, vcx) = harness(cx, refuse);
    assert!(!drawn(vcx, "directive-diff-row-D-7-dismiss-0-error"));
    click(vcx, "directive-diff-row-D-7-dismiss-0");
    assert!(drawn(vcx, "directive-diff-row-D-7-dismiss-0-error"), "the owed document's refusal is shown");
    assert!(!drawn(vcx, "directive-diff-row-D-7-dismiss-1-error"), "only the chip that failed");
    click(vcx, "directive-diff-row-D-7-dismiss-1");
    assert!(drawn(vcx, "directive-diff-row-D-7-dismiss-1-error"), "a refused copy dismiss is shown too");
}

#[gpui::test]
fn dismiss_owed_targets_the_host(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, quiet());
    click(vcx, "directive-diff-row-D-7-dismiss-0");
    let owed = harness.calls_of(methods::DISMISS_OWED_UPDATE);
    assert_eq!(owed[0]["targetDeviceId"], "dev-2", "the document lives on dev-2, so the call goes there");
    assert_eq!(owed[0]["docId"], "file:dev-2:/x/doc.md");
}

#[gpui::test]
fn which_holds_choices(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, quiet());
    assert!(drawn(vcx, "directive-diff-conflict-0"));
    click_below_the_fold(vcx, "directive-diff-conflict-0-left");
    let reviews = harness.calls_of(methods::REVIEW_DIRECTIVES);
    assert_eq!(reviews.len(), 1);
    assert_eq!(
        (reviews[0]["decisions"][0]["directiveId"].as_str(), reviews[0]["decisions"][0]["action"].as_str()),
        (Some("a"), Some("reject")),
        "keeping the instruction rejects the pending row"
    );
    click_below_the_fold(vcx, "directive-diff-conflict-0-right");
    let reviews = harness.calls_of(methods::REVIEW_DIRECTIVES);
    assert_eq!(reviews.len(), 2);
    assert_eq!(
        (reviews[1]["decisions"][0]["directiveId"].as_str(), reviews[1]["decisions"][0]["action"].as_str()),
        (Some("a"), Some("approve")),
        "keeping the directive approves it"
    );
}

#[gpui::test]
fn a_which_holds_pair_is_dismissed_for_the_session(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, quiet());
    assert!(drawn(vcx, "directive-diff-conflict-0"));
    click_below_the_fold(vcx, "directive-diff-conflict-0-dismiss");
    assert!(!drawn(vcx, "directive-diff-conflict-0"), "the pair is hidden");
    assert!(harness.calls_of(methods::REVIEW_DIRECTIVES).is_empty(), "nothing is written");
    harness.reload(vcx);
    assert!(!drawn(vcx, "directive-diff-conflict-0"), "a reload does not bring it back");
}

#[gpui::test]
fn lapse_while_open(cx: &mut TestAppContext) {
    // The engine's diff leaves a lapsed proposal out: it was never in an approved base.
    let lapsed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = lapsed.clone();
    let omit: Extra = Box::new(move |method, _| {
        (method == methods::COMPARE_DIRECTIVE_SETS && flag.load(std::sync::atomic::Ordering::SeqCst)).then(|| {
            let mut diff = diff();
            diff["added"] = json!(["u"]);
            Ok(diff)
        })
    });
    let (harness, vcx) = harness(cx, omit);
    assert!(drawn(vcx, "directive-diff-row-D-22-approve"));
    // The seven days pass while the view is open: the next deadline reload says so.
    harness.rows.lock().unwrap()[1] = row_json("a", "D-22", "lapsed", 8 * 24 * HOUR);
    lapsed.store(true, std::sync::atomic::Ordering::SeqCst);
    harness.reload(vcx);
    assert!(drawn(vcx, "directive-diff-row-D-22-state-lapsed"), "the row stays listed though the diff omits it");
    assert!(drawn(vcx, "directive-diff-row-D-22-timer"), "with its lapsed-unreviewed chip");
    assert!(drawn(vcx, "directive-diff-row-D-22-accept"), "a lapsed row offers Accept anyway");
    click(vcx, "directive-diff-row-D-22-accept");
    let reviews = harness.calls_of(methods::REVIEW_DIRECTIVES);
    assert_eq!(reviews[0]["decisions"][0]["action"], "approve", "it resurrects");
    assert_eq!(reviews[0]["decisions"][0]["directiveId"], "a");
}

#[gpui::test]
fn approve_beats_concurrent_reject(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, quiet());
    harness.rows.lock().unwrap()[1] = row_json("a", "D-22", "lapsed", 8 * 24 * HOUR);
    harness.reload(vcx);
    click(vcx, "directive-diff-row-D-22-accept");
    // Another device rejected it at the same time; the engine keeps the approval.
    assert!(drawn(vcx, "directive-diff-row-D-22-state-active"), "the view shows approved after the reload");
    assert!(!drawn(vcx, "directive-diff-row-D-22-state-lapsed"));
}

#[gpui::test]
fn row_actions_work_inside_the_diff(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, quiet());
    click(vcx, "directive-diff-row-D-22-edit");
    assert!(harness.view.read_with(vcx, |view, _| view.editing()));
    click(vcx, "directive-diff-row-D-22-cancel");
    assert!(harness.calls_of(methods::REVIEW_DIRECTIVES).is_empty(), "Cancel writes nothing");
    click(vcx, "directive-diff-row-D-21-reject");
    let reviews = harness.calls_of(methods::REVIEW_DIRECTIVES);
    assert_eq!(reviews[0]["decisions"][0]["action"], "reject");
    assert_eq!(reviews[0]["decisions"][0]["directiveId"], "u");
}

#[gpui::test]
fn the_import_flow_reports_what_it_found(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, quiet());
    assert!(!drawn(vcx, "directive-diff-scan-note"));
    click_below_the_fold(vcx, "directive-diff-scan");
    let imports = harness.calls_of(methods::IMPORT_DIRECTIVES);
    assert_eq!(imports.len(), 1);
    assert_eq!((imports[0]["spaceId"].as_str(), imports[0]["projectItemId"].as_str()), (Some("s1"), Some(API)));
    assert!(drawn(vcx, "directive-diff-scan-note"), "Found 1 on dev");
    let note = harness.view.read_with(vcx, |view, cx| view.store().read(cx).note("import").map(str::to_owned));
    assert_eq!(note.as_deref(), Some("Found 1 on dev"));
}
