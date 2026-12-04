use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use gpui::{AppContext, TestAppContext};
use mast_rpc::RpcError;
use serde_json::{Value, json};

use super::*;
use crate::work_outline::actions::{FakeCall, ReplyGate};
use crate::work_outline::directives_model as model;

const DAY: i64 = 24 * 60 * 60 * 1000;
type Calls = Arc<Mutex<Vec<(String, Value)>>>;
type Extra = Box<dyn Fn(&str, &Value) -> Option<Result<Value, RpcError>> + Send + Sync>;

/// What the scripted host answers reads with; tests change it between calls.
#[derive(Default)]
struct Ledger {
    views: Vec<Value>,
    base: Option<Value>,
    hash: String,
    latest: Option<Value>,
    revisions: Vec<Value>,
}

fn row(id: &str, state: &str) -> Value {
    let (status, extra) = match state {
        "proposed" => (json!({"state": "proposed"}), json!({"source": {"kind": "agent", "chatId": "c1"}})),
        "provisional" => (
            json!({"state": "active"}),
            json!({"provisional": true, "source": {"kind": "userMessage", "chatId": "c", "messageId": "m"}}),
        ),
        "confirmed" => (
            json!({"state": "active"}),
            json!({"autoConfirmedAt": DAY, "source": {"kind": "userMessage", "chatId": "c", "messageId": "m"}}),
        ),
        _ => (json!({"state": "active"}), json!({"review": {"at": 1}})),
    };
    let mut value = json!({
        "id": id, "label": format!("D-{id}"), "text": format!("rule {id}"), "createdAt": 0,
        "projectItemId": "proj", "scope": {"scope": "workItem", "workItemId": "proj"},
        "status": status,
    });
    for (key, entry) in extra.as_object().unwrap() {
        value[key.as_str()] = entry.clone();
    }
    value
}

fn revision(id: &str, hash: &str) -> Value {
    json!({"id": id, "spaceId": "s1", "projectItemId": "proj", "generation": 3, "entries": [], "hash": hash, "approvedAt": 5})
}

struct Rig {
    state: Entity<AppState>,
    store: Entity<DirectivesStore>,
    ledger: Arc<Mutex<Ledger>>,
    calls: Calls,
    clock: Arc<AtomicI64>,
    gate: Option<ReplyGate>,
}

fn device(id: &str, capabilities: Vec<String>) -> mast_proto::Device {
    mast_proto::Device {
        id: id.into(),
        name: format!("device {id}"),
        platform: "macos".into(),
        last_seen_at: None,
        created_at: None,
        version: None,
        cursor_sdk_version: None,
        capabilities,
    }
}

fn all_capabilities() -> Vec<String> {
    vec![
        mast_proto::capabilities::DIRECTIVE_LEDGER_V1.to_owned(),
        mast_proto::capabilities::DIRECTIVE_RETIRE_V1.to_owned(),
    ]
}

impl Rig {
    fn new(cx: &mut TestAppContext, extra: Extra, gated: bool) -> Self {
        let ledger = Arc::new(Mutex::new(Ledger { hash: "H".into(), ..Ledger::default() }));
        ledger.lock().unwrap().views = vec![row("a", "approved")];
        let calls: Calls = Arc::default();
        let call: FakeCall = {
            let (ledger, calls) = (ledger.clone(), calls.clone());
            Arc::new(move |method, params| {
                calls.lock().unwrap().push((method.to_owned(), params.clone()));
                if let Some(reply) = extra(method, &params) {
                    return reply;
                }
                let ledger = ledger.lock().unwrap();
                Ok(match method {
                    methods::LIST_DIRECTIVES => {
                        json!({"directives": ledger.views, "approvedBase": ledger.base})
                    }
                    methods::GET_DIRECTIVE_SET => {
                        let wanted = params["revisionId"].as_str();
                        let revision = match wanted {
                            Some(id) => ledger.revisions.iter().find(|r| r["id"] == id).cloned(),
                            None => ledger.latest.clone(),
                        };
                        json!({"revision": revision, "current": [{"id": "a", "label": "D-a", "textHash": "t", "state": "inForce"}], "currentHash": ledger.hash})
                    }
                    methods::COMPARE_DIRECTIVE_SETS => json!({}),
                    methods::IMPORT_DIRECTIVES => json!({"created": [], "unchanged": 0}),
                    methods::DISMISS_OWED_UPDATE => json!({"removed": true}),
                    _ => json!({}),
                })
            })
        };
        let gate = gated.then(ReplyGate::default);
        let actions = match &gate {
            Some(gate) => WorkOutlineActions::scripted_gated(call, gate.clone(), cx.executor()),
            None => WorkOutlineActions::scripted(call),
        };
        let state = cx.new(|_| AppState::new());
        state.update(cx, |state, _| {
            state.local_device_id = Some("dev".into());
            state.devices = vec![device("dev", all_capabilities())];
            state.work_outline_actions_override = Some(actions);
        });
        let clock = Arc::new(AtomicI64::new(0));
        let store = {
            let state = state.clone();
            cx.new(move |_| DirectivesStore::new(state, "s1".into(), Some("proj".into())))
        };
        let reader = clock.clone();
        store.update(cx, |store, _| store.set_clock(Arc::new(move || reader.load(Ordering::SeqCst))));
        Self { state, store, ledger, calls, clock, gate }
    }

    fn plain(cx: &mut TestAppContext) -> Self {
        Self::new(cx, Box::new(|_, _| None), false)
    }

    fn open(&self, cx: &mut TestAppContext, needs_diff: bool) -> SurfaceLease {
        let lease = self.store.update(cx, |store, cx| store.open_surface(needs_diff, cx));
        self.settle(cx);
        lease
    }

    /// Run everything to completion, releasing held replies.
    fn settle(&self, cx: &mut TestAppContext) {
        for _ in 0..8 {
            cx.run_until_parked();
            if let Some(gate) = &self.gate {
                while gate.release_one() {}
            }
        }
        cx.run_until_parked();
    }

