// Work Item Details "Project" section: the toggle and the worker destination
// send `updateWorkItem` with the new fields, and neither is an undo step.
// Included from `overview.rs`'s test module so they share its fixtures.
use super::*;

#[gpui::test]
fn documentation_inventory_entry_is_available_on_projects(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = instruction_fixture::snapshot("s1");
    snapshot.items.iter_mut().find(|item| item.id == HOUSEKEEPING).unwrap().is_project = true;
    let (overview, _, vcx) = instruction_overview(cx, dir.path(), snapshot, reply_ok);
    let _details = open_details_expanded(&overview, vcx, HOUSEKEEPING);
    assert!(vcx.debug_bounds("project-document-inventory").is_some());
}

#[gpui::test]
fn documentation_inventory_button_reads_then_starts_project_task(cx: &mut gpui::TestAppContext) {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let _guard = runtime.enter();
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = instruction_fixture::snapshot("s1");
    snapshot.items.iter_mut().find(|item| item.id == HOUSEKEEPING).unwrap().is_project = true;
    snapshot.execution_space = Some(mast_proto::work_outline_execution::ExecutionSpace { space_id: "s1".into(), path: "/tmp".into(), device_id: "device".into() });
    let (overview, _, vcx) = instruction_overview(cx, dir.path(), snapshot, reply_ok);
    let (out, mut requests) = tokio::sync::mpsc::channel::<String>(64);
    let (replies, inbound) = tokio::sync::mpsc::channel::<String>(64);
    let state = overview.update(vcx, |overview, _| overview.state.clone());
    state.update(vcx, |state, _| state.set_test_engine(crate::state::EngineHandle::from_test_client(mast_rpc::RpcClient::new(out, inbound))));
    let details = open_details(&overview, vcx, HOUSEKEEPING);
    details.update(vcx, |d, cx| d.store_section_choice("documentation", true, cx));
    vcx.run_until_parked();
    draw(vcx);
    let at = vcx.debug_bounds("project-document-inventory").unwrap().center();
    vcx.simulate_click(at, gpui::Modifiers::default());
    vcx.run_until_parked();
    let frame = requests.try_recv().expect("initial read request");
    let request: serde_json::Value = serde_json::from_str(&frame).unwrap();
    assert_eq!(request["method"], mast_rpc::methods::READ_PROJECT_DOCUMENT_INVENTORY);
    runtime.block_on(async {
        replies.send(serde_json::json!({"id": request["id"], "ok": {"inventory": {"taskId":"x", "observedAt":0}}}).to_string()).await.unwrap();
        while replies.capacity() < replies.max_capacity() { tokio::task::yield_now().await; }
    });
    vcx.run_until_parked();
    assert!(requests.try_recv().is_err(), "malformed read must not start a scan");
    vcx.simulate_click(at, gpui::Modifiers::default());
    vcx.run_until_parked();
    let completed = serde_json::json!({"projectId": HOUSEKEEPING, "taskId":"task", "destinationId":"destination", "ownerDeviceId":"device", "observedAt":1, "artifacts":[], "pending":[]});
    let frame = requests.try_recv().expect("completed inventory read");
    let request: serde_json::Value = serde_json::from_str(&frame).unwrap();
    assert_eq!(request["method"], mast_rpc::methods::READ_PROJECT_DOCUMENT_INVENTORY);
    runtime.block_on(async {
        replies.send(serde_json::json!({"id": request["id"], "ok": {"inventory": completed}}).to_string()).await.unwrap();
        while replies.capacity() < replies.max_capacity() { tokio::task::yield_now().await; }
    });
    vcx.run_until_parked();
    assert!(requests.try_recv().is_err(), "completed inventory must open without a scan");
    vcx.simulate_click(at, gpui::Modifiers::default());
    vcx.run_until_parked();
    let reservation = serde_json::json!({"projectId": HOUSEKEEPING, "taskId":"task", "destinationId":"destination", "ownerDeviceId":"device", "observedAt":0, "artifacts":[], "pending":["Creation pending"]});
    for (index, initial) in [serde_json::json!({"inventory": reservation}), serde_json::json!({"inventory": null})].into_iter().enumerate() {
    for (method, result) in [
        (mast_rpc::methods::READ_PROJECT_DOCUMENT_INVENTORY, initial),
        (mast_rpc::methods::PROJECT_DOCUMENT_INVENTORY, serde_json::json!({"taskId":API, "observedAt":1, "artifacts":[], "pending":["Reconciliation pending"]})),
    ] {
        let request = loop {
            runtime.block_on(async { tokio::task::yield_now().await });
            let frame = requests.try_recv().unwrap_or_else(|_| panic!("missing {method} request"));
            let request: serde_json::Value = serde_json::from_str(&frame).unwrap();
            if request["method"] == method { break request; }
            runtime.block_on(replies.send(serde_json::json!({"id": request["id"], "err": "unavailable"}).to_string())).unwrap();
            vcx.run_until_parked();
        };
        assert_eq!(request["method"], method);
        assert_eq!(request["params"]["projectId"], HOUSEKEEPING);
        if method == mast_rpc::methods::PROJECT_DOCUMENT_INVENTORY {
            assert_eq!(request["params"]["scan"], true);
            assert_eq!(request["params"]["targetDeviceId"], "device");
        }
        runtime.block_on(async {
            replies.send(serde_json::json!({"id": request["id"], "ok": result}).to_string()).await.unwrap();
            while replies.capacity() < replies.max_capacity() { tokio::task::yield_now().await; }
        });
        vcx.run_until_parked();
    }
    assert!(vcx.debug_bounds("project-document-task").is_some());
    if index == 0 {
        vcx.simulate_click(at, gpui::Modifiers::default());
        vcx.run_until_parked();
    }
    }
    vcx.update(|window, cx| details.update(cx, |d, cx| d.begin_title_draft("Unsaved project name", window, cx)));
    let at = vcx.debug_bounds("project-document-task").expect("task link").center();
    vcx.simulate_click(at, gpui::Modifiers::default());
    vcx.run_until_parked();
    let request = details.update(vcx, |d, _| d.captured_confirm.take()).expect("asks before discarding the draft");
    vcx.update(|window, cx| (request.on_decision)(false, window, cx));
    assert!(details.read_with(vcx, |d, cx| d.has_unsaved_draft(cx)));
    vcx.simulate_click(at, gpui::Modifiers::default());
    vcx.run_until_parked();
    let request = details.update(vcx, |d, _| d.captured_confirm.take()).expect("asks again");
    vcx.update(|window, cx| (request.on_decision)(true, window, cx));
    vcx.run_until_parked();
    assert_eq!(overview.read_with(vcx, |o, cx| o.work_item_details.as_ref().map(|d| d.read(cx).item_id.clone())).as_deref(), Some(API));
}

