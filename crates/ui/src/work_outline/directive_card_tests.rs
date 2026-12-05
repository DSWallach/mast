use std::sync::{Arc, Mutex};

use gpui::{AppContext, TestAppContext, VisualTestContext};
use mast_proto::work_outline_user_actions::{RequestFact, UserActionKind, UserActionPriority};
use mast_rpc::{RpcError, methods};
use serde_json::{Value, json};

use super::*;
use crate::state::AppState;
use crate::work_outline::actions::{FakeCall, WorkOutlineActions};
use crate::work_outline::required_actions::fixture::request;
use crate::work_outline::required_actions::{RequestScope, SpaceSnapshot};
use crate::work_outline::store::{fixture_ids::*, fixture_snapshot};

type Calls = Arc<Mutex<Vec<(String, Value)>>>;
type Extra = Box<dyn Fn(&str, &Value) -> Option<Result<Value, RpcError>> + Send + Sync>;

const NOW: i64 = 1_800_000_000_000;
const HOUR: i64 = 3_600_000;
const CARD_ID: &str = "req-card";

/// One ledger row of the card's project, created `age_ms` before `NOW`.
fn row_json(id: &str, label: &str, state: &str, age_ms: i64) -> Value {
    let (status, extra) = match state {
        "proposed" => (json!({"state": "proposed"}), json!({"source": {"kind": "agent", "chatId": "c1"}})),
        "provisional" => (
            json!({"state": "active"}),
            json!({"provisional": true, "source": {"kind": "userMessage", "chatId": "c", "messageId": "m"}}),
        ),
        "superseded" => (json!({"state": "superseded", "by": ["u", "v"], "at": 5}), json!({"review": {"at": 1}})),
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

/// D-21 and D-23 (user-cited) replace D-7; D-22 is an agent proposal; D-5 changed.
fn ledger() -> Vec<Value> {
    vec![
        row_json("u", "D-21", "provisional", 3_000),
        row_json("v", "D-23", "provisional", 2_000),
        row_json("a", "D-22", "proposed", 1_500),
        row_json("c", "D-5", "provisional", 4_000),
        row_json("s", "D-7", "superseded", 9_000),
        row_json("k", "D-1", "approved", 9_000),
    ]
}

fn diff() -> Value {
    json!({
        "baseRevisionId": "r7",
        "added": ["u", "v", "a"],
        "dropped": [{"id": "s", "label": "D-7", "text": "old slots", "status": {"state": "superseded", "by": ["u", "v"], "at": 5}}],
        "changed": [{"id": "c", "label": "D-5", "oldText": "no names", "newText": "rule c"}],
        "carried": ["k"],
    })
}

/// Reviews change the scripted ledger the way the engine would.
fn apply_review(ledger: &mut [Value], params: &Value) {
    for decision in params["decisions"].as_array().cloned().unwrap_or_default() {
        let id = decision["directiveId"].as_str().unwrap_or_default().to_owned();
        let Some(row) = ledger.iter_mut().find(|row| row["id"] == id.as_str()) else { continue };
        match decision["action"].as_str() {
            Some("approve") | Some("edit") => {
                row["status"] = json!({"state": "active"});
                row.as_object_mut().unwrap().remove("provisional");
                row["review"] = json!({"at": 1});
                if let Some(text) = decision["text"].as_str() {
                    row["text"] = json!(text);
                }
            }
            Some("reject") => row["status"] = json!({"state": "rejected"}),
            _ => {}
        }
    }
}

fn card_request() -> mast_proto::UserActionRequestView {
    let mut card = request(CARD_ID, "s1", API, "", "Hand-off contents: API");
    card.kind = Some(UserActionKind::Review);
    card.priority = Some(UserActionPriority::Fyi);
    card.origin_kind = mast_proto::UserActionOriginKind::System;
    card.dedupe_key = Some(format!("directives:{API}"));
    card.facts = vec![
        RequestFact { label: "New".into(), value: "3".into() },
        RequestFact { label: "Changed".into(), value: "1".into() },
        RequestFact { label: "Auto-confirms at".into(), value: (NOW + 20 * HOUR).to_string() },
    ];
    card
}

fn snapshot() -> mast_proto::WorkOutlineSnapshot {
    let mut snapshot = fixture_snapshot("s1");
    for item in &mut snapshot.items {
        if item.id == API {
            item.is_project = true;
        }
    }
    snapshot.user_action_requests = vec![card_request()];
    snapshot
}

struct Harness {
    list: Entity<RequiredActionsList>,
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

fn drawn(vcx: &mut VisualTestContext, selector: &str) -> bool {
    let selector: &'static str = Box::leak(selector.to_owned().into_boxed_str());
    vcx.debug_bounds(selector).is_some()
}

fn quiet() -> Extra {
    Box::new(|_, _| None)
}

fn harness(cx: &mut TestAppContext, global: bool, extra: Extra) -> (Harness, &mut VisualTestContext) {
    harness_in(cx, RequestScope::Global, global, extra)
}

/// The list drawn once, with every card at its first-visit collapsed state.
fn harness_unopened(
    cx: &mut TestAppContext,
    scope: RequestScope,
    global: bool,
    extra: Extra,
) -> (Harness, &mut VisualTestContext) {
    cx.update(|cx| {
        gpui_base::init(cx);
        // These tests click rows anywhere in the card, so they lift the R13 cap;
        // a_long_card_stops_at_the_cap_with_open_diff_inside checks the cap itself.
        let mut theme = Theme::default();
        theme.ui_style.tokens.needs_card_max_h = 100_000.0;
        cx.set_global(theme);
    });
    let rows = Arc::new(Mutex::new(ledger()));
    let calls: Calls = Arc::default();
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
                    "approvedBase": {"revisionId": "r7", "generation": 7, "approvedAt": NOW - 30 * HOUR},
                }),
                methods::GET_DIRECTIVE_SET if params.get("revisionId").is_some() => {
                    json!({"revision": {"id": "r7", "generation": 7, "hash": "h7"}, "current": [], "currentHash": ""})
                }
                methods::GET_DIRECTIVE_SET => {
                    json!({"revision": {"id": "r9", "generation": 9, "hash": "h9"}, "current": [], "currentHash": "H9"})
                }
                methods::COMPARE_DIRECTIVE_SETS => diff(),
                methods::REVIEW_DIRECTIVES => {
                    apply_review(&mut rows.lock().unwrap(), &params);
                    json!({})
                }
                _ => json!({}),
            })
        })
    };
    let state = cx.new(|_| AppState::new());
    state.update(cx, |state, _| {
        state.local_device_id = Some("dev".into());
        state.devices = vec![mast_proto::Device {
            id: "dev".into(),
            name: "dev".into(),
            platform: "macos".into(),
            last_seen_at: None,
            created_at: None,
            version: None,
            cursor_sdk_version: None,
            capabilities: vec![
                mast_proto::capabilities::DIRECTIVE_LEDGER_V1.to_owned(),
                mast_proto::capabilities::DIRECTIVE_RETIRE_V1.to_owned(),
            ],
        }];
        state.work_outline_actions_override = Some(WorkOutlineActions::scripted(call));
    });
    let store = cx.update(|cx| store_for(&state, "s1", Some(API), cx));
    store.update(cx, |store, _| store.set_clock(Arc::new(|| NOW)));
    let (list, vcx) = cx.add_window_view({
        let state = state.clone();
        move |_, cx| RequiredActionsList::new(state, scope, global, cx)
    });
    vcx.simulate_resize(gpui::size(gpui::px(900.0), gpui::px(9000.0)));
    list.update(vcx, |list, cx| {
        list.set_data(
            vec![SpaceSnapshot { space_id: "s1".into(), label: "alpha".into(), snapshot: Arc::new(snapshot()) }],
            Arc::default(),
        );
        cx.notify();
    });
    draw(vcx);
    (Harness { list, calls, rows }, vcx)
}