    fn calls_of(&self, method: &str) -> Vec<Value> {
        self.calls.lock().unwrap().iter().filter(|(m, _)| m == method).map(|(_, p)| p.clone()).collect()
    }

    fn mutations(&self, op: &str) -> Vec<Value> {
        self.calls_of(methods::WORK_OUTLINE_MUTATE).into_iter().filter(|p| p["op"] == op).collect()
    }

    fn read<R>(&self, cx: &mut TestAppContext, f: impl FnOnce(&DirectivesStore) -> R) -> R {
        self.store.read_with(cx, |store, _| f(store))
    }
}

fn decisions(ids: &[&str]) -> Vec<DirectiveDecision> {
    ids.iter().map(|id| model::decision(id, mast_proto::directives::DirectiveDecisionAction::Approve)).collect()
}

#[gpui::test]
fn opening_a_surface_reads_the_project_set_and_its_generation(cx: &mut TestAppContext) {
    let rig = Rig::plain(cx);
    rig.ledger.lock().unwrap().views = vec![row("a", "approved"), row("b", "provisional"), row("c", "proposed")];
    rig.ledger.lock().unwrap().latest = Some(revision("r1", "H"));
    let _lease = rig.open(cx, false);
    assert_eq!(rig.read(cx, |s| s.load().clone()), Load::Ready);
    assert_eq!(rig.read(cx, |s| s.views().len()), 3);
    assert_eq!(rig.read(cx, |s| s.pending_count()), 2);
    assert_eq!(rig.read(cx, |s| s.latest_revision().map(|r| r.id.clone())).as_deref(), Some("r1"));
    let list = rig.calls_of(methods::LIST_DIRECTIVES);
    assert_eq!(list.len(), 1);
    assert_eq!((list[0]["spaceId"].as_str(), list[0]["workItemId"].as_str(), list[0]["status"].as_str()), (Some("s1"), Some("proj"), Some("all")));
    assert!(list[0].get("targetDeviceId").is_none(), "a Space on this device is read locally");
    assert_eq!(rig.calls_of(methods::GET_DIRECTIVE_SET).len(), 1);
    assert!(rig.calls_of(methods::COMPARE_DIRECTIVE_SETS).is_empty(), "the diff is read only for a surface that needs it");
}

#[gpui::test]
fn a_host_without_the_ledger_is_not_read(cx: &mut TestAppContext) {
    let rig = Rig::plain(cx);
    rig.state.update(cx, |state, _| state.devices = vec![device("dev", Vec::new())]);
    let _lease = rig.open(cx, false);
    assert_eq!(rig.read(cx, |s| s.load().clone()), Load::HostTooOld("Update Mast on that device".into()));
    assert!(rig.calls.lock().unwrap().is_empty(), "no call goes to a host that cannot answer it");
    // Review is refused before it is sent.
    let surface = _lease.id();
    rig.store.update(cx, |store, cx| store.review_row(surface, "a".into(), decisions(&["a"]), cx));
    rig.settle(cx);
    assert!(rig.calls.lock().unwrap().is_empty());
    assert_eq!(rig.read(cx, |s| s.error("a").map(str::to_owned)).as_deref(), Some("Update Mast on that device"));
}

#[gpui::test]
fn a_peer_hosted_space_addresses_every_call_to_its_device(cx: &mut TestAppContext) {
    let rig = Rig::plain(cx);
    rig.state.update(cx, |state, _| {
        state.devices = vec![device("dev", all_capabilities()), device("peer", all_capabilities())];
        state.spaces = vec![
            serde_json::from_value(json!({"id": "s1", "deviceId": "peer", "path": "/w", "createdAt": "2026-01-01T00:00:00Z"})).unwrap(),
        ];
    });
    let lease = rig.open(cx, true);
    for method in [methods::LIST_DIRECTIVES, methods::GET_DIRECTIVE_SET, methods::COMPARE_DIRECTIVE_SETS] {
        let calls = rig.calls_of(method);
        assert_eq!(calls.len(), 1, "{method}");
        assert_eq!(calls[0]["targetDeviceId"], "peer", "{method}");
    }
    let surface = lease.id();
    rig.store.update(cx, |store, cx| store.review_row(surface, "a".into(), decisions(&["a"]), cx));
    rig.settle(cx);
    assert_eq!(rig.calls_of(methods::REVIEW_DIRECTIVES)[0]["targetDeviceId"], "peer");
}

#[gpui::test]
fn a_peer_without_the_ledger_reads_update_mast(cx: &mut TestAppContext) {
    let rig = Rig::plain(cx);
    rig.state.update(cx, |state, _| {
        state.devices = vec![device("dev", all_capabilities()), device("peer", Vec::new())];
        state.spaces = vec![
            serde_json::from_value(json!({"id": "s1", "deviceId": "peer", "path": "/w", "createdAt": "2026-01-01T00:00:00Z"})).unwrap(),
        ];
    });
    let _lease = rig.open(cx, false);
    assert!(matches!(rig.read(cx, |s| s.load().clone()), Load::HostTooOld(_)));
    assert!(rig.calls.lock().unwrap().is_empty());
}

#[gpui::test]
fn lost_reply_retries(cx: &mut TestAppContext) {
    let failures = Arc::new(Mutex::new(2_usize));
    let left = failures.clone();
    let extra: Extra = Box::new(move |method, _| {
        if method != methods::REVIEW_DIRECTIVES {
            return None;
        }
        let mut left = left.lock().unwrap();
        (*left > 0).then(|| {
            *left -= 1;
            Err(RpcError::Transport("reset".into()))
        })
    });
    let rig = Rig::new(cx, extra, false);
    let lease = rig.open(cx, false);
    let surface = lease.id();
    rig.store.update(cx, |store, cx| store.review_row(surface, "a".into(), decisions(&["a"]), cx));
    rig.settle(cx);
    let reviews = rig.calls_of(methods::REVIEW_DIRECTIVES);
    assert_eq!(reviews.len(), 3, "two lost replies, then the one that landed");
    assert!(reviews.iter().all(|params| params == &reviews[0]), "every attempt carries the same operation id");
    assert!(rig.read(cx, |s| s.error("a").is_none() && !s.is_busy("a")));
}