#[gpui::test]
fn the_project_toggle_and_worker_destination_send_updates_and_are_not_undoable(
    cx: &mut gpui::TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let (overview, calls, vcx) = instruction_overview(
        cx,
        dir.path(),
        instruction_fixture::snapshot("s1"),
        reply_ok,
    );
    let details = open_details_expanded(&overview, vcx, HOUSEKEEPING);
    let at = vcx
        .debug_bounds("work-item-project-toggle")
        .expect("project toggle")
        .center();
    vcx.simulate_click(at, gpui::Modifiers::default());
    vcx.run_until_parked();
    let last = calls.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last["op"], "updateWorkItem");
    assert_eq!(last["changes"]["isProject"], true);
    assert_eq!(last["changes"]["coordination"], serde_json::json!({"kind":"off"}));

    let at = vcx.debug_bounds("project-coordination-manager").expect("Manager choice").center();
    vcx.simulate_click(at, gpui::Modifiers::default());
    vcx.run_until_parked();
    let last = calls.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last["changes"]["coordination"], serde_json::json!({"kind":"manager", "delegate":true}));

    details.update(vcx, |d, cx| {
        d.set_worker_destination(Some("tickets".into()), cx)
    });
    vcx.run_until_parked();
    let last = calls.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last["changes"]["workerDestination"], "tickets");
    details.update(vcx, |d, cx| d.set_worker_destination(None, cx));
    vcx.run_until_parked();
    let last = calls.lock().unwrap().last().cloned().unwrap();
    assert!(last["changes"]["workerDestination"].is_null());
    assert!(last["changes"].get("workerDestination").is_some());

    // Project settings never land on the undo stack.
    let snapshot = instruction_fixture::snapshot("s1");
    let changes = mast_proto::WorkItemChanges {
        is_project: Some(true),
        ..Default::default()
    };
    assert!(
        crate::work_outline::action_log::update_entry(&snapshot, HOUSEKEEPING, &changes, None)
            .is_none()
    );
}

#[gpui::test]
fn project_page_queue_section_shows_who_paused_and_why(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = instruction_fixture::snapshot("s1");
    let project = snapshot.items.iter_mut().find(|item| item.id == HOUSEKEEPING).unwrap();
    project.is_project = true;
    project.queue_paused = true;
    project.queue_pause = Some(mast_proto::QueuePauseNote {
        by: mast_proto::QueuePausedBy::Manager,
        reason: Some("release freeze".into()),
        chat_id: None,
    });
    let (overview, _, vcx) = instruction_overview(cx, dir.path(), snapshot, reply_ok);
    let _details = open_details_expanded(&overview, vcx, HOUSEKEEPING);
    assert!(vcx.debug_bounds("work-queue-pause-toggle").is_some());
    assert!(vcx.debug_bounds("work-queue-pause-note").is_some());
}