/// The list with the project's card expanded, the state most tests start from.
fn harness_in(
    cx: &mut TestAppContext,
    scope: RequestScope,
    global: bool,
    extra: Extra,
) -> (Harness, &mut VisualTestContext) {
    let (harness, vcx) = harness_unopened(cx, scope, global, extra);
    harness.list.update(vcx, |list, cx| list.set_card_collapsed(API, false, cx));
    draw(vcx);
    (harness, vcx)
}

impl Harness {
    fn calls_of(&self, method: &str) -> Vec<Value> {
        self.calls.lock().unwrap().iter().filter(|(m, _)| m == method).map(|(_, p)| p.clone()).collect()
    }

    fn mutations(&self, op: &str) -> Vec<Value> {
        self.calls_of(methods::WORK_OUTLINE_MUTATE).into_iter().filter(|p| p["op"] == op).collect()
    }

    fn reviewed_ids(&self, call: usize) -> Vec<String> {
        let mut ids: Vec<String> = self.calls_of(methods::REVIEW_DIRECTIVES)[call]["decisions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|decision| decision["directiveId"].as_str().unwrap().to_owned())
            .collect();
        ids.sort();
        ids
    }
}

fn card_selector() -> String {
    format!("directive-card-{API}")
}

/// A per-card selector: `directive-card-<name>-<project>`.
fn card_sel(name: &str) -> String {
    format!("directive-card-{name}-{API}")
}

/// A row of the card: `directive-card-row-<project>-<suffix>`, suffix starting with the label.
fn row_sel(suffix: &str) -> String {
    format!("directive-card-row-{API}-{suffix}")
}

#[gpui::test]
fn directive_card_starts_collapsed(cx: &mut TestAppContext) {
    let (_harness, vcx) = harness_unopened(cx, RequestScope::Global, true, quiet());
    assert!(drawn(vcx, &card_selector()), "the card header is drawn");
    assert!(drawn(vcx, &card_sel("expand")), "Review opens it");
    assert!(!drawn(vcx, &card_sel("accept-all")), "its buttons stay hidden until it is opened");
}

/// Review opens the card with the real R13 cap in place (the ui-flows click it).
#[gpui::test]
fn review_opens_the_capped_card(cx: &mut TestAppContext) {
    let (harness, vcx) = harness_unopened(cx, RequestScope::Global, true, quiet());
    vcx.update(|_, cx| cx.set_global(Theme::default()));
    harness.list.update(vcx, |_, cx| cx.notify());
    draw(vcx);
    click(vcx, &card_sel("expand"));
    assert!(drawn(vcx, &card_sel("accept-all")), "Review opens the capped card");
    assert!(drawn(vcx, &card_sel("open-diff")), "with Open diff in its action row");
}

#[gpui::test]
fn reopening_directives_resets_the_card(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, true, quiet());
    assert!(drawn(vcx, &card_sel("accept-all")), "opened");
    harness.list.update(vcx, |list, cx| list.collapse_nested(cx));
    draw(vcx);
    assert!(!drawn(vcx, &card_sel("accept-all")), "closing the section folds the card");
    assert!(drawn(vcx, &card_sel("expand")), "and shows Review again");
}

