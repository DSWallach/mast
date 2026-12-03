use std::sync::{Arc, Mutex};

use gpui::{Entity, VisualTestContext};
use mast_rpc::{RpcError, methods};
use serde_json::{Value, json};

use super::super::chat_item_tests::{draw, has, mount};
use super::*;
use crate::work_outline::actions::WorkOutlineActions;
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

/// Two user-cited changes and an agent proposal, all awaiting review.
fn pending_ledger() -> Vec<Value> {
    vec![
        row_json("u", "D-21", "provisional", 3_000),
        row_json("a", "D-22", "proposed", 2_000),
        row_json("c", "D-5", "provisional", 4_000),
    ]
}

fn pending_diff() -> Value {
    json!({
        "baseRevisionId": "r7",
        "added": ["u", "a"],
        "changed": [{"id": "c", "label": "D-5", "oldText": "no names", "newText": "rule c"}],
        "carried": ["k"],
    })
}

fn empty_diff() -> Value {
    json!({"baseRevisionId": "r7", "carried": ["k"]})
}

fn device(id: &str) -> mast_proto::Device {
    mast_proto::Device {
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
    }
}

fn quiet() -> Extra {
    Box::new(|_, _| None)
}

struct Setup {
    /// The device this app runs on; the chat lives on `device`.
    local: &'static str,
    ledger: Vec<Value>,
    diff: Value,
    project: bool,
    extra: Extra,
}

impl Setup {
    fn new(ledger: Vec<Value>, diff: Value) -> Self {
        Self { local: "device", ledger, diff, project: true, extra: quiet() }
    }
}

/// The hand-off dialog of `CHAT_API` open over a scripted host.
fn open_dialog(cx: &mut gpui::TestAppContext, setup: Setup) -> (Entity<Shell>, &mut VisualTestContext, Calls) {
    let project = setup.project;
    let (shell, vcx) = mount(cx, CHAT_API, false, move |snapshot| {
        for item in &mut snapshot.items {
            if item.id == API {
                item.is_project = project;
            }
        }
    });
    let calls: Calls = Arc::default();
    let Setup { local, ledger, diff, extra, .. } = setup;
    let sink = calls.clone();
    let actions = WorkOutlineActions::scripted(Arc::new(move |method, params| {
        sink.lock().unwrap().push((method.to_owned(), params.clone()));
        if let Some(reply) = extra(method, &params) {
            return reply;
        }
        Ok(match method {
            methods::LIST_DIRECTIVES => json!({
                "directives": ledger,
                "approvedBase": {"revisionId": "r7", "generation": 7, "approvedAt": NOW - 30 * HOUR},
            }),
            methods::GET_DIRECTIVE_SET if params.get("revisionId").is_some() => {
                json!({"revision": {"id": "r7", "generation": 7, "hash": "h7"}, "current": [], "currentHash": ""})
            }
            methods::GET_DIRECTIVE_SET => {
                json!({"revision": {"id": "r9", "generation": 9, "hash": "h9"}, "current": [], "currentHash": "H9"})
            }
            methods::COMPARE_DIRECTIVE_SETS => diff.clone(),
            methods::HAND_OFF_ORCHESTRATOR => {
                json!({"chatId": "successor", "messageId": "m", "commandId": "c", "executionRoot": "/work", "state": "queued"})
            }
            _ => json!({}),
        })
    }));
    shell.update(vcx, |shell, cx| {
        shell.state.update(cx, |state, _| {
            state.local_device_id = Some(local.into());
            state.devices = vec![device("device"), device("laptop")];
            state.work_outline_actions_override = Some(actions);
        });
        shell.open_hand_off(CHAT_API.into(), cx);
    });
    draw(vcx);
    (shell, vcx, calls)
}

fn calls_of(calls: &Calls, method: &str) -> Vec<Value> {
    calls.lock().unwrap().iter().filter(|(m, _)| m == method).map(|(_, p)| p.clone()).collect()
}

/// Confirm, as the Hand off button does.
fn submit(shell: &Entity<Shell>, vcx: &mut VisualTestContext) {
    shell.update(vcx, |shell, cx| shell.submit_hand_off(cx));
    vcx.run_until_parked();
    draw(vcx);
}

/// The Accept all checkbox, as a click on it does.
fn toggle(shell: &Entity<Shell>, vcx: &mut VisualTestContext) {
    shell.update(vcx, |shell, cx| shell.toggle_hand_off_directive_accept(cx));
    draw(vcx);
}