#[gpui::test]
fn a_row_acts_once_while_its_call_is_in_flight(cx: &mut TestAppContext) {
    let rig = Rig::new(cx, Box::new(|_, _| None), true);
    let lease = rig.open(cx, false);
    let surface = lease.id();
    for _ in 0..3 {
        rig.store.update(cx, |store, cx| store.review_row(surface, "a".into(), decisions(&["a"]), cx));
    }
    cx.run_until_parked();
    assert!(rig.read(cx, |s| s.is_busy("a")));
    assert_eq!(rig.calls_of(methods::REVIEW_DIRECTIVES).len(), 1, "a double click sends one call");
    rig.settle(cx);
    assert!(!rig.read(cx, |s| s.is_busy("a")));
}

#[gpui::test]
fn stale_reply_is_dropped(cx: &mut TestAppContext) {
    let fail: Extra = Box::new(|method, _| {
        (method == methods::REVIEW_DIRECTIVES).then(|| Err(RpcError::Failed("work-outline/invalid: moved".into())))
    });
    let rig = Rig::new(cx, fail, true);
    let open = rig.open(cx, false);
    let surface = open.id();
    // The surface that sent the review is closed before the reply comes back.
    rig.store.update(cx, |store, cx| store.review_row(surface, "a".into(), decisions(&["a"]), cx));
    rig.ledger.lock().unwrap().views = vec![row("a", "approved"), row("n", "proposed")];
    drop(open);
    rig.settle(cx);
    assert_eq!(rig.read(cx, |s| s.error("a").map(str::to_owned)), None, "the closed surface gets no error line");
    assert!(!rig.read(cx, |s| s.is_busy("a")));
    assert_eq!(rig.read(cx, |s| s.views().len()), 2, "the store still took the data of the reload");

    // A surface that is still open gets the line.
    let still_open = rig.open(cx, false);
    let surface = still_open.id();
    rig.store.update(cx, |store, cx| store.review_row(surface, "n".into(), decisions(&["n"]), cx));
    rig.settle(cx);
    assert_eq!(
        rig.read(cx, |s| s.error("n").map(str::to_owned)).as_deref(),
        Some("This row changed. Showing its current state.")
    );
}

#[gpui::test]
fn an_older_load_reply_never_replaces_a_newer_one(cx: &mut TestAppContext) {
    let rig = Rig::plain(cx);
    let reply = |ids: &[&str]| -> Result<ListDirectivesReply, WorkOutlineError> {
        Ok(ListDirectivesReply {
            directives: ids.iter().map(|id| serde_json::from_value(row(id, "approved")).unwrap()).collect(),
            ..Default::default()
        })
    };
    let set = || Ok(DirectiveSetReply::default());
    let newer = reply(&["a", "b"]);
    let older = reply(&["a"]);
    rig.store.update(cx, |store, cx| {
        store.apply_load(5, newer, set(), None, false, cx);
        store.apply_load(4, older, set(), None, false, cx);
    });
    assert_eq!(rig.read(cx, |s| s.views().len()), 2, "the reply of the older load is dropped");
    let latest = reply(&["a", "b", "c"]);
    rig.store.update(cx, |store, cx| {
        store.apply_load(6, latest, set(), None, false, cx);
    });
    assert_eq!(rig.read(cx, |s| s.views().len()), 3);
}

#[gpui::test]
fn accept_ids_send_exactly_the_ids_shown_in_groups_of_64(cx: &mut TestAppContext) {
    let rig = Rig::plain(cx);
    let lease = rig.open(cx, false);
    rig.store.update(cx, |store, cx| {
        store.note_card(Some(CardInfo { id: "card-1".into(), signature: "s".into() }), cx)
    });
    rig.settle(cx);
    let ids: Vec<String> = (0..130).map(|n| format!("id-{n:03}")).collect();
    let surface = lease.id();
    rig.store.update(cx, |store, cx| store.accept_ids(surface, ids.clone(), cx));
    rig.settle(cx);
    let reviews = rig.calls_of(methods::REVIEW_DIRECTIVES);
    assert_eq!(reviews.iter().map(|p| p["decisions"].as_array().unwrap().len()).collect::<Vec<_>>(), [64, 64, 2]);
    for params in &reviews {
        assert!(params.get("acceptAll").is_none(), "explicit ids, never acceptAll");
        assert_eq!(params["reviewId"], "card-1", "the review answers the card");
        assert_eq!(params["projectItemId"], "proj");
        assert!(params["decisions"].as_array().unwrap().iter().all(|d| d["action"] == "approve"));
    }
    let operation_ids: std::collections::BTreeSet<&str> = reviews.iter().map(|p| p["operationId"].as_str().unwrap()).collect();
    assert_eq!(operation_ids.len(), 3);
    assert!(rig.calls_of(methods::LIST_DIRECTIVES).len() >= 2, "the store reloads after the reply");
}

#[gpui::test]
fn accept_all_aborts_when_a_row_moved(cx: &mut TestAppContext) {
    let calls_seen = Arc::new(Mutex::new(0_usize));
    let seen = calls_seen.clone();
    let extra: Extra = Box::new(move |method, _| {
        if method != methods::REVIEW_DIRECTIVES {
            return None;
        }
        *seen.lock().unwrap() += 1;
        Some(Err(RpcError::Failed("work-outline/invalid: Directive D-3 is not pending".into())))
    });
    let rig = Rig::new(cx, extra, false);
    let lease = rig.open(cx, false);
    let ids: Vec<String> = (0..70).map(|n| format!("id-{n:03}")).collect();
    let surface = lease.id();
    rig.store.update(cx, |store, cx| store.accept_ids(surface, ids, cx));
    rig.settle(cx);
    assert_eq!(*calls_seen.lock().unwrap(), 1, "the first group failed, so the second is never sent");
    assert_eq!(rig.read(cx, |s| s.error(BATCH_KEY).map(str::to_owned)).as_deref(), Some("70 rows changed. Review again."));
    assert!(!rig.read(cx, |s| s.is_busy(BATCH_KEY)), "the buttons are enabled again");
    assert!(rig.calls_of(methods::LIST_DIRECTIVES).len() >= 2, "it reloads to show what moved");
    assert!(rig.mutations("recordDirectiveSetRevision").is_empty(), "a failed review records nothing");
}