#[gpui::test]
fn project_page_queue_section_has_no_note_for_a_running_queue(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = instruction_fixture::snapshot("s1");
    snapshot.items.iter_mut().find(|item| item.id == HOUSEKEEPING).unwrap().is_project = true;
    let (overview, _, vcx) = instruction_overview(cx, dir.path(), snapshot, reply_ok);
    let _details = open_details_expanded(&overview, vcx, HOUSEKEEPING);
    assert!(vcx.debug_bounds("work-queue-pause-toggle").is_some());
    assert!(vcx.debug_bounds("work-queue-pause-note").is_none());
}

/// The Swarm section reads quota, Living Docs and the pinned plan only while it
/// is open. The reads go to the engine, so a test engine records them.
#[gpui::test]
fn swarm_reads_only_when_its_section_is_open(cx: &mut gpui::TestAppContext) {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let _guard = runtime.enter();
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = instruction_fixture::snapshot("s1");
    snapshot.items.iter_mut().find(|item| item.id == HOUSEKEEPING).unwrap().is_project = true;
    let (overview, _, vcx) = instruction_overview(cx, dir.path(), snapshot, reply_ok);
    let (out, mut requests) = tokio::sync::mpsc::channel::<String>(256);
    let (_replies, inbound) = tokio::sync::mpsc::channel::<String>(256);
    let state = overview.update(vcx, |overview, _| overview.state.clone());
    state.update(vcx, |state, _| state.set_test_engine(crate::state::EngineHandle::from_test_client(mast_rpc::RpcClient::new(out, inbound))));
    let details = open_details(&overview, vcx, HOUSEKEEPING);
    vcx.simulate_resize(gpui::size(gpui::px(1200.0), gpui::px(9000.0)));
    draw(vcx);

    let swarm_reads = |requests: &mut tokio::sync::mpsc::Receiver<String>| {
        let mut methods = Vec::new();
        while let Ok(frame) = requests.try_recv() {
            let request: serde_json::Value = serde_json::from_str(&frame).unwrap();
            let method = request["method"].as_str().unwrap_or_default().to_owned();
            if method == mast_rpc::methods::GET_LIVING_DOCS || method == mast_rpc::methods::GET_QUOTA_HEADROOM {
                methods.push(method);
            }
        }
        methods.sort();
        methods
    };
    let toggle = |vcx: &mut gpui::VisualTestContext| {
        let at = row_bounds(vcx, "detail-section-swarm-toggle".into()).expect("the Swarm header is drawn").center();
        vcx.simulate_click(at, gpui::Modifiers::default());
        vcx.run_until_parked();
        draw(vcx);
    };

    assert!(row_bounds(vcx, "detail-section-swarm".into()).is_some());
    assert!(!details.read_with(vcx, |d, cx| d.section_is_open("swarm", cx)), "closed by default");
    vcx.run_until_parked();
    draw(vcx);
    assert!(swarm_reads(&mut requests).is_empty(), "a closed Swarm section sends no read");

    toggle(vcx);
    assert!(details.read_with(vcx, |d, cx| d.section_is_open("swarm", cx)));
    let mut expected = vec![mast_rpc::methods::GET_LIVING_DOCS.to_owned(), mast_rpc::methods::GET_QUOTA_HEADROOM.to_owned()];
    expected.sort();
    assert_eq!(swarm_reads(&mut requests), expected, "opening reads Living Docs and quota once each");
    draw(vcx);
    assert!(swarm_reads(&mut requests).is_empty(), "drawing an open section again does not read again");

    toggle(vcx);
    assert!(!details.read_with(vcx, |d, cx| d.section_is_open("swarm", cx)));
    draw(vcx);
    assert!(swarm_reads(&mut requests).is_empty(), "closing sends no read");
}