#[gpui::test]
fn buttons_present_and_generic_ones_absent(cx: &mut TestAppContext) {
    let (_harness, vcx) = harness(cx, true, quiet());
    assert!(drawn(vcx, &card_selector()), "the card is drawn for the project");
    for selector in [
        card_sel("accept-all"),
        card_sel("accept-user"),
        card_sel("open-diff"),
        card_sel("review-later"),
        card_sel("group-new"),
        card_sel("group-dropped"),
        card_sel("group-changed"),
        format!("directive-chip-new-{API}"),
        format!("directive-chip-dropped-{API}"),
        format!("directive-chip-changed-{API}"),
        format!("directive-chip-carried-{API}"),
        format!("directive-card-source-{API}"),
        card_sel("facts"),
    ] {
        assert!(drawn(vcx, &selector), "{selector}");
    }
    for selector in [
        row_sel("D-21-approve"),
        row_sel("D-21-edit"),
        row_sel("D-21-reject"),
        row_sel("D-22-approve"),
        row_sel("D-22-edit"),
        row_sel("D-22-reject"),
        row_sel("D-7-approve"),
        row_sel("D-7-reject"),
        row_sel("D-21-state-provisional"),
        row_sel("D-22-state-proposed"),
        row_sel("D-7-state-superseded"),
        row_sel("D-21-timer"),
        row_sel("D-22-timer"),
    ] {
        assert!(drawn(vcx, &selector), "{selector}");
    }
    assert!(!drawn(vcx, &row_sel("D-1")), "carried rows are not listed on the card");
    for generic in ["approve", "decision", "resolve", "open"] {
        assert!(!drawn(vcx, &format!("required-actions-{generic}-{CARD_ID}")), "no generic {generic} button");
    }
    assert!(drawn(vcx, &format!("required-actions-row-{CARD_ID}")), "it is still one row of the list");
}

#[gpui::test]
fn accept_all_sends_one_review_with_ids(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, true, quiet());
    click(vcx, &card_sel("accept-all"));
    let reviews = harness.calls_of(methods::REVIEW_DIRECTIVES);
    assert_eq!(reviews.len(), 1, "one call is one review");
    assert_eq!(harness.reviewed_ids(0), ["a", "c", "u", "v"], "exactly the pending rows the card showed");
    assert!(reviews[0]["decisions"].as_array().unwrap().iter().all(|decision| decision["action"] == "approve"));
    assert!(reviews[0].get("acceptAll").is_none(), "explicit ids, never acceptAll");
    assert_eq!(reviews[0]["projectItemId"], API);
    assert_eq!(reviews[0]["reviewId"], CARD_ID, "the review answers the card");
}

#[gpui::test]
fn accept_user_only_leaves_agent_rows(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, true, quiet());
    click(vcx, &card_sel("accept-user"));
    assert_eq!(harness.reviewed_ids(0), ["c", "u", "v"], "the agent proposal stays");
    assert_eq!(harness.rows.lock().unwrap()[2]["status"]["state"], "proposed");
}

#[gpui::test]
fn accept_buttons_disabled_while_editing(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, true, quiet());
    click(vcx, &row_sel("D-22-edit"));
    assert!(drawn(vcx, &row_sel("D-22-save")));
    click(vcx, &card_sel("accept-all"));
    click(vcx, &card_sel("accept-user"));
    assert!(harness.calls_of(methods::REVIEW_DIRECTIVES).is_empty(), "an open Edit field disables both");
    click(vcx, &row_sel("D-22-cancel"));
    click(vcx, &card_sel("accept-all"));
    assert_eq!(harness.calls_of(methods::REVIEW_DIRECTIVES).len(), 1);
}

fn set_edit_text(harness: &Harness, vcx: &mut VisualTestContext, text: String) {
    harness.list.update(vcx, |list, cx| {
        let input = list.directive_cards.get(API).unwrap().edit.as_ref().unwrap().input.clone();
        input.update(cx, |input, cx| input.set_text(text, cx));
    });
}

#[gpui::test]
fn edit_saves_and_cancel_writes_nothing(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, true, quiet());
    click(vcx, &row_sel("D-22-edit"));
    click(vcx, &row_sel("D-22-cancel"));
    assert!(harness.calls_of(methods::REVIEW_DIRECTIVES).is_empty(), "Cancel writes nothing");
    assert!(!drawn(vcx, &row_sel("D-22-save")));

    click(vcx, &row_sel("D-22-edit"));
    set_edit_text(&harness, vcx, "x".repeat(401));
    click(vcx, &row_sel("D-22-save"));
    assert!(harness.calls_of(methods::REVIEW_DIRECTIVES).is_empty(), "more than 400 characters is refused before it is sent");
    assert!(drawn(vcx, &row_sel("D-22-save")), "the field stays open");

    set_edit_text(&harness, vcx, "Run one at a time".into());
    click(vcx, &row_sel("D-22-save"));
    let reviews = harness.calls_of(methods::REVIEW_DIRECTIVES);
    assert_eq!(reviews.len(), 1, "Save sends one edit");
    let decision = &reviews[0]["decisions"][0];
    assert_eq!(
        (decision["action"].as_str(), decision["text"].as_str(), decision["directiveId"].as_str()),
        (Some("edit"), Some("Run one at a time"), Some("a"))
    );
    assert!(!drawn(vcx, &row_sel("D-22-save")), "the field closes on the reply");
}