#[gpui::test]
fn errors_are_shown_in_place_and_never_retried(cx: &mut TestAppContext) {
    for (wire, expected) in [
        ("work-outline/writesDisabled: off", "Changes are turned off on this device"),
        ("work-outline/unauthorized: no", "Only you can review directives"),
        ("work-outline/limitExceeded: long", "Directives are limited to 400 characters"),
        ("work-outline/notFound: gone", "This project no longer exists"),
        ("work-outline/crossSpace: elsewhere", "This project no longer exists"),
    ] {
        let message = wire.to_owned();
        let extra: Extra = Box::new(move |method, _| {
            (method == methods::REVIEW_DIRECTIVES).then(|| Err(RpcError::Failed(message.clone())))
        });
        let rig = Rig::new(cx, extra, false);
        let lease = rig.open(cx, false);
        let surface = lease.id();
        rig.store.update(cx, |store, cx| store.review_row(surface, "a".into(), decisions(&["a"]), cx));
        rig.settle(cx);
        assert_eq!(rig.read(cx, |s| s.error("a").map(str::to_owned)).as_deref(), Some(expected), "{wire}");
        assert_eq!(rig.calls_of(methods::REVIEW_DIRECTIVES).len(), 1, "{wire}: nothing is retried automatically");
        assert!(!rig.read(cx, |s| s.is_busy("a")));
    }
}

#[gpui::test]
fn closing_the_surface_still_records_the_approved_base(cx: &mut TestAppContext) {
    let rig = Rig::new(cx, Box::new(|_, _| None), true);
    rig.ledger.lock().unwrap().latest = Some(revision("r-unapproved", "OTHER"));
    let lease = rig.open(cx, false);
    let surface = lease.id();
    rig.store.update(cx, |store, cx| store.accept_ids(surface, vec!["a".into()], cx));
    drop(lease);
    rig.settle(cx);
    let recorded = rig.mutations("recordDirectiveSetRevision");
    assert_eq!(recorded.len(), 1, "the store records the set whether or not a surface is still open");
    assert_eq!(recorded[0]["approved"], true);
    assert_eq!(recorded[0]["projectItemId"], "proj");
    assert_eq!(recorded[0]["operationId"], model::approved_base_op_id(Some("proj"), "H", None));
}

#[gpui::test]
fn a_review_that_leaves_a_row_pending_records_nothing(cx: &mut TestAppContext) {
    let rig = Rig::plain(cx);
    rig.ledger.lock().unwrap().views = vec![row("a", "approved"), row("p", "proposed")];
    let lease = rig.open(cx, false);
    let surface = lease.id();
    rig.store.update(cx, |store, cx| store.accept_ids(surface, vec!["a".into()], cx));
    rig.settle(cx);
    assert!(rig.mutations("recordDirectiveSetRevision").is_empty(), "never while a row is still pending");
}

#[gpui::test]
fn the_approved_base_is_not_rewritten_when_the_set_equals_it(cx: &mut TestAppContext) {
    let rig = Rig::plain(cx);
    {
        let mut ledger = rig.ledger.lock().unwrap();
        ledger.base = Some(json!({"revisionId": "r1", "generation": 3, "approvedAt": 5}));
        ledger.latest = Some(revision("r1", "H"));
    }
    let lease = rig.open(cx, false);
    let surface = lease.id();
    rig.store.update(cx, |store, cx| store.accept_ids(surface, vec!["a".into()], cx));
    rig.settle(cx);
    assert!(rig.mutations("recordDirectiveSetRevision").is_empty(), "the set already equals the approved base");

    // A newer unapproved revision hides the base: its hash is fetched to compare.
    {
        let mut ledger = rig.ledger.lock().unwrap();
        ledger.latest = Some(revision("r2", "NEWER"));
        ledger.revisions = vec![revision("r1", "H")];
    }
    rig.store.update(cx, |store, cx| store.accept_ids(surface, vec!["a".into()], cx));
    rig.settle(cx);
    let fetched: Vec<Value> = rig.calls_of(methods::GET_DIRECTIVE_SET).into_iter().filter(|p| p["revisionId"] == "r1").collect();
    assert_eq!(fetched.len(), 1, "the base's own revision is read once");
    assert!(rig.mutations("recordDirectiveSetRevision").is_empty(), "equal to the base's hash: nothing to write");

    // The set changed since the base: it is recorded, against that base.
    rig.ledger.lock().unwrap().hash = "H2".into();
    rig.store.update(cx, |store, cx| store.accept_ids(surface, vec!["a".into()], cx));
    rig.settle(cx);
    let recorded = rig.mutations("recordDirectiveSetRevision");
    assert_eq!(recorded.len(), 1);
    let base = ApprovedBase { revision_id: "r1".into(), generation: 3, approved_at: 5 };
    assert_eq!(recorded[0]["operationId"], model::approved_base_op_id(Some("proj"), "H2", Some(&base)));
}

#[gpui::test]
fn record_base_writes_even_when_nothing_was_pending(cx: &mut TestAppContext) {
    let rig = Rig::plain(cx);
    let _lease = rig.open(cx, false);
    rig.store.update(cx, |store, cx| store.record_base(cx));
    rig.settle(cx);
    assert_eq!(rig.mutations("recordDirectiveSetRevision").len(), 1);
}