/// The selectors in the Item page (S2) table of `docs/internal/w5-t12b-acceptance.md`,
/// section 10, that are debug selectors in the code, by the fixture that draws them.
/// Rows of that table with no selector of their own (`work-item-crumb`, `waiting-week`,
/// `waiting-clear`, `waiting-custom`, `work-item-child`, the reference buttons,
/// `work-item-archive`, `work-item-restore`, and the toggles of the retired
/// description, effective and references blocks) have nothing to measure and are
/// left out; so are the ones that need state this fixture does not have:
/// `work-item-open-plan` (a pinned plan), `work-item-review-work` (a branch review
/// in the Shell), `project-document-task` (a documentation scan),
/// `work-item-description-editor`, `-save` and `-cancel` (the editor open) and
/// `work-item-details-error` (an error).
///
/// Any item, archived or not.
const ITEM_PAGE_ANY_ITEM: &[&str] = &[
    "work-item-crumb-space-root",
    "work-item-associate-toggle",
    "waiting-tomorrow",
    "work-item-project-toggle",
    "work-item-save-template",
];
/// An item that is not archived: the action bar's Start Chat.
const ITEM_PAGE_LIVE_ITEM: &[&str] = &["work-item-start-chat"];
/// An item with an associated Chat (API has `chat-api` and a dangling `chat-ghost`).
const ITEM_PAGE_WITH_CHATS: &[&str] = &["work-item-chat-0", "work-item-chat-remove-0"];
/// An item that is not a project: Convert to project.
const ITEM_PAGE_PLAIN_ITEM: &[&str] = &["work-item-convert-project"];
/// A project: the action bar's documentation inventory and re-sync.
const ITEM_PAGE_PROJECT: &[&str] = &["project-document-inventory", "project-resync-start"];

#[gpui::test]
fn every_inventoried_item_page_selector_is_present(cx: &mut gpui::TestAppContext) {
    use crate::work_outline::section_state::{DetailKind, registry};
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = instruction_fixture::snapshot("s1");
    snapshot.items.iter_mut().find(|item| item.id == HOUSEKEEPING).unwrap().is_project = true;
    let (overview, _, vcx) = instruction_overview(cx, dir.path(), snapshot, reply_ok);
    vcx.simulate_resize(gpui::size(gpui::px(1200.0), gpui::px(20000.0)));
    draw(vcx);

    let check = |vcx: &mut gpui::VisualTestContext, fixture: &str, present: &[&[&str]], absent: &[&[&str]]| {
        for selector in present.iter().flat_map(|group| group.iter()) {
            assert!(row_bounds(vcx, (*selector).to_owned()).is_some(), "{fixture} draws {selector}");
        }
        for selector in absent.iter().flat_map(|group| group.iter()) {
            assert!(row_bounds(vcx, (*selector).to_owned()).is_none(), "{fixture} does not draw {selector}");
        }
    };
    let expand_all = |vcx: &mut gpui::VisualTestContext, details: &Entity<WorkItemDetails>| {
        details.update(vcx, |d, cx| d.set_all_sections_for_test(true, cx));
        draw(vcx);
    };

    let details = open_details(&overview, vcx, API);
    expand_all(vcx, &details);
    check(
        vcx,
        "a plain item with chats",
        &[ITEM_PAGE_ANY_ITEM, ITEM_PAGE_LIVE_ITEM, ITEM_PAGE_WITH_CHATS, ITEM_PAGE_PLAIN_ITEM],
        &[ITEM_PAGE_PROJECT],
    );

    let details = open_details(&overview, vcx, HOUSEKEEPING);
    expand_all(vcx, &details);
    check(
        vcx,
        "a project",
        &[ITEM_PAGE_ANY_ITEM, ITEM_PAGE_LIVE_ITEM, ITEM_PAGE_PROJECT],
        &[ITEM_PAGE_PLAIN_ITEM, ITEM_PAGE_WITH_CHATS],
    );

    let details = open_details(&overview, vcx, RETIRED);
    expand_all(vcx, &details);
    check(
        vcx,
        "an archived item",
        &[ITEM_PAGE_ANY_ITEM, ITEM_PAGE_PLAIN_ITEM],
        &[ITEM_PAGE_LIVE_ITEM, ITEM_PAGE_PROJECT],
    );

    let details = open_details(&overview, vcx, "");
    expand_all(vcx, &details);
    check(vcx, "the Space root", &[], &[ITEM_PAGE_LIVE_ITEM, ITEM_PAGE_PROJECT]);
    for spec in registry(DetailKind::SpaceRoot) {
        if fixture_cannot_show(DetailKind::SpaceRoot, spec.id) {
            continue;
        }
        assert!(row_bounds(vcx, format!("detail-section-{}", spec.id)).is_some(), "the Space root draws {}", spec.id);
        assert!(details.read_with(vcx, |d, cx| d.section_is_open(spec.id, cx)), "Expand all opened {}", spec.id);
    }
}