#[gpui::test]
fn edit_also_approves(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, true, quiet());
    click(vcx, &row_sel("D-22-edit"));
    set_edit_text(&harness, vcx, "Run one at a time".into());
    click(vcx, &row_sel("D-22-save"));
    assert_eq!(harness.rows.lock().unwrap()[2]["status"]["state"], "active", "the engine approves an edited row");
    assert!(drawn(vcx, &row_sel("D-22-state-active")), "and the card shows it in force");
    assert!(!drawn(vcx, &row_sel("D-22-approve")), "no Accept is left on it");
}

#[gpui::test]
fn undo_rejects_every_pending_replacer(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, true, quiet());
    click(vcx, &row_sel("D-7-reject"));
    let reviews = harness.calls_of(methods::REVIEW_DIRECTIVES);
    assert_eq!(reviews.len(), 1, "one call");
    assert_eq!(harness.reviewed_ids(0), ["u", "v"], "both replacers, never the dropped row");
    assert!(reviews[0]["decisions"].as_array().unwrap().iter().all(|decision| decision["action"] == "reject"));
}

#[gpui::test]
fn review_later_writes_nothing(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, true, quiet());
    let before = harness.calls.lock().unwrap().len();
    click(vcx, &card_sel("review-later"));
    assert!(!drawn(vcx, &row_sel("D-21")), "the card folds to its header");
    assert!(drawn(vcx, &card_sel("expand")));
    assert!(harness.calls_of(methods::REVIEW_DIRECTIVES).is_empty());
    assert!(harness.mutations("resolveUserActionRequest").is_empty(), "Review later does not resolve the card");
    assert_eq!(harness.calls.lock().unwrap().len(), before, "and writes and reads nothing");
    click(vcx, &card_sel("expand"));
    assert!(drawn(vcx, &row_sel("D-21")));
}

#[gpui::test]
fn records_approved_revision_when_clear(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, true, quiet());
    assert!(harness.mutations("recordDirectiveSetRevision").is_empty(), "nothing is recorded while rows await review");
    click(vcx, &card_sel("accept-all"));
    let recorded = harness.mutations("recordDirectiveSetRevision");
    assert_eq!(recorded.len(), 1, "once the review leaves nothing pending the set is recorded as approved");
    assert_eq!(recorded[0]["approved"], true);
}

#[gpui::test]
fn sends_no_resolve(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, true, quiet());
    click(vcx, &card_sel("accept-all"));
    let mutate = harness.calls_of(methods::WORK_OUTLINE_MUTATE);
    assert!(
        mutate.iter().all(|params| !params["op"].as_str().unwrap_or_default().to_lowercase().contains("resolve")),
        "the engine is the only closer of the card: {mutate:?}"
    );
}

#[gpui::test]
fn row_changed_since_opened(cx: &mut TestAppContext) {
    let moved: Extra = Box::new(|method, _| {
        (method == methods::REVIEW_DIRECTIVES).then(|| Err(RpcError::Failed("work-outline/invalid: Directive D-21 is not in force".into())))
    });
    let (harness, vcx) = harness(cx, true, moved);
    harness.rows.lock().unwrap()[0] = row_json("u", "D-21", "superseded", 3_000);
    let lists = harness.calls_of(methods::LIST_DIRECTIVES).len();
    click(vcx, &row_sel("D-21-approve"));
    assert_eq!(harness.calls_of(methods::REVIEW_DIRECTIVES).len(), 1, "no retry");
    assert!(harness.calls_of(methods::LIST_DIRECTIVES).len() > lists, "it reloads");
    assert!(drawn(vcx, &row_sel("D-21-state-superseded")), "the row shows its real state");
    assert!(drawn(vcx, &row_sel("D-21-error")), "with a one-line message");
    assert!(drawn(vcx, &row_sel("D-22-approve")), "nothing else changed");
}

#[gpui::test]
fn accept_all_aborts_when_a_row_moved(cx: &mut TestAppContext) {
    let moved: Extra = Box::new(|method, _| {
        (method == methods::REVIEW_DIRECTIVES).then(|| Err(RpcError::Failed("work-outline/invalid: Directive D-21 is not in force".into())))
    });
    let (harness, vcx) = harness(cx, true, moved);
    harness.rows.lock().unwrap()[0] = row_json("u", "D-21", "superseded", 3_000);
    click(vcx, &card_sel("accept-all"));
    assert_eq!(harness.calls_of(methods::REVIEW_DIRECTIVES).len(), 1);
    assert!(drawn(vcx, &card_sel("error")), "the card says N rows changed");
    let error = harness.list.read_with(vcx, |list, cx| {
        list.directive_cards.get(API).unwrap().store().read(cx).error(BATCH_KEY).map(str::to_owned)
    });
    assert_eq!(error.as_deref(), Some("4 rows changed. Review again."));
    assert_eq!(harness.rows.lock().unwrap()[2]["status"]["state"], "proposed", "nothing was applied");
}