fn accept_checked(shell: &Entity<Shell>, vcx: &mut VisualTestContext) -> Option<bool> {
    shell.read_with(vcx, |shell, _| match shell.work_outline_modal.as_ref() {
        Some(WorkOutlineModal::HandOff(dialog)) => dialog.directives.as_ref().map(|directives| directives.accept),
        _ => None,
    })
}

fn reviewed_ids(call: &Value) -> Vec<String> {
    let mut ids: Vec<String> = call["decisions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|decision| decision["directiveId"].as_str().unwrap().to_owned())
        .collect();
    ids.sort();
    ids
}

/// The order the calls were made in, by method.
fn order(calls: &Calls) -> Vec<String> {
    calls
        .lock()
        .unwrap()
        .iter()
        .map(|(method, _)| method.clone())
        .filter(|method| method == methods::REVIEW_DIRECTIVES || method == methods::HAND_OFF_ORCHESTRATOR)
        .collect()
}

#[gpui::test]
fn block_shown_only_when_diff_nonempty(cx: &mut gpui::TestAppContext) {
    let (_shell, vcx, calls) = open_dialog(cx, Setup::new(pending_ledger(), pending_diff()));
    assert!(has(vcx, "hand-off-directive-diff"), "a change since the approved base shows the block");
    assert!(has(vcx, "hand-off-directive-accept"));
    assert!(has(vcx, "hand-off-directive-open-diff"));
    assert!(has(vcx, "hand-off-dialog"), "inside the dialog as before");
    assert!(!calls_of(&calls, methods::COMPARE_DIRECTIVE_SETS).is_empty());
}

/// The dialog over long directive text in a `height` high window, optionally crowded with workers and
/// an error line. The buttons must be inside both the dialog and the window, and the body must scroll.
fn assert_dialog_fits(cx: &mut gpui::TestAppContext, height: f32, crowded: bool) {
    let long = "never ship a change to the approved directive set without recording who asked for it and why ".repeat(6);
    let ids: Vec<String> = (0..8).map(|n| format!("r{n}")).collect();
    let ledger: Vec<Value> = ids
        .iter()
        .enumerate()
        .map(|(n, id)| {
            let mut row = row_json(id, &format!("D-{}", 30 + n), "proposed", 1_000);
            row["text"] = json!(long);
            row
        })
        .collect();
    let diff = json!({"baseRevisionId": "r7", "added": ids, "carried": ["k"]});
    let (shell, vcx, _calls) = open_dialog(cx, Setup::new(ledger, diff));
    if crowded {
        shell.update(vcx, |shell, cx| {
            if let Some(WorkOutlineModal::HandOff(dialog)) = shell.work_outline_modal.as_mut() {
                dialog.workers = (0..12).map(|n| crate::shell::hand_off_ui::HandOffWorker { title: format!("Worker {n}: finishing a long running task"), status: None, requests: Some(0) }).collect();
                dialog.error = Some(long.clone());
            }
            cx.notify();
        });
    }
    vcx.simulate_resize(gpui::size(gpui::px(800.0), gpui::px(height)));
    draw(vcx);
    let window = vcx.update(|window, _| window.viewport_size());
    let bounds = |vcx: &mut VisualTestContext, selector: &'static str| vcx.debug_bounds(selector).expect(selector);
    let rows = bounds(vcx, "hand-off-directive-rows");
    let max = gpui::px(ROWS_MAX_HEIGHT);
    assert!(rows.size.height <= max, "rows are {:?} high, over their {max:?} budget", rows.size.height);
    let content = bounds(vcx, "hand-off-directive-rows-content");
    assert!(content.size.height > rows.size.height, "the rows scroll: content {:?} in a {:?} list", content.size.height, rows.size.height);
    let body = bounds(vcx, "hand-off-body");
    assert!(body.size.height > gpui::px(0.0), "the body keeps some height in a {height}px window");
    let dialog = bounds(vcx, "hand-off-dialog");
    assert!(dialog.size.height <= window.height, "the dialog is {:?} high in a {:?} window", dialog.size.height, window.height);
    for selector in ["hand-off-cancel", "hand-off-submit"] {
        let button = bounds(vcx, selector);
        assert!(button.bottom() <= window.height && button.right() <= window.width, "{selector} is outside the window");
        assert!(button.bottom() <= dialog.bottom() && button.top() >= dialog.top(), "{selector} is outside the dialog");
    }
    assert!(rows.right() <= dialog.right(), "the list stays inside the dialog");
    let first = bounds(vcx, "hand-off-directive-row-D-30");
    assert!(first.right() <= rows.right(), "long lines wrap inside the list: row ends at {:?}, list at {:?}", first.right(), rows.right());
    assert!(first.size.height > gpui::px(40.0), "a long directive wraps onto several lines");
}

#[gpui::test]
fn long_directive_text_stays_bounded_in_a_small_window(cx: &mut gpui::TestAppContext) {
    assert_dialog_fits(cx, 520.0, false);
}

#[gpui::test]
fn the_buttons_stay_visible_in_a_short_window_with_workers_and_an_error(cx: &mut gpui::TestAppContext) {
    assert_dialog_fits(cx, 400.0, true);
}

#[gpui::test]
fn the_block_is_absent_when_nothing_changed_or_there_is_no_project(cx: &mut gpui::TestAppContext) {
    let (_shell, vcx, _calls) = open_dialog(cx, Setup::new(pending_ledger(), empty_diff()));
    assert!(!has(vcx, "hand-off-directive-diff"), "an empty diff has no block");
    assert!(!has(vcx, "hand-off-directive-accept"));
    assert!(has(vcx, "hand-off-dialog"));
}

#[gpui::test]
fn without_a_project_the_dialog_is_exactly_what_it_was(cx: &mut gpui::TestAppContext) {
    let (shell, vcx, calls) = open_dialog(cx, Setup { project: false, ..Setup::new(pending_ledger(), pending_diff()) });
    assert!(!has(vcx, "hand-off-directive-diff"));
    assert_eq!(accept_checked(&shell, vcx), None, "no directive state at all");
    for method in [methods::LIST_DIRECTIVES, methods::GET_DIRECTIVE_SET, methods::COMPARE_DIRECTIVE_SETS] {
        assert!(calls_of(&calls, method).is_empty(), "{method} is not asked for a chat with no project");
    }
    submit(&shell, vcx);
    assert_eq!(order(&calls), [methods::HAND_OFF_ORCHESTRATOR]);
}

#[gpui::test]
fn accept_all_checked_by_default(cx: &mut gpui::TestAppContext) {
    let (shell, vcx, _calls) = open_dialog(cx, Setup::new(pending_ledger(), pending_diff()));
    assert_eq!(accept_checked(&shell, vcx), Some(true));
    toggle(&shell, vcx);
    assert_eq!(accept_checked(&shell, vcx), Some(false), "a click unchecks it");
    toggle(&shell, vcx);
    assert_eq!(accept_checked(&shell, vcx), Some(true));
}

#[gpui::test]
fn confirm_reviews_then_hands_off(cx: &mut gpui::TestAppContext) {
    let (shell, vcx, calls) = open_dialog(cx, Setup::new(pending_ledger(), pending_diff()));
    submit(&shell, vcx);
    assert_eq!(order(&calls), [methods::REVIEW_DIRECTIVES, methods::HAND_OFF_ORCHESTRATOR], "the review comes first");
    let reviews = calls_of(&calls, methods::REVIEW_DIRECTIVES);
    assert_eq!(reviewed_ids(&reviews[0]), ["a", "c", "u"], "the ids the block showed, explicitly");
    assert!(reviews[0].get("acceptAll").is_none());
    assert_eq!(reviews[0]["projectItemId"], API);
    assert!(reviews[0].get("targetDeviceId").is_none(), "a hand-off on this device needs no target");
    assert_eq!(calls_of(&calls, methods::HAND_OFF_ORCHESTRATOR).len(), 1);
    shell.read_with(vcx, |shell, _| assert!(shell.work_outline_modal.is_none(), "the hand-off completed"));
}

#[gpui::test]
fn unchecked_skips_review(cx: &mut gpui::TestAppContext) {
    let (shell, vcx, calls) = open_dialog(cx, Setup::new(pending_ledger(), pending_diff()));
    toggle(&shell, vcx);
    submit(&shell, vcx);
    assert_eq!(order(&calls), [methods::HAND_OFF_ORCHESTRATOR], "unchecked writes no review");
}

#[gpui::test]
fn cancel_before_confirm_writes_nothing(cx: &mut gpui::TestAppContext) {
    let (shell, vcx, calls) = open_dialog(cx, Setup::new(pending_ledger(), pending_diff()));
    vcx.update(|window, cx| shell.update(cx, |shell, cx| shell.cancel_work_outline_modal(window, cx)));
    shell.read_with(vcx, |shell, _| assert!(shell.work_outline_modal.is_none()));
    assert!(order(&calls).is_empty());
    assert!(calls_of(&calls, methods::WORK_OUTLINE_MUTATE).is_empty());
}

#[gpui::test]
fn records_base_when_nothing_is_pending(cx: &mut gpui::TestAppContext) {
    // Rows already auto-confirmed or approved elsewhere: nothing to approve, but the diff still shows.
    let approved = vec![row_json("u", "D-21", "approved", 3_000), row_json("a", "D-22", "approved", 2_000), row_json("c", "D-5", "approved", 4_000)];
    let (shell, vcx, calls) = open_dialog(cx, Setup::new(approved, pending_diff()));
    assert!(has(vcx, "hand-off-directive-diff"));
    assert!(calls_of(&calls, methods::WORK_OUTLINE_MUTATE).is_empty(), "nothing is recorded before Confirm");
    submit(&shell, vcx);
    assert_eq!(order(&calls), [methods::HAND_OFF_ORCHESTRATOR], "no row to approve, so no review");
    let recorded: Vec<Value> = calls_of(&calls, methods::WORK_OUTLINE_MUTATE)
        .into_iter()
        .filter(|params| params["op"] == "recordDirectiveSetRevision")
        .collect();
    assert_eq!(recorded.len(), 1, "the dialog block would otherwise never clear");
    assert_eq!(recorded[0]["approved"], true);
}

#[gpui::test]
fn load_failure_is_not_blocking(cx: &mut gpui::TestAppContext) {
    let broken: Extra = Box::new(|method, _| {
        (method == methods::LIST_DIRECTIVES).then(|| Err(RpcError::Failed("work-outline/invalid: boom".into())))
    });
    let (shell, vcx, calls) = open_dialog(cx, Setup { extra: broken, ..Setup::new(pending_ledger(), pending_diff()) });
    assert!(has(vcx, "hand-off-directive-error"), "a muted line says the changes could not be loaded");
    assert!(!has(vcx, "hand-off-directive-accept"), "and there is no checkbox");
    assert!(!has(vcx, "hand-off-directive-diff"));
    submit(&shell, vcx);
    assert_eq!(order(&calls), [methods::HAND_OFF_ORCHESTRATOR], "the hand-off proceeds exactly as today");
    shell.read_with(vcx, |shell, _| assert!(shell.work_outline_modal.is_none()));
}

#[gpui::test]
fn review_failure_does_not_block(cx: &mut gpui::TestAppContext) {
    let moved: Extra = Box::new(|method, _| {
        (method == methods::REVIEW_DIRECTIVES).then(|| Err(RpcError::Failed("work-outline/invalid: Directive D-21 is not in force".into())))
    });
    let (shell, vcx, calls) = open_dialog(cx, Setup { extra: moved, ..Setup::new(pending_ledger(), pending_diff()) });
    submit(&shell, vcx);
    assert_eq!(order(&calls), [methods::REVIEW_DIRECTIVES, methods::HAND_OFF_ORCHESTRATOR], "the hand-off runs whatever the review said");
    shell.read_with(vcx, |shell, _| {
        assert!(shell.work_outline_modal.is_none());
        let notice = shell.notice.as_ref().expect("a completion notice");
        assert!(notice.text.to_string().contains("3 directive changes still need review"), "{}", notice.text);
    });
}

#[gpui::test]
fn lost_reply_after_review(cx: &mut gpui::TestAppContext) {
    // The review applied and the hand-off reply was lost: the first Confirm leaves the dialog open.
    let lost: Extra = Box::new(|method, _| {
        (method == methods::HAND_OFF_ORCHESTRATOR).then(|| Err(RpcError::Failed("work-outline/invalid: host unavailable".into())))
    });
    let (shell, vcx, calls) = open_dialog(cx, Setup { extra: lost, ..Setup::new(pending_ledger(), pending_diff()) });
    submit(&shell, vcx);
    shell.read_with(vcx, |shell, _| assert!(shell.work_outline_modal.is_some(), "the dialog stays open on an error"));
    submit(&shell, vcx);
    let reviews = calls_of(&calls, methods::REVIEW_DIRECTIVES);
    assert_eq!(reviews.len(), 2, "a retry repeats the review");
    assert_eq!(reviews[0]["operationId"], reviews[1]["operationId"], "the same ids are the same write: a silent skip");
}

#[gpui::test]
fn review_targets_the_hand_off_host(cx: &mut gpui::TestAppContext) {
    // This app runs on the laptop; the chat, and so the hand-off, runs on `device`.
    let (shell, vcx, calls) = open_dialog(cx, Setup { local: "laptop", ..Setup::new(pending_ledger(), pending_diff()) });
    submit(&shell, vcx);
    assert_eq!(order(&calls), [methods::REVIEW_DIRECTIVES, methods::HAND_OFF_ORCHESTRATOR], "before the hand-off");
    let reviews = calls_of(&calls, methods::REVIEW_DIRECTIVES);
    assert_eq!(reviews[0]["targetDeviceId"], "device", "the review lands where the successor's prompt is rendered");
}

#[gpui::test]
fn open_diff_cannot_replace_a_dialog_whose_hand_off_is_running(cx: &mut gpui::TestAppContext) {
    let (shell, vcx, _calls) = open_dialog(cx, Setup::new(pending_ledger(), pending_diff()));
    let space_id = shell
        .read_with(vcx, |shell, _| match shell.work_outline_modal.as_ref() {
            Some(WorkOutlineModal::HandOff(dialog)) => dialog.directives.as_ref().map(|directives| directives.space_id.clone()),
            _ => None,
        })
        .expect("the dialog holds the directive state");
    let set_submitting = |shell: &Entity<Shell>, vcx: &mut VisualTestContext, submitting: bool| {
        shell.update(vcx, |shell, _| {
            if let Some(WorkOutlineModal::HandOff(dialog)) = shell.work_outline_modal.as_mut() {
                dialog.submitting = submitting;
            }
        });
    };
    set_submitting(&shell, vcx, true);
    shell.update(vcx, |shell, cx| shell.open_directive_diff(space_id.clone(), API.into(), cx));
    shell.read_with(vcx, |shell, _| {
        assert!(
            matches!(shell.work_outline_modal, Some(WorkOutlineModal::HandOff(_))),
            "the hand-off finishes through its own dialog"
        );
    });
    set_submitting(&shell, vcx, false);
    shell.update(vcx, |shell, cx| shell.open_directive_diff(space_id, API.into(), cx));
    shell.read_with(vcx, |shell, _| {
        assert!(matches!(shell.work_outline_modal, Some(WorkOutlineModal::DirectiveDiff(_))), "otherwise it opens");
    });
}

#[gpui::test]
fn a_failed_later_group_reports_only_the_rows_it_left_unreviewed(cx: &mut gpui::TestAppContext) {
    let total = model::CHUNK_SIZE + 6;
    let ids: Vec<String> = (0..total).map(|n| format!("r{n:03}")).collect();
    let ledger: Vec<Value> = ids.iter().enumerate().map(|(n, id)| row_json(id, &format!("D-{n}"), "provisional", 1_000 + n as i64)).collect();
    let diff = json!({"baseRevisionId": "r7", "added": ids, "carried": ["k"]});
    let reviews = Arc::new(Mutex::new(0_usize));
    let seen = reviews.clone();
    let second_fails: Extra = Box::new(move |method, _| {
        if method != methods::REVIEW_DIRECTIVES {
            return None;
        }
        let mut seen = seen.lock().unwrap();
        *seen += 1;
        (*seen > 1).then(|| Err(RpcError::Failed("work-outline/invalid: Directive D-70 is not pending".into())))
    });
    let (shell, vcx, calls) = open_dialog(cx, Setup { extra: second_fails, ..Setup::new(ledger, diff) });
    submit(&shell, vcx);
    assert_eq!(calls_of(&calls, methods::REVIEW_DIRECTIVES).len(), 2, "the first group landed, the second failed");
    assert_eq!(calls_of(&calls, methods::HAND_OFF_ORCHESTRATOR).len(), 1, "the hand-off runs anyway");
    shell.read_with(vcx, |shell, _| {
        let notice = shell.notice.as_ref().expect("a completion notice");
        assert!(notice.text.to_string().contains("6 directive changes still need review"), "{}", notice.text);
    });
}