// The Tracker flow for one descendant project's Manager slot: adopt an
// existing chat into the vacant slot, see its settings, then hand the occupied
// slot off. Each step sends the one call the host expects, for the same
// project and (for the hand-off) the chat the adoption made the holder.
#[gpui::test]
fn manager_slot_flow_adopts_a_chat_shows_its_settings_and_hands_it_off(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = instruction_fixture::snapshot("s1");
    snapshot.items.iter_mut().find(|item| item.id == HOUSEKEEPING).unwrap().is_project = true;
    let reply = |params: &serde_json::Value| {
        if params.get("projectItemId").is_some() {
            let role = serde_json::json!({
                "id": "r", "role": "manager", "scopeItemId": HOUSEKEEPING, "currentChatId": params["chatId"],
                "chain": [params["chatId"]], "fallbackChain": [], "state": "idle",
            });
            return Ok(serde_json::json!({"role": role, "replayed": false}));
        }
        if params.get("summary").is_some() {
            return Ok(serde_json::json!({
                "chatId": "successor", "messageId": "m", "commandId": "c", "executionRoot": "/tmp", "state": "started",
            }));
        }
        Ok(serde_json::json!({}))
    };
    let (overview, calls, vcx) = instruction_overview(cx, dir.path(), snapshot.clone(), reply);
    let _details = open_details_expanded(&overview, vcx, HOUSEKEEPING);
    // The overview feeds the panel its chats and snapshot on every draw, so the
    // flow changes those, as the app does when a watch frame arrives.
    let set = |vcx: &mut gpui::VisualTestContext, snapshot: &WorkOutlineSnapshot| {
        overview.update(vcx, |o, cx| o.set_outline_loads(fixture_loads(Some(snapshot.clone())), cx));
        draw(vcx);
    };
    let click = |vcx: &mut gpui::VisualTestContext, selector: String| {
        let at = row_bounds(vcx, selector.clone()).unwrap_or_else(|| panic!("{selector} is drawn")).center();
        vcx.simulate_click(at, gpui::Modifiers::default());
        vcx.run_until_parked();
        draw(vcx);
    };
    let chat = CHAT_LOOSE_A;
    set(vcx, &snapshot);
    // Vacant: settings show their defaults, there is no Hand Off.
    assert!(row_bounds(vcx, "project-manager-read-only".into()).is_some() && row_bounds(vcx, "project-manager-worker-model".into()).is_some());
    // The Worker model is a read-only chip fed by the resolver, with a link to its source.
    assert!(row_bounds(vcx, "project-manager-worker-model-source".into()).is_some());
    assert!(row_bounds(vcx, "models-worker-model".into()).is_some(), "the Models Worker row is the source it points at");
    assert!(row_bounds(vcx, "project-manager-hand-off".into()).is_none());
    click(vcx, "project-manager-use-existing".into());
    click(vcx, format!("project-manager-adopt:{chat}"));
    let sent = calls.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!((sent[0]["projectItemId"].as_str(), sent[0]["chatId"].as_str()), (Some(HOUSEKEEPING), Some(chat)));
    // The watch frame then carries the holder: Hand Off replaces Use Existing Chat.
    snapshot.standing_roles.push(mast_proto::StandingRole {
        id: "r".into(),
        role: mast_proto::StandingRoleKind::Manager,
        scope_item_id: HOUSEKEEPING.into(),
        current_chat_id: Some(chat.into()),
        chain: vec![chat.into()],
        fallback_chain: Vec::new(),
        state: mast_proto::StandingRoleState::Idle,
        worker_model: None,
        read_only: None,
        disabled_at_ms: None,
    });
    set(vcx, &snapshot);
    assert!(row_bounds(vcx, "project-manager-use-existing".into()).is_none());
    click(vcx, "project-manager-hand-off".into());
    assert_eq!(calls.lock().unwrap().len(), 1, "asking for confirmation sends nothing");
    click(vcx, "project-manager-hand-off-confirm".into());
    let sent = calls.lock().unwrap().clone();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!((sent[1]["chatId"].as_str(), sent[1]["archive"].as_bool()), (Some(chat), Some(true)));
    // The slot still shows the old holder until the watch frame moves it, but
    // a second hand-off cannot be started meanwhile.
    assert!(row_bounds(vcx, "project-manager-hand-off".into()).is_none());
    assert!(row_bounds(vcx, "project-manager-hand-off-pending".into()).is_some());
}

const NEEDS_A_SWARM_READ: &[&str] = &["swarm"];
const NEEDS_A_RESYNC_RUN: &[&str] = &["resync"];
const NEEDS_PENDING_PROPOSALS: &[&str] = &["proposals"];
const NEEDS_A_DOCUMENTATION_SCAN: &[&str] = &["documentation"];
const NEEDS_A_LINEAR_OR_PR_LINK: &[&str] = &["integrations"];
const NEEDS_CHILD_ITEMS: &[&str] = &["items"];
const NEEDS_A_PROJECT_ANCESTOR: &[&str] = &["queue"];