#[gpui::test]
fn missing_approved_base_falls_back(cx: &mut TestAppContext) {
    let rig = Rig::plain(cx);
    let _lease = rig.open(cx, true);
    let compare = rig.calls_of(methods::COMPARE_DIRECTIVE_SETS);
    assert_eq!(compare.len(), 1);
    assert!(compare[0].get("baseRevisionId").is_none(), "an older host or no approval: the base is omitted and the diff is wider");
    assert_eq!(rig.read(cx, |s| s.approved_base().cloned()), None);

    rig.ledger.lock().unwrap().base = Some(json!({"revisionId": "r1", "generation": 3, "approvedAt": 5}));
    rig.store.update(cx, |store, cx| store.reload(cx));
    rig.settle(cx);
    let compare = rig.calls_of(methods::COMPARE_DIRECTIVE_SETS);
    assert_eq!(compare.last().unwrap()["baseRevisionId"], "r1");
    assert_eq!(compare.last().unwrap()["projectItemId"], "proj");
    assert_eq!(rig.read(cx, |s| s.approved_base().map(|b| b.generation)), Some(3));
}

#[gpui::test]
fn import_is_idempotent(cx: &mut TestAppContext) {
    let runs = Arc::new(Mutex::new(0_usize));
    let counter = runs.clone();
    let extra: Extra = Box::new(move |method, _| {
        if method != methods::IMPORT_DIRECTIVES {
            return None;
        }
        let mut runs = counter.lock().unwrap();
        *runs += 1;
        Some(Ok(if *runs == 1 { json!({"created": ["x", "y"], "unchanged": 0}) } else { json!({"created": [], "unchanged": 2}) }))
    });
    let rig = Rig::new(cx, extra, false);
    let lease = rig.open(cx, false);
    let surface = lease.id();
    rig.store.update(cx, |store, cx| store.import(surface, cx));
    rig.settle(cx);
    assert_eq!(rig.read(cx, |s| s.note(IMPORT_KEY).map(str::to_owned)).as_deref(), Some("Found 2 on device dev"));
    rig.store.update(cx, |store, cx| store.import(surface, cx));
    rig.settle(cx);
    assert_eq!(rig.read(cx, |s| s.note(IMPORT_KEY).map(str::to_owned)).as_deref(), Some("unchanged 2 on device dev"));
    let imports = rig.calls_of(methods::IMPORT_DIRECTIVES);
    assert_eq!(imports.len(), 2);
    assert_eq!((imports[0]["spaceId"].as_str(), imports[0]["projectItemId"].as_str()), (Some("s1"), Some("proj")));
    assert!(imports[0].get("targetDeviceId").is_none(), "this device scans its own sources");
}

#[gpui::test]
fn dismiss_owed_targets_the_host(cx: &mut TestAppContext) {
    let rig = Rig::plain(cx);
    rig.state.update(cx, |state, _| {
        state.devices = vec![device("dev", all_capabilities()), device("dev-9", all_capabilities())];
    });
    let lease = rig.open(cx, false);
    let surface = lease.id();
    let owed = |device: Option<&str>, doc: &str| model::OwedUpdate {
        doc_id: doc.into(),
        key: "directive:d".into(),
        device_id: device.map(str::to_owned),
    };
    rig.store.update(cx, |store, cx| store.dismiss_owed_update(surface, owed(Some("dev-9"), "file:dev-9:/a.md"), cx));
    rig.store.update(cx, |store, cx| store.dismiss_owed_update(surface, owed(Some("dev"), "repo:b.md"), cx));
    rig.store.update(cx, |store, cx| store.dismiss_owed_update(surface, owed(None, "repo:c.md"), cx));
    rig.settle(cx);
    let calls = rig.calls_of(methods::DISMISS_OWED_UPDATE);
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0]["targetDeviceId"], "dev-9", "the device the file id names hosts the ledger");
    assert!(calls[1].get("targetDeviceId").is_none(), "a document on this device is dismissed here");
    assert!(calls[2].get("targetDeviceId").is_none(), "no host named: the project's own host, which is this device");
    assert_eq!((calls[0]["docId"].as_str(), calls[0]["key"].as_str()), (Some("file:dev-9:/a.md"), Some("directive:d")));
    assert_eq!(calls[0]["projectItemId"], "proj");

    // A device that does not host the document answers "not hosted here".
    let refuse: Extra = Box::new(|method, _| {
        (method == methods::DISMISS_OWED_UPDATE)
            .then(|| Err(RpcError::Failed("directives/notHostedHere: this device does not host that document's ledger".into())))
    });
    let rig = Rig::new(cx, refuse, false);
    let lease = rig.open(cx, false);
    let surface = lease.id();
    let key = "owed:repo:d.md:directive:d".to_owned();
    rig.store.update(cx, |store, cx| store.dismiss_owed_update(surface, owed(None, "repo:d.md"), cx));
    rig.settle(cx);
    assert_eq!(rig.read(cx, |s| s.error(&key).map(str::to_owned)).as_deref(), Some("Not hosted here"));
}

#[gpui::test]
fn dismissing_copies_says_dismissed(cx: &mut TestAppContext) {
    let rig = Rig::plain(cx);
    let lease = rig.open(cx, false);
    let surface = lease.id();
    rig.store.update(cx, |store, cx| store.dismiss_copies(surface, vec!["c1".into(), "c2".into()], cx));
    rig.settle(cx);
    let calls = rig.calls_of(methods::DISMISS_DIRECTIVE_COPY);
    assert_eq!(calls.iter().map(|p| p["copyId"].as_str().unwrap()).collect::<Vec<_>>(), ["c1", "c2"]);
    assert_ne!(calls[0]["operationId"], calls[1]["operationId"]);
    assert_eq!(rig.read(cx, |s| s.note("copy:c1").map(str::to_owned)).as_deref(), Some("Dismissed"));
}