#[gpui::test]
fn accept_all_only_accepts_what_was_shown(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, true, quiet());
    // A new agent proposal arrives after the card was drawn and before any reload.
    harness.rows.lock().unwrap().push(row_json("n", "D-30", "proposed", 500));
    click(vcx, &card_sel("accept-all"));
    assert_eq!(harness.reviewed_ids(0), ["a", "c", "u", "v"], "the new row is not accepted");
    let rows = harness.rows.lock().unwrap();
    assert_eq!(rows.last().unwrap()["status"]["state"], "proposed", "it stays for the next review");
}

#[gpui::test]
fn reject_on_approved_offers_retire(cx: &mut TestAppContext) {
    let refuse: Extra = Box::new(|method, _| {
        (method == methods::REVIEW_DIRECTIVES)
            .then(|| Err(RpcError::Failed("work-outline/invalid: Directive D-5 is approved; retire it instead".into())))
    });
    let (harness, vcx) = harness(cx, true, refuse);
    assert!(drawn(vcx, &row_sel("D-5-reject")));
    // Another device approved it meanwhile.
    harness.rows.lock().unwrap()[3] = row_json("c", "D-5", "approved", 4_000);
    click(vcx, &row_sel("D-5-reject"));
    assert!(drawn(vcx, &row_sel("D-5-retire")), "after the reload the row offers Retire");
    assert!(!drawn(vcx, &row_sel("D-5-reject")), "an approved row is never rejected");
}

#[gpui::test]
fn restart_replays_idempotently(cx: &mut TestAppContext) {
    let lost: Extra = Box::new(|method, _| (method == methods::REVIEW_DIRECTIVES).then(|| Ok(json!({}))));
    let (harness, vcx) = harness(cx, true, lost);
    click(vcx, &card_sel("accept-all"));
    click(vcx, &card_sel("accept-all"));
    let reviews = harness.calls_of(methods::REVIEW_DIRECTIVES);
    assert_eq!(reviews.len(), 2, "the engine skipped nothing: the rows are still pending");
    assert_eq!(reviews[0]["operationId"], reviews[1]["operationId"], "the same ids are the same write, so a replay is a silent skip");
    click(vcx, &row_sel("D-22-approve"));
    click(vcx, &row_sel("D-22-approve"));
    let row = harness.calls_of(methods::REVIEW_DIRECTIVES);
    assert_eq!(row[2]["operationId"], row[3]["operationId"], "a row's repeat shares its operation id");
}

#[gpui::test]
fn project_gone(cx: &mut TestAppContext) {
    let gone: Extra = Box::new(|method, _| {
        (method == methods::REVIEW_DIRECTIVES).then(|| Err(RpcError::Failed("work-outline/notFound: no such project".into())))
    });
    let (harness, vcx) = harness(cx, true, gone);
    click(vcx, &card_sel("accept-all"));
    let error = harness.list.read_with(vcx, |list, cx| {
        list.directive_cards.get(API).unwrap().store().read(cx).error(BATCH_KEY).map(str::to_owned)
    });
    assert_eq!(error.as_deref(), Some("This project no longer exists"));
    assert!(drawn(vcx, &card_sel("error")));
}

#[gpui::test]
fn errors_are_shown_in_place(cx: &mut TestAppContext) {
    let off: Extra = Box::new(|method, _| {
        (method == methods::REVIEW_DIRECTIVES).then(|| Err(RpcError::Failed("work-outline/writesDisabled: off".into())))
    });
    let (harness, vcx) = harness(cx, true, off);
    click(vcx, &row_sel("D-21-approve"));
    assert!(drawn(vcx, &row_sel("D-21-error")), "the error sits under the row");
    assert_eq!(harness.calls_of(methods::REVIEW_DIRECTIVES).len(), 1, "nothing is retried automatically");
    click(vcx, &row_sel("D-21-approve"));
    assert_eq!(harness.calls_of(methods::REVIEW_DIRECTIVES).len(), 2, "the buttons are enabled again");
}

#[gpui::test]
fn the_item_page_list_shows_one_compact_line(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, false, quiet());
    assert!(drawn(vcx, &format!("directive-card-line-{API}")), "one line: Hand-off contents, N to review");
    assert!(!drawn(vcx, &card_sel("accept-all")), "no buttons there");
    assert!(!drawn(vcx, &card_selector()));
    assert!(harness.calls_of(methods::LIST_DIRECTIVES).is_empty(), "the line reads nothing from the ledger");
    let events: Arc<Mutex<Vec<RequiredActionsEvent>>> = Arc::default();
    let sink = events.clone();
    vcx.update(|_, cx| {
        cx.subscribe(&harness.list, move |_, event: &RequiredActionsEvent, _| sink.lock().unwrap().push(event.clone())).detach();
    });
    click(vcx, &format!("directive-card-line-{API}"));
    assert_eq!(
        events.lock().unwrap().as_slice(),
        [RequiredActionsEvent::OpenDirectives { space_id: "s1".into(), item_id: API.into() }],
        "it reveals the Directives section"
    );
}

/// What a click on the compact line of the project's card emits on a list of `scope`.
fn line_click_events(cx: &mut TestAppContext, scope: RequestScope) -> Vec<RequiredActionsEvent> {
    let (harness, vcx) = harness_in(cx, scope, false, quiet());
    assert!(drawn(vcx, &format!("directive-card-line-{API}")));
    let events: Arc<Mutex<Vec<RequiredActionsEvent>>> = Arc::default();
    let sink = events.clone();
    vcx.update(|_, cx| {
        cx.subscribe(&harness.list, move |_, event: &RequiredActionsEvent, _| sink.lock().unwrap().push(event.clone())).detach();
    });
    click(vcx, &format!("directive-card-line-{API}"));
    events.lock().unwrap().clone()
}