fn fixture_cannot_show(kind: crate::work_outline::section_state::DetailKind, id: &str) -> bool {
    use crate::work_outline::section_state::DetailKind;
    [
        NEEDS_A_SWARM_READ,
        NEEDS_A_RESYNC_RUN,
        NEEDS_PENDING_PROPOSALS,
        NEEDS_A_DOCUMENTATION_SCAN,
        NEEDS_A_LINEAR_OR_PR_LINK,
    ]
    .iter()
    .any(|ids| ids.contains(&id))
        || (kind == DetailKind::Project && NEEDS_CHILD_ITEMS.contains(&id))
        || (kind == DetailKind::Item && NEEDS_A_PROJECT_ANCESTOR.contains(&id))
}

/// Which of a kind's registry sections are drawn on the open page.
fn drawn_section_ids(
    vcx: &mut gpui::VisualTestContext,
    kind: crate::work_outline::section_state::DetailKind,
) -> Vec<&'static str> {
    crate::work_outline::section_state::registry(kind)
        .iter()
        .map(|spec| spec.id)
        .filter(|id| row_bounds(vcx, format!("detail-section-{id}")).is_some())
        .collect()
}

/// Click a section's header and check that its open state and its height flip.
fn flip_section_and_check(
    vcx: &mut gpui::VisualTestContext,
    details: &Entity<WorkItemDetails>,
    id: &'static str,
) {
    let height = |vcx: &mut gpui::VisualTestContext| {
        f32::from(row_bounds(vcx, format!("detail-section-{id}")).unwrap_or_else(|| panic!("{id} is drawn")).size.height)
    };
    for _ in 0..2 {
        let was_open = details.read_with(vcx, |d, cx| d.section_is_open(id, cx));
        let before = height(vcx);
        let at = row_bounds(vcx, format!("detail-section-{id}-toggle"))
            .unwrap_or_else(|| panic!("{id} has a toggle"))
            .center();
        vcx.simulate_click(at, gpui::Modifiers::default());
        vcx.run_until_parked();
        draw(vcx);
        assert_eq!(details.read_with(vcx, |d, cx| d.section_is_open(id, cx)), !was_open, "{id} flips on a click");
        let after = height(vcx);
        if was_open {
            assert!(after < before, "{id} closed: {after} should be shorter than {before}");
        } else {
            assert!(after > before, "{id} opened: {after} should be taller than {before}");
        }
    }
}

#[gpui::test]
fn every_rendered_section_of_a_project_a_plain_item_and_the_space_root_uses_detail_section_and_toggles(
    cx: &mut gpui::TestAppContext,
) {
    use crate::work_outline::section_state::DetailKind;
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = instruction_fixture::snapshot("s1");
    snapshot.items.iter_mut().find(|item| item.id == HOUSEKEEPING).unwrap().is_project = true;
    let (overview, _, vcx) = instruction_overview(cx, dir.path(), snapshot, reply_ok);
    vcx.simulate_resize(gpui::size(gpui::px(1200.0), gpui::px(9000.0)));
    draw(vcx);

    let fixtures: [(&str, DetailKind, &[&str], &str); 3] = [
        (
            HOUSEKEEPING,
            DetailKind::Project,
            &["required-actions", "chats", "queue", "models", "description", "instructions", "project", "manager"],
            "description",
        ),
        (
            API,
            DetailKind::Item,
            &["required-actions", "chats", "items", "models", "description", "instructions", "project"],
            "description",
        ),
        (
            "",
            DetailKind::SpaceRoot,
            &[
                "approval-rules",
                "required-actions",
                "friction",
                "instructions",
                "execution",
                "templates",
                "linear",
                "pr-sync",
                "pr-prompts",
                "worker-automation",
                "worker-context-window",
                "worker-call-nudge",
                "models",
                "review-launch",
            ],
            "instructions",
        ),
    ];
    for (item, kind, required, flipped) in fixtures {
        let details = open_details(&overview, vcx, item);
        let drawn: Vec<&str> = drawn_section_ids(vcx, kind);
        assert!(!drawn.is_empty(), "{kind:?} draws sections");
        for id in required {
            assert!(drawn.contains(id), "{kind:?} draws detail-section-{id}; drew {drawn:?}");
        }
        for spec in crate::work_outline::section_state::registry(kind) {
            if fixture_cannot_show(kind, spec.id) {
                continue;
            }
            assert!(row_bounds(vcx, format!("detail-section-{}", spec.id)).is_some(), "{kind:?} {}", spec.id);
            assert!(row_bounds(vcx, format!("detail-section-{}-toggle", spec.id)).is_some(), "{kind:?} {} toggle", spec.id);
        }
        flip_section_and_check(vcx, &details, flipped);
    }
}