#[gpui::test]
fn each_toggle_click_is_a_new_operation_and_only_a_failed_clicks_retry_reuses_its_id(cx: &mut TestAppContext) {
    let transport_failures = Arc::new(Mutex::new(0_usize));
    let left = transport_failures.clone();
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
    let rig = Rig::new(cx, extra, false);
    let lease = rig.open(cx, false);
    let surface = lease.id();
    let click = |rig: &Rig, cx: &mut TestAppContext, enabled: bool| {
        rig.store.update(cx, |store, cx| store.set_auto_accept(surface, enabled, cx));
        rig.settle(cx);
    };
    click(&rig, cx, true);
    click(&rig, cx, false);
    click(&rig, cx, true);
    let ops: Vec<String> = rig.mutations("setDirectiveAutoAccept").iter().map(|p| p["operationId"].as_str().unwrap().to_owned()).collect();
    assert_eq!(ops.len(), 3);
    assert_eq!(ops.iter().collect::<std::collections::BTreeSet<_>>().len(), 3, "every click is a new operation");
    let sent = rig.mutations("setDirectiveAutoAccept");
    assert_eq!(sent.iter().map(|p| p["enabled"].as_bool().unwrap()).collect::<Vec<_>>(), [true, false, true]);
    assert!(sent.iter().all(|p| p["workItemId"] == "proj"));

    // A click whose transport failed, clicked again with the same value, reuses its id.
    *transport_failures.lock().unwrap() = 4;
    let before = rig.mutations("setDirectiveAutoAccept").len();
    click(&rig, cx, false);
    assert_eq!(rig.mutations("setDirectiveAutoAccept").len() - before, 4, "the wrapper retried with one id, then gave up");
    assert!(rig.read(cx, |s| s.error(AUTO_ACCEPT_KEY).is_some()));
    let failed_id = rig.mutations("setDirectiveAutoAccept").last().unwrap()["operationId"].clone();
    click(&rig, cx, false);
    assert_eq!(rig.mutations("setDirectiveAutoAccept").last().unwrap()["operationId"], failed_id, "its own retry reuses the id");
    click(&rig, cx, true);
    assert_ne!(rig.mutations("setDirectiveAutoAccept").last().unwrap()["operationId"], failed_id, "a later click is a new operation");
}

#[gpui::test]
fn the_deadline_timer_reloads_at_the_transition_and_stops_with_the_surface(cx: &mut TestAppContext) {
    let rig = Rig::plain(cx);
    rig.ledger.lock().unwrap().views = vec![row("b", "provisional")];
    rig.clock.store(DAY - 10_000, Ordering::SeqCst);
    let lease = rig.open(cx, false);
    assert_eq!(rig.calls_of(methods::LIST_DIRECTIVES).len(), 1);
    assert_eq!(rig.read(cx, |s| s.pending_count()), 1);

    // The row confirms itself; the timer reloads from the engine after the instant plus a second.
    rig.ledger.lock().unwrap().views = vec![row("b", "confirmed")];
    rig.clock.store(DAY + 1_000, Ordering::SeqCst);
    cx.executor().advance_clock(Duration::from_secs(12));
    cx.run_until_parked();
    assert_eq!(rig.calls_of(methods::LIST_DIRECTIVES).len(), 2, "the transition reloads");
    assert_eq!(rig.read(cx, |s| s.pending_count()), 0, "the section follows the engine, not a local guess");

    // With no surface open nothing sleeps on the store's behalf.
    rig.ledger.lock().unwrap().views = vec![row("c", "provisional")];
    rig.clock.store(0, Ordering::SeqCst);
    rig.store.update(cx, |store, cx| store.reload(cx));
    rig.settle(cx);
    drop(lease);
    let before = rig.calls_of(methods::LIST_DIRECTIVES).len();
    cx.executor().advance_clock(Duration::from_secs(60 * 60));
    cx.run_until_parked();
    assert_eq!(rig.calls_of(methods::LIST_DIRECTIVES).len(), before, "a closed surface stops the timer");
}

#[gpui::test]
fn a_changed_card_reloads_and_the_same_card_does_not(cx: &mut TestAppContext) {
    let rig = Rig::plain(cx);
    let _lease = rig.open(cx, false);
    let reads = |rig: &Rig| rig.calls_of(methods::LIST_DIRECTIVES).len();
    let card = |signature: &str| Some(CardInfo { id: "card".into(), signature: signature.into() });
    rig.store.update(cx, |store, cx| store.note_card(card("one"), cx));
    rig.settle(cx);
    assert_eq!(reads(&rig), 2);
    rig.store.update(cx, |store, cx| store.note_card(card("one"), cx));
    rig.settle(cx);
    assert_eq!(reads(&rig), 2, "the same card is not a reason to reload");
    rig.store.update(cx, |store, cx| store.note_card(card("two"), cx));
    rig.settle(cx);
    assert_eq!(reads(&rig), 3);
    rig.store.update(cx, |store, cx| store.note_card(None, cx));
    rig.settle(cx);
    assert_eq!(reads(&rig), 4, "a resolved card reloads too");
    assert_eq!(rig.read(cx, |s| s.card_id().map(str::to_owned)), None);
}

#[gpui::test]
fn focus_reloads_only_while_a_surface_is_open(cx: &mut TestAppContext) {
    let rig = Rig::plain(cx);
    rig.store.update(cx, |store, cx| store.on_window_focus(cx));
    rig.settle(cx);
    assert!(rig.calls.lock().unwrap().is_empty(), "no surface, no read");
    let lease = rig.open(cx, false);
    rig.store.update(cx, |store, cx| store.on_window_focus(cx));
    rig.settle(cx);
    assert_eq!(rig.calls_of(methods::LIST_DIRECTIVES).len(), 2);
    drop(lease);
}