#[gpui::test]
fn on_a_space_list_the_line_opens_the_project_it_names(cx: &mut TestAppContext) {
    assert_eq!(
        line_click_events(cx, RequestScope::Space("s1".into())),
        [RequiredActionsEvent::OpenItem { space_id: "s1".into(), item_id: API.into() }],
        "another item's card opens that item, not this page's section"
    );
}

#[gpui::test]
fn on_a_parent_projects_page_the_line_opens_the_child(cx: &mut TestAppContext) {
    let parent = RequestScope::Subtree { space_id: "s1".into(), item_id: LAUNCH.into() };
    assert_eq!(
        line_click_events(cx, parent),
        [RequiredActionsEvent::OpenItem { space_id: "s1".into(), item_id: API.into() }]
    );
}

#[gpui::test]
fn on_the_projects_own_page_the_line_reveals_its_section(cx: &mut TestAppContext) {
    let own = RequestScope::Subtree { space_id: "s1".into(), item_id: API.into() };
    assert_eq!(
        line_click_events(cx, own),
        [RequiredActionsEvent::OpenDirectives { space_id: "s1".into(), item_id: API.into() }]
    );
}

#[gpui::test]
fn open_diff_asks_for_the_project(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, true, quiet());
    let events: Arc<Mutex<Vec<RequiredActionsEvent>>> = Arc::default();
    let sink = events.clone();
    vcx.update(|_, cx| {
        cx.subscribe(&harness.list, move |_, event: &RequiredActionsEvent, _| sink.lock().unwrap().push(event.clone())).detach();
    });
    click(vcx, &card_sel("open-diff"));
    assert_eq!(
        events.lock().unwrap().as_slice(),
        [RequiredActionsEvent::OpenDirectiveDiff { space_id: "s1".into(), item_id: API.into() }]
    );
}

#[gpui::test]
fn which_holds_pairs_are_chosen_on_the_card(cx: &mut TestAppContext) {
    let pair = json!({
        "left": {"label": "instruction", "text": "use tabs"},
        "right": {"directiveId": "a", "label": "D-22", "text": "use spaces"},
    });
    let with_pair: Extra = Box::new(move |method, _| {
        (method == methods::LIST_DIRECTIVES).then(|| {
            Ok(json!({
                "directives": ledger(),
                "conflictPairs": [pair.clone()],
                "approvedBase": {"revisionId": "r7", "generation": 7, "approvedAt": NOW - 30 * HOUR},
            }))
        })
    });
    let (harness, vcx) = harness(cx, true, with_pair);
    assert!(drawn(vcx, &format!("directive-card-conflict-{API}-0")), "the card asks which holds");
    click(vcx, &format!("directive-card-conflict-{API}-0-left"));
    let reviews = harness.calls_of(methods::REVIEW_DIRECTIVES);
    assert_eq!(reviews.len(), 1);
    assert_eq!(
        (reviews[0]["decisions"][0]["directiveId"].as_str(), reviews[0]["decisions"][0]["action"].as_str()),
        (Some("a"), Some("reject")),
        "keeping the instruction rejects the pending row"
    );
}

#[gpui::test]
fn a_which_holds_pair_is_dismissed_for_the_session(cx: &mut TestAppContext) {
    let pair = json!({
        "left": {"label": "instruction", "text": "use tabs"},
        "right": {"directiveId": "a", "label": "D-22", "text": "use spaces"},
    });
    let with_pair: Extra = Box::new(move |method, _| {
        (method == methods::LIST_DIRECTIVES).then(|| {
            Ok(json!({
                "directives": ledger(),
                "conflictPairs": [pair.clone()],
                "approvedBase": {"revisionId": "r7", "generation": 7, "approvedAt": NOW - 30 * HOUR},
            }))
        })
    });
    let (harness, vcx) = harness(cx, true, with_pair);
    assert!(drawn(vcx, &format!("directive-card-conflict-{API}-0")));
    click(vcx, &format!("directive-card-conflict-{API}-0-dismiss"));
    assert!(!drawn(vcx, &format!("directive-card-conflict-{API}-0")), "the pair is hidden");
    assert!(harness.calls_of(methods::REVIEW_DIRECTIVES).is_empty(), "nothing is written");
}

/// A `compareDirectiveSets` reply that omits `omit` from `added` once `flag` is set.
fn diff_without(flag: &Arc<std::sync::atomic::AtomicBool>, omit: &'static str) -> Extra {
    let flag = flag.clone();
    Box::new(move |method, _| {
        (method == methods::COMPARE_DIRECTIVE_SETS && flag.load(std::sync::atomic::Ordering::SeqCst)).then(|| {
            let mut shrunk = diff();
            shrunk["added"] = json!(["u", "v", "a"].into_iter().filter(|id| *id != omit).collect::<Vec<_>>());
            Ok(shrunk)
        })
    })
}

/// Read the ledger again, as a deadline or a focus does, and draw.
fn reload(harness: &Harness, vcx: &mut VisualTestContext) {
    let store = harness.list.read_with(vcx, |list, _| list.directive_cards.get(API).unwrap().store());
    store.update(vcx, |store, cx| store.reload(cx));
    vcx.run_until_parked();
    draw(vcx);
}