#[gpui::test]
fn space_root_first_visit_groups_and_all_closed(cx: &mut gpui::TestAppContext) {
    use crate::work_outline::section_state::DetailKind;
    let dir = tempfile::tempdir().unwrap();
    let (overview, _, vcx) = instruction_overview(cx, dir.path(), instruction_fixture::snapshot("s1"), reply_ok);
    vcx.simulate_resize(gpui::size(gpui::px(1200.0), gpui::px(9000.0)));
    let details = open_details(&overview, vcx, "");
    let groups: [(&str, &[&str]); 5] = [
        ("attention", &["required-actions", "friction"]),
        ("instructions", &["instructions", "execution", "templates"]),
        ("automation", &["worker-automation", "worker-context-window", "worker-call-nudge", "approval-rules"]),
        ("models-review", &["models", "review-launch", "pr-prompts"]),
        ("integrations", &["linear", "pr-sync"]),
    ];
    let top = |vcx: &mut gpui::VisualTestContext, selector: String| {
        f32::from(row_bounds(vcx, selector.clone()).unwrap_or_else(|| panic!("{selector} is drawn")).origin.y)
    };
    for (group, ids) in groups {
        let label = top(vcx, format!("details-group-{group}"));
        for id in ids {
            assert!(label < top(vcx, format!("detail-section-{id}")), "{id} sits under the {group} label");
        }
    }
    let order: Vec<f32> = groups.iter().map(|(group, _)| top(vcx, format!("details-group-{group}"))).collect();
    assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "the groups are in order: {order:?}");
    for id in drawn_section_ids(vcx, DetailKind::SpaceRoot) {
        assert!(!details.read_with(vcx, |d, cx| d.section_is_open(id, cx)), "{id} starts closed on the Space root");
    }
}

#[gpui::test]
fn project_first_visit_defaults(cx: &mut gpui::TestAppContext) {
    use crate::work_outline::section_state::{default_open, DetailKind};
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = instruction_fixture::snapshot("s1");
    snapshot.items.iter_mut().find(|item| item.id == HOUSEKEEPING).unwrap().is_project = true;
    let (overview, _, vcx) = instruction_overview(cx, dir.path(), snapshot, reply_ok);
    vcx.simulate_resize(gpui::size(gpui::px(1200.0), gpui::px(9000.0)));
    let details = open_details(&overview, vcx, HOUSEKEEPING);
    for id in drawn_section_ids(vcx, DetailKind::Project) {
        let forced = details.read_with(vcx, |d, _| d.forced_sections_for_test().contains(id));
        let open = details.read_with(vcx, |d, cx| d.section_is_open(id, cx));
        assert!(open == default_open(DetailKind::Project, id) || forced, "{id} takes its project default");
    }
}

#[gpui::test]
fn expand_all_opens_sections_but_no_nested_child_and_collapse_all_clears_it(cx: &mut gpui::TestAppContext) {
    use crate::work_outline::section_state::DetailKind;
    let dir = tempfile::tempdir().unwrap();
    let (overview, _, vcx) = instruction_overview(cx, dir.path(), instruction_fixture::snapshot("s1"), reply_ok);
    vcx.simulate_resize(gpui::size(gpui::px(1200.0), gpui::px(9000.0)));
    let details = open_details(&overview, vcx, "");
    details.update(vcx, |d, cx| d.set_all_sections_for_test(true, cx));
    draw(vcx);
    assert!(!details.read_with(vcx, |d, _| d.any_nested_expanded_for_test()), "Expand all opens no nested child");
    details.update(vcx, |d, cx| d.set_all_sections_for_test(false, cx));
    draw(vcx);
    for id in drawn_section_ids(vcx, DetailKind::SpaceRoot) {
        assert!(!details.read_with(vcx, |d, cx| d.section_is_open(id, cx)), "Collapse all closed {id}");
    }
    assert!(!details.read_with(vcx, |d, _| d.any_nested_expanded_for_test()), "Collapse all clears nested state");
}

#[gpui::test]
fn section_header_toggles_from_the_keyboard(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (overview, _, vcx) = instruction_overview(cx, dir.path(), instruction_fixture::snapshot("s1"), reply_ok);
    vcx.simulate_resize(gpui::size(gpui::px(1200.0), gpui::px(9000.0)));
    let details = open_details(&overview, vcx, "");
    let was = details.read_with(vcx, |d, cx| d.section_is_open("instructions", cx));
    vcx.update(|window, cx| {
        let handle = details.read(cx).section_focus_for_test("instructions");
        window.focus(&handle, cx);
    });
    vcx.simulate_keystrokes("enter");
    draw(vcx);
    assert_eq!(details.read_with(vcx, |d, cx| d.section_is_open("instructions", cx)), !was, "Enter toggles the focused header");
    vcx.simulate_keystrokes("space");
    draw(vcx);
    assert_eq!(details.read_with(vcx, |d, cx| d.section_is_open("instructions", cx)), was, "Space toggles it back");
}