#[gpui::test]
fn which_holds_choices_review_and_pairs_hide_for_the_session(cx: &mut TestAppContext) {
    let rig = Rig::plain(cx);
    rig.ledger.lock().unwrap().views = vec![row("a", "approved"), row("p", "proposed")];
    let lease = rig.open(cx, false);
    let surface = lease.id();
    let pair = mast_proto::directives::ConflictPair {
        left: mast_proto::directives::ConflictSide { directive_id: None, label: "instruction".into(), text: "tabs".into(), locator: None },
        right: mast_proto::directives::ConflictSide { directive_id: Some("p".into()), label: "D-p".into(), text: "spaces".into(), locator: None },
    };
    rig.store.update(cx, |store, cx| store.choose_conflict(surface, &pair, Side::Left, cx));
    rig.settle(cx);
    let reviews = rig.calls_of(methods::REVIEW_DIRECTIVES);
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0]["decisions"][0]["directiveId"], "p");
    assert_eq!(reviews[0]["decisions"][0]["action"], "reject");

    // Choosing against a settled row writes nothing and says where to edit.
    let settled = mast_proto::directives::ConflictPair {
        left: mast_proto::directives::ConflictSide { directive_id: None, label: "instruction".into(), text: "tabs".into(), locator: None },
        right: mast_proto::directives::ConflictSide { directive_id: Some("a".into()), label: "D-a".into(), text: "spaces".into(), locator: None },
    };
    rig.store.update(cx, |store, cx| store.choose_conflict(surface, &settled, Side::Left, cx));
    rig.settle(cx);
    assert_eq!(rig.calls_of(methods::REVIEW_DIRECTIVES).len(), 1);
    let key = format!("{CONFLICT_KEY}:{}", model::conflict_key(&settled));
    assert_eq!(rig.read(cx, |s| s.note(&key).map(str::to_owned)).as_deref(), Some("Edit it in Instructions"));
}

#[gpui::test]
fn the_registry_shares_one_store_per_scope(cx: &mut TestAppContext) {
    let state = cx.new(|_| AppState::new());
    let (first, second, other, root) = cx.update(|cx| {
        (
            store_for(&state, "s1", Some("proj"), cx),
            store_for(&state, "s1", Some("proj"), cx),
            store_for(&state, "s1", Some("other"), cx),
            store_for(&state, "s1", None, cx),
        )
    });
    assert_eq!(first.entity_id(), second.entity_id());
    assert_ne!(first.entity_id(), other.entity_id());
    assert_ne!(first.entity_id(), root.entity_id());
    assert_eq!(root.read_with(cx, |s, _| s.project.clone()), None);
}

#[gpui::test]
fn the_space_level_set_holds_only_the_space_root_rows(cx: &mut TestAppContext) {
    let rig = Rig::plain(cx);
    let root = {
        let state = rig.state.clone();
        cx.new(move |_| DirectivesStore::new(state, "s1".into(), None))
    };
    let mut space_row = row("r", "provisional");
    space_row["scope"] = json!({"scope": "spaceRoot"});
    space_row["projectItemId"] = Value::Null;
    rig.ledger.lock().unwrap().views = vec![row("a", "approved"), space_row];
    let _lease = root.update(cx, |store, cx| store.open_surface(false, cx));
    rig.settle(cx);
    assert_eq!(root.read_with(cx, |s, _| s.views().iter().map(|v| v.id.clone()).collect::<Vec<_>>()), ["r"]);
    let list = rig.calls_of(methods::LIST_DIRECTIVES);
    assert!(list[0].get("workItemId").is_none(), "the Space-level list names no work item");
}

fn owed_update(device: Option<&str>, doc: &str) -> model::OwedUpdate {
    model::OwedUpdate {
        doc_id: doc.into(),
        key: "directive:d".into(),
        device_id: device.map(str::to_owned),
    }
}

fn peer_hosted_space(rig: &Rig, cx: &mut TestAppContext, peer_capabilities: Vec<String>) {
    rig.state.update(cx, |state, _| {
        state.devices = vec![
            device("dev", all_capabilities()),
            device("peer", peer_capabilities),
            device("old", Vec::new()),
        ];
        state.spaces = vec![
            serde_json::from_value(json!({"id": "s1", "deviceId": "peer", "path": "/w", "createdAt": "2026-01-01T00:00:00Z"})).unwrap(),
        ];
    });
}

#[gpui::test]
fn dismiss_owed_goes_to_the_device_that_holds_the_document(cx: &mut TestAppContext) {
    let rig = Rig::plain(cx);
    // The Space is hosted on a peer that cannot retire; the documents are elsewhere.
    peer_hosted_space(&rig, cx, vec![mast_proto::capabilities::DIRECTIVE_LEDGER_V1.to_owned()]);
    let lease = rig.open(cx, false);
    let surface = lease.id();
    rig.store.update(cx, |store, cx| store.dismiss_owed_update(surface, owed_update(Some("dev"), "repo:a.md"), cx));
    rig.settle(cx);
    let calls = rig.calls_of(methods::DISMISS_OWED_UPDATE);
    assert_eq!(calls.len(), 1, "a document on this device is dismissed here, whoever hosts the Space");
    assert!(calls[0].get("targetDeviceId").is_none(), "not sent to the Space host");

    // A device that cannot retire is not called, and says so.
    rig.store.update(cx, |store, cx| store.dismiss_owed_update(surface, owed_update(Some("old"), "file:old:/c.md"), cx));
    rig.settle(cx);
    assert_eq!(rig.calls_of(methods::DISMISS_OWED_UPDATE).len(), 1, "the gate checks the device that would be called");
    let key = "owed:file:old:/c.md:directive:d";
    assert_eq!(rig.read(cx, |s| s.error(key).map(str::to_owned)).as_deref(), Some("Update Mast on that device"));

    // With no device named the Space host is the one called, and the gate checks it.
    rig.store.update(cx, |store, cx| store.dismiss_owed_update(surface, owed_update(None, "repo:b.md"), cx));
    rig.settle(cx);
    assert_eq!(rig.calls_of(methods::DISMISS_OWED_UPDATE).len(), 1, "the peer host cannot retire");
    assert_eq!(
        rig.read(cx, |s| s.error("owed:repo:b.md:directive:d").map(str::to_owned)).as_deref(),
        Some("Update Mast on that device")
    );
    rig.state.update(cx, |state, _| state.devices[1] = device("peer", all_capabilities()));
    rig.store.update(cx, |store, cx| store.dismiss_owed_update(surface, owed_update(None, "repo:b.md"), cx));
    rig.settle(cx);
    let calls = rig.calls_of(methods::DISMISS_OWED_UPDATE);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1]["targetDeviceId"], "peer");
}