#[gpui::test]
fn a_lapsed_proposal_the_diff_omits_stays_on_the_card(cx: &mut TestAppContext) {
    let omitted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (harness, vcx) = harness(cx, true, diff_without(&omitted, "a"));
    assert!(drawn(vcx, &row_sel("D-22-approve")));
    // The seven days pass; the engine's diff no longer lists the lapsed proposal.
    harness.rows.lock().unwrap()[2]["status"] = json!({"state": "rejected", "reason": "unreviewed"});
    omitted.store(true, std::sync::atomic::Ordering::SeqCst);
    reload(&harness, vcx);
    assert!(drawn(vcx, &row_sel("D-22-state-lapsed")), "the row stays on the card");
    assert!(drawn(vcx, &row_sel("D-22-timer")), "with its lapsed-unreviewed chip");
    click(vcx, &row_sel("D-22-accept"));
    let reviews = harness.calls_of(methods::REVIEW_DIRECTIVES);
    assert_eq!(reviews.len(), 1, "Accept anyway is reachable");
    assert_eq!(
        (reviews[0]["decisions"][0]["directiveId"].as_str(), reviews[0]["decisions"][0]["action"].as_str()),
        (Some("a"), Some("approve"))
    );
}

#[gpui::test]
fn an_edit_whose_row_left_the_diff_is_closed(cx: &mut TestAppContext) {
    let omitted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (harness, vcx) = harness(cx, true, diff_without(&omitted, "u"));
    click(vcx, &row_sel("D-21-edit"));
    assert!(drawn(vcx, &row_sel("D-21-save")), "the edit field is open");
    omitted.store(true, std::sync::atomic::Ordering::SeqCst);
    reload(&harness, vcx);
    assert!(!drawn(vcx, &row_sel("D-21-save")), "its row is gone");
    let editing = harness.list.read_with(vcx, |list, _| list.directive_cards.get(API).unwrap().edit.is_some());
    assert!(!editing, "so the Accept buttons are not left disabled");
}

#[gpui::test]
fn compact_keeps_the_decision_chips_and_drops_carried(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, true, quiet());
    assert!(drawn(vcx, &format!("directive-chip-carried-{API}")), "carried shows outside Compact");
    vcx.update(|_, cx| cx.set_global(Theme::default().with_ui_style(crate::ui_style::UiStyle::COMPACT)));
    harness.list.update(vcx, |_, cx| cx.notify());
    draw(vcx);
    for slug in ["new", "dropped", "changed"] {
        assert!(drawn(vcx, &format!("directive-chip-{slug}-{API}")), "Compact keeps {slug}");
    }
    assert!(!drawn(vcx, &format!("directive-chip-carried-{API}")), "Compact drops carried");
}

#[gpui::test]
fn a_notice_button_opens_the_directives_section(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, true, quiet());
    let mut notice = request("req-notice", "s1", API, "", "D-10 confirmed itself");
    notice.priority = Some(UserActionPriority::Fyi);
    notice.origin_kind = mast_proto::UserActionOriginKind::System;
    notice.dedupe_key = Some(format!("directive-autoconfirm:{API}"));
    let mut with_notice = snapshot();
    with_notice.user_action_requests.push(notice);
    harness.list.update(vcx, |list, cx| {
        list.set_data(
            vec![SpaceSnapshot { space_id: "s1".into(), label: "alpha".into(), snapshot: Arc::new(with_notice) }],
            Arc::default(),
        );
        cx.notify();
    });
    draw(vcx);
    let events: Arc<Mutex<Vec<RequiredActionsEvent>>> = Arc::default();
    let sink = events.clone();
    vcx.update(|_, cx| {
        cx.subscribe(&harness.list, move |_, event: &RequiredActionsEvent, _| sink.lock().unwrap().push(event.clone())).detach();
    });
    click(vcx, "directive-notice-undo-req-notice");
    assert_eq!(
        events.lock().unwrap().as_slice(),
        [RequiredActionsEvent::OpenDirectives { space_id: "s1".into(), item_id: API.into() }],
        "Undo opens the project's Directives section"
    );
}

/// 24 agent proposals p0..p23 (D-40..D-63), all new: enough rows to pass every layout's cap.
fn long_card() -> Extra {
    let proposals: Vec<String> = (0..24).map(|ix| format!("p{ix}")).collect();
    let rows: Vec<Value> = proposals
        .iter()
        .enumerate()
        .map(|(ix, id)| row_json(id, &format!("D-{}", 40 + ix), "proposed", 1_000 + ix as i64))
        .collect();
    let added = proposals.clone();
    Box::new(move |method, _| match method {
        methods::LIST_DIRECTIVES => Some(Ok(json!({
            "directives": rows,
            "approvedBase": {"revisionId": "r7", "generation": 7, "approvedAt": NOW - 30 * HOUR},
        }))),
        methods::COMPARE_DIRECTIVE_SETS => Some(Ok(json!({
            "baseRevisionId": "r7", "added": added, "dropped": [], "changed": [], "carried": [],
        }))),
        _ => None,
    })
}