#[gpui::test]
fn reopening_a_section_resets_its_children(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (overview, _, vcx) = instruction_overview(cx, dir.path(), instruction_fixture::snapshot("s1"), reply_ok);
    vcx.simulate_resize(gpui::size(gpui::px(1200.0), gpui::px(9000.0)));
    let details = open_details(&overview, vcx, "");
    details.update(vcx, |d, cx| {
        d.store_section_choice("instructions", true, cx);
        d.store_section_choice("templates", true, cx);
        d.expand_nested_for_test(cx);
    });
    draw(vcx);
    assert!(details.read_with(vcx, |d, _| d.any_nested_expanded_for_test()), "a child is open");
    for id in ["instructions", "templates"] {
        let at = row_bounds(vcx, format!("detail-section-{id}-toggle")).unwrap_or_else(|| panic!("{id} toggle")).center();
        vcx.simulate_click(at, gpui::Modifiers::default());
        vcx.run_until_parked();
        draw(vcx);
        assert!(!details.read_with(vcx, |d, cx| d.section_is_open(id, cx)), "{id} closed");
    }
    assert!(!details.read_with(vcx, |d, _| d.any_nested_expanded_for_test()), "closing the parents folds the children");
    for id in ["instructions", "templates"] {
        let at = row_bounds(vcx, format!("detail-section-{id}-toggle")).unwrap().center();
        vcx.simulate_click(at, gpui::Modifiers::default());
        vcx.run_until_parked();
        draw(vcx);
        assert!(details.read_with(vcx, |d, cx| d.section_is_open(id, cx)), "{id} reopened");
    }
    assert!(!details.read_with(vcx, |d, _| d.any_nested_expanded_for_test()), "reopening shows the children collapsed");
}

#[gpui::test]
fn a_reveal_opens_the_section_but_no_child(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = instruction_fixture::snapshot("s1");
    snapshot.items.iter_mut().find(|item| item.id == HOUSEKEEPING).unwrap().is_project = true;
    let (overview, _, vcx) = instruction_overview(cx, dir.path(), snapshot, reply_ok);
    vcx.simulate_resize(gpui::size(gpui::px(1200.0), gpui::px(9000.0)));
    let details = open_details(&overview, vcx, "");
    for id in ["instructions", "directives", "proposals"] {
        assert!(!details.read_with(vcx, |d, cx| d.section_is_open(id, cx)), "{id} starts closed");
        details.update(vcx, |d, cx| d.reveal_section_for_test(id, cx));
        draw(vcx);
        assert!(details.read_with(vcx, |d, cx| d.section_is_open(id, cx)), "{id} is revealed");
    }
    assert!(!details.read_with(vcx, |d, _| d.any_nested_expanded_for_test()), "no instruction fold or template row opened");
    let stored = crate::overview_positions::load_string_set(dir.path(), crate::overview_positions::DETAILS_SECTIONS_FILE);
    assert!(stored.is_empty(), "a reveal is never stored: {stored:?}");

    let project = open_details(&overview, vcx, HOUSEKEEPING);
    assert!(!project.read_with(vcx, |d, cx| d.section_is_open("swarm", cx)), "swarm starts closed");
    project.update(vcx, |d, cx| d.reveal_section_for_test("swarm", cx));
    assert!(project.read_with(vcx, |d, cx| d.section_is_open("swarm", cx)), "swarm is revealed");
    assert!(!project.read_with(vcx, |d, _| d.any_nested_expanded_for_test()));
}

#[gpui::test]
fn collapse_all_closes_a_revealed_section(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (overview, _, vcx) = instruction_overview(cx, dir.path(), instruction_fixture::snapshot("s1"), reply_ok);
    vcx.simulate_resize(gpui::size(gpui::px(1200.0), gpui::px(9000.0)));
    let details = open_details(&overview, vcx, "");
    details.update(vcx, |d, cx| d.reveal_section_for_test("instructions", cx));
    draw(vcx);
    assert!(details.read_with(vcx, |d, cx| d.section_is_open("instructions", cx)));
    details.update(vcx, |d, cx| d.set_all_sections_for_test(false, cx));
    draw(vcx);
    assert!(!details.read_with(vcx, |d, cx| d.section_is_open("instructions", cx)), "Collapse all closes the reveal");
    let stored = crate::overview_positions::load_string_set(dir.path(), crate::overview_positions::DETAILS_SECTIONS_FILE);
    assert!(
        stored.iter().any(|entry| entry.starts_with("closed:") && entry.ends_with(":instructions")),
        "the file holds an explicit closed entry: {stored:?}"
    );
    details.update(vcx, |d, cx| d.reveal_section_for_test("instructions", cx));
    draw(vcx);
    assert!(details.read_with(vcx, |d, cx| d.section_is_open("instructions", cx)), "a later reveal opens it again");
}
