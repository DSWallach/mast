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
    let _details = open_details(&overview, vcx, HOUSEKEEPING);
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
    let details = open_details(&overview, vcx, HOUSEKEEPING);
    let at = vcx
        .debug_bounds("work-item-project-toggle")
        .expect("project toggle")
        .center();
    vcx.simulate_click(at, gpui::Modifiers::default());
    vcx.run_until_parked();
    let last = calls.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last["op"], "updateWorkItem");
    assert_eq!(last["changes"]["isProject"], true);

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
    let _details = open_details(&overview, vcx, HOUSEKEEPING);
    assert!(vcx.debug_bounds("work-queue-pause-toggle").is_some());
    assert!(vcx.debug_bounds("work-queue-pause-note").is_some());
}

#[gpui::test]
fn project_page_queue_section_has_no_note_for_a_running_queue(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = instruction_fixture::snapshot("s1");
    snapshot.items.iter_mut().find(|item| item.id == HOUSEKEEPING).unwrap().is_project = true;
    let (overview, _, vcx) = instruction_overview(cx, dir.path(), snapshot, reply_ok);
    let _details = open_details(&overview, vcx, HOUSEKEEPING);
    assert!(vcx.debug_bounds("work-queue-pause-toggle").is_some());
    assert!(vcx.debug_bounds("work-queue-pause-note").is_none());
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
    let _details = open_details(&overview, vcx, HOUSEKEEPING);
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