/// R13: an open card with many rows stops at the layout's cap (340 px,
/// 232 px in Compact), and its buttons stay pinned inside it.
#[gpui::test]
fn a_long_card_stops_at_the_cap_with_open_diff_inside(cx: &mut TestAppContext) {
    let many = long_card();
    let (harness, vcx) = harness(cx, true, many);
    for style in [crate::ui_style::UiStyle::MINIMAL, crate::ui_style::UiStyle::COMPACT, crate::ui_style::UiStyle::GUIDED] {
        vcx.update(|_, cx| cx.set_global(Theme::default().with_ui_style(style)));
        harness.list.update(vcx, |_, cx| cx.notify());
        draw(vcx);
        let cap = style.tokens.needs_card_max_h;
        let card = vcx.debug_bounds(Box::leak(card_selector().into_boxed_str())).expect("the card is drawn");
        let height = f32::from(card.size.height);
        assert!((height - cap).abs() < 0.5, "{:?}: card {height} px, cap {cap} px", style.layout);
        for button in ["title", "open-diff", "accept-all", "accept-user", "review-later"] {
            let bounds = vcx
                .debug_bounds(Box::leak(card_sel(button).into_boxed_str()))
                .unwrap_or_else(|| panic!("{:?}: {button} is drawn", style.layout));
            assert!(
                bounds.top() >= card.top() && bounds.bottom() <= card.bottom(),
                "{:?}: {button} stays inside the capped card",
                style.layout
            );
        }
    }
}

/// R13 with the real cap: the body scrolls to the last row of a long card, and its Accept sends
/// the review. Minimal and Compact share this path; only the cap differs.
#[gpui::test]
fn the_capped_body_scrolls_to_the_last_row_and_accepts_it(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, true, long_card());
    vcx.update(|_, cx| cx.set_global(Theme::default().with_ui_style(crate::ui_style::UiStyle::MINIMAL)));
    harness.list.update(vcx, |_, cx| cx.notify());
    draw(vcx);
    let bounds = |vcx: &mut VisualTestContext, selector: String| {
        vcx.debug_bounds(Box::leak(selector.into_boxed_str()))
    };
    let card = bounds(vcx, card_selector()).expect("the card is drawn");
    let (last, _) = (40..64)
        .filter_map(|label| bounds(vcx, row_sel(&format!("D-{label}-approve"))).map(|at| (label, at.top())))
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap())
        .expect("the rows are drawn");
    let accept = row_sel(&format!("D-{last}-approve"));
    assert!(bounds(vcx, accept.clone()).unwrap().top() > card.bottom(), "the last row starts below the cap");
    let body = bounds(vcx, card_sel("body")).expect("the body is drawn");
    vcx.simulate_event(gpui::ScrollWheelEvent {
        position: body.center(),
        delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(-10_000.0))),
        ..Default::default()
    });
    vcx.run_until_parked();
    draw(vcx);
    let card = bounds(vcx, card_selector()).expect("the card is still drawn");
    let row = bounds(vcx, accept.clone()).expect("the last row's Accept is drawn");
    assert!(
        row.top() >= card.top() && row.bottom() <= card.bottom(),
        "the body scrolled the last row's Accept into the card"
    );
    click(vcx, &accept);
    assert_eq!(harness.reviewed_ids(0), [format!("p{}", last - 40)], "Accept reviews exactly that row");
}

/// A project's card state (and its lease on the store) goes when its card does.
#[gpui::test]
fn a_card_that_leaves_the_list_drops_its_state(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, true, quiet());
    assert!(harness.list.read_with(vcx, |list, _| list.has_directive_card(API)));
    let mut without = snapshot();
    without.user_action_requests.clear();
    harness.list.update(vcx, |list, cx| {
        list.set_data(
            vec![SpaceSnapshot { space_id: "s1".into(), label: "alpha".into(), snapshot: Arc::new(without) }],
            Arc::default(),
        );
        cx.notify();
    });
    draw(vcx);
    assert!(!drawn(vcx, &card_selector()));
    assert!(!harness.list.read_with(vcx, |list, _| list.has_directive_card(API)), "the entry is dropped");
}

/// Review later, then Review again: the body starts at the top, not where it was left.
#[gpui::test]
fn reopening_a_card_resets_its_body_scroll(cx: &mut TestAppContext) {
    let (harness, vcx) = harness(cx, true, long_card());
    vcx.update(|_, cx| cx.set_global(Theme::default().with_ui_style(crate::ui_style::UiStyle::MINIMAL)));
    harness.list.update(vcx, |_, cx| cx.notify());
    draw(vcx);
    let body = vcx.debug_bounds(Box::leak(card_sel("body").into_boxed_str())).expect("the body is drawn");
    vcx.simulate_event(gpui::ScrollWheelEvent {
        position: body.center(),
        delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(-10_000.0))),
        ..Default::default()
    });
    vcx.run_until_parked();
    draw(vcx);
    let scrolled = harness.list.read_with(vcx, |list, _| list.directive_card_scroll_y(API)).unwrap();
    assert!(scrolled < gpui::px(0.0), "the body scrolled");
    harness.list.update(vcx, |list, cx| list.set_card_collapsed(API, true, cx));
    draw(vcx);
    harness.list.update(vcx, |list, cx| list.set_card_collapsed(API, false, cx));
    draw(vcx);
    let reopened = harness.list.read_with(vcx, |list, _| list.directive_card_scroll_y(API)).unwrap();
    assert_eq!(reopened, gpui::px(0.0), "the reopened body starts at the top");
}