#[gpui::test]
fn a_dismiss_runs_once_and_keeps_its_failure_under_its_key(cx: &mut TestAppContext) {
    let refuse: Extra = Box::new(|method, _| {
        (method == methods::DISMISS_DIRECTIVE_COPY)
            .then(|| Err(RpcError::Failed("directives/notHostedHere: this device does not host that document's ledger".into())))
    });
    let rig = Rig::new(cx, refuse, true);
    let lease = rig.open(cx, false);
    let surface = lease.id();
    for _ in 0..3 {
        rig.store.update(cx, |store, cx| store.dismiss_copies(surface, vec!["c1".into()], cx));
    }
    cx.run_until_parked();
    assert!(rig.read(cx, |s| s.is_busy("copy:c1")), "the button is disabled while it runs");
    assert_eq!(rig.calls_of(methods::DISMISS_DIRECTIVE_COPY).len(), 1, "a double click sends one call");
    rig.settle(cx);
    assert!(!rig.read(cx, |s| s.is_busy("copy:c1")));
    assert_eq!(rig.read(cx, |s| s.error("copy:c1").map(str::to_owned)).as_deref(), Some("Not hosted here"));
    assert_eq!(model::copy_dismiss_key(&["c1".to_owned(), "c2".to_owned()]).as_deref(), Some("copy:c1"));
    assert_eq!(model::owed_dismiss_key(&owed_update(None, "repo:b.md")), "owed:repo:b.md:directive:d");
}

#[gpui::test]
fn a_peer_hosted_set_is_recorded_only_when_this_device_holds_the_same_set(cx: &mut TestAppContext) {
    for (local_hash, recorded) in [("H", 1_usize), ("BEHIND", 0)] {
        let local: Extra = Box::new(move |method, params| {
            (method == methods::GET_DIRECTIVE_SET && params.get("targetDeviceId").is_none())
                .then(|| Ok(json!({"revision": null, "current": [], "currentHash": local_hash})))
        });
        let rig = Rig::new(cx, local, false);
        peer_hosted_space(&rig, cx, all_capabilities());
        let lease = rig.open(cx, false);
        let surface = lease.id();
        rig.store.update(cx, |store, cx| store.accept_ids(surface, vec!["a".into()], cx));
        rig.settle(cx);
        assert_eq!(rig.mutations("recordDirectiveSetRevision").len(), recorded, "local registry at {local_hash}");
    }
}

#[gpui::test]
fn a_snapshot_value_that_changed_drops_a_failed_clicks_retry_id(cx: &mut TestAppContext) {
    let transport_failures = Arc::new(Mutex::new(4_usize));
    let left = transport_failures.clone();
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
    let rig = Rig::new(cx, extra, false);
    let lease = rig.open(cx, false);
    let surface = lease.id();
    rig.store.update(cx, |store, _| store.note_auto_accept(false));
    rig.store.update(cx, |store, cx| store.set_auto_accept(surface, true, cx));
    rig.settle(cx);
    let failed_id = rig.mutations("setDirectiveAutoAccept").last().unwrap()["operationId"].clone();

    // The lost reply had landed: the page now reads the new value from the snapshot.
    rig.store.update(cx, |store, _| store.note_auto_accept(true));
    rig.store.update(cx, |store, cx| store.set_auto_accept(surface, true, cx));
    rig.settle(cx);
    assert_ne!(rig.mutations("setDirectiveAutoAccept").last().unwrap()["operationId"], failed_id, "a stale id is never reused");
}

/// A host with D-118 F3 answers a review with the project's state after the
/// commit, and records the approved base itself (F4).
fn review_with_state() -> Extra {
    Box::new(|method, _| {
        (method == methods::REVIEW_DIRECTIVES).then(|| {
            Ok(json!({
                "directiveSetRevisionId": "r-base",
                "state": {
                    "list": {
                        "directives": [row("a", "approved"), row("b", "approved")],
                        "approvedBase": {"revisionId": "r-base", "generation": 4, "approvedAt": 9},
                    },
                    "set": {"current": [], "currentHash": "H2"},
                },
            }))
        })
    })
}

#[gpui::test]
fn a_review_reply_with_the_state_needs_no_reload(cx: &mut TestAppContext) {
    let rig = Rig::new(cx, review_with_state(), false);
    rig.ledger.lock().unwrap().views = vec![row("a", "approved"), row("b", "provisional")];
    let lease = rig.open(cx, false);
    assert_eq!(rig.read(cx, |s| s.pending_count()), 1);
    rig.calls.lock().unwrap().clear();
    let surface = lease.id();
    rig.store.update(cx, |store, cx| store.review_row(surface, "b".into(), decisions(&["b"]), cx));
    rig.settle(cx);
    let methods_called: Vec<String> = rig.calls.lock().unwrap().iter().map(|(m, _)| m.clone()).collect();
    assert_eq!(methods_called, [methods::REVIEW_DIRECTIVES], "no reload and no approved-base write");
    assert_eq!(rig.read(cx, |s| s.pending_count()), 0);
    assert_eq!(rig.read(cx, |s| s.approved_base().map(|b| b.revision_id.clone())).as_deref(), Some("r-base"));
    assert_eq!(rig.read(cx, |s| s.load().clone()), Load::Ready);
}

#[gpui::test]
fn a_review_reply_with_the_state_reads_only_the_diff_for_a_diff_surface(cx: &mut TestAppContext) {
    let rig = Rig::new(cx, review_with_state(), false);
    rig.ledger.lock().unwrap().views = vec![row("a", "approved"), row("b", "provisional")];
    let lease = rig.open(cx, true);
    rig.calls.lock().unwrap().clear();
    let surface = lease.id();
    rig.store.update(cx, |store, cx| store.review_row(surface, "b".into(), decisions(&["b"]), cx));
    rig.settle(cx);
    let methods_called: Vec<String> = rig.calls.lock().unwrap().iter().map(|(m, _)| m.clone()).collect();
    assert_eq!(methods_called, [methods::REVIEW_DIRECTIVES, methods::COMPARE_DIRECTIVE_SETS]);
    assert_eq!(rig.calls_of(methods::COMPARE_DIRECTIVE_SETS)[0]["baseRevisionId"], "r-base");
    assert_eq!(rig.read(cx, |s| s.pending_count()), 0);
}
