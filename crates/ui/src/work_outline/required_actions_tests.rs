// Milestone 4 user interface tests (Required Actions, completion with open
// requests, rollups, proposals). Included from `overview.rs`'s test module
// so they share its Overview fixtures.
use super::*;

use crate::work_outline::required_actions::fixture as m4;
use crate::work_outline::store::{WorkItemEffectiveStatus, WorkItemStatus};

fn m4_overview<'a>(
    cx: &'a mut gpui::TestAppContext,
    dir: &std::path::Path,
    snapshot: WorkOutlineSnapshot,
    reply: impl Fn(&serde_json::Value) -> Result<serde_json::Value, mast_rpc::RpcError>
    + Send
    + Sync
    + 'static,
) -> (
    Entity<Overview>,
    OutlineCalls,
    &'a mut gpui::VisualTestContext,
) {
    instruction_overview(cx, dir, snapshot, reply)
}

/// The Overview's chat panel closes itself when no Chat is selected (no
/// Shell in these tests), so select the Chat an Open is expected to show.
fn select_chat(overview: &Entity<Overview>, vcx: &mut gpui::VisualTestContext, chat_id: &str) {
    let state = overview.read_with(vcx, |o, _| o.state.clone());
    state.update(vcx, |state, _| state.selected_chat = Some(chat_id.into()));
}

fn click(vcx: &mut gpui::VisualTestContext, selector: String) {
    let at = row_bounds(vcx, selector.clone())
        .unwrap_or_else(|| panic!("{selector} renders"))
        .center();
    vcx.simulate_click(at, gpui::Modifiers::default());
    vcx.run_until_parked();
    draw(vcx);
}

fn open_global(
    overview: &Entity<Overview>,
    vcx: &mut gpui::VisualTestContext,
) -> Entity<crate::work_outline::required_actions_view::RequiredActionsList> {
    vcx.update(|window, cx| {
        overview.update(cx, |o, cx| {
            o.run_work_outline_command(WorkOutlineCommand::OpenRequiredActions, window, cx)
        })
    });
    draw(vcx);
    overview.read_with(vcx, |o, _| o.required_actions_panel().unwrap())
}

#[gpui::test]
fn merged_pr_request_marks_its_item_done_in_one_mutation(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = m4::snapshot("s1");
    snapshot.user_action_requests.retain(|request| request.id == m4::R_UI);
    let request = &mut snapshot.user_action_requests[0];
    request.kind = Some(mast_proto::work_outline_user_actions::UserActionKind::Approve);
    request.origin_kind = mast_proto::UserActionOriginKind::System;
    request.chat_id.clear();
    request.dedupe_key = Some("merged-pr-completion:acme/repo#1".into());
    let item_id = request.work_item_id.clone();
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), snapshot, reply_ok);
    open_global(&overview, vcx);
    click(vcx, format!("required-actions-approve-{}", m4::R_UI));
    let recorded = calls.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["op"], "updateWorkItem");
    assert_eq!(recorded[0]["workItemId"], item_id);
    assert_eq!(recorded[0]["changes"]["status"], "completed");
    assert_eq!(recorded[0]["changes"]["completionRequestId"], m4::R_UI);
}

#[gpui::test]
fn handoff_card_displays_cached_lifecycle(cx: &mut gpui::TestAppContext) {
    use mast_proto::{PullRequestRef, PullRequestReviewDecision, PullRequestState, PullRequestStatusSummary};
    use mast_proto::work_outline_user_actions::{RequestFact, UserActionKind};
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = m4::snapshot("s1");
    let request = snapshot.user_action_requests.iter_mut().find(|request| request.id == m4::R_UI).unwrap();
    request.kind = Some(UserActionKind::Handoff);
    request.facts.push(RequestFact { label: "Branch".into(), value: "feature/a".into() });
    let (overview, _, vcx) = m4_overview(cx, dir.path(), snapshot, reply_ok);
    let state = overview.read_with(vcx, |overview, _| overview.state.clone());
    state.update(vcx, |state, _| {
        let chat = state.chats.iter_mut().find(|chat| chat.id == "chat-ui").unwrap();
        chat.branch = Some("feature/a".into());
        chat.linked_pr_url = Some("https://github.com/acme/app/pull/6".into());
    });
    let list = open_global(&overview, vcx);
    assert!(row_bounds(vcx, format!("required-actions-lifecycle-{}-Ready", m4::R_UI)).is_some());
    let links = mast_engine::pr_ticket_cache::ChatLinkStatus {
        pr_links: vec![6, 7].into_iter().map(|number| mast_engine::pr_ticket_cache::PrLinkStatus {
            url: format!("https://github.com/acme/app/pull/{number}"), source: None, detail: None,
        }).collect(), ..Default::default()
    };
    list.update(vcx, |list, cx| list.set_handoff_chat_links_for_test("chat-ui", &links, cx));
    state.update(vcx, |state, cx| {
        state.github.set_ready_for_test(PullRequestStatusSummary {
            pr_ref: PullRequestRef::new("other", "repo", 99),
            head_ref_name: Some("feature/a".into()), state: PullRequestState::Merged,
            ..Default::default()
        }, false);
        cx.notify();
    });
    let mut status = PullRequestStatusSummary { pr_ref: PullRequestRef::new("acme", "app", 7), head_ref_name: Some("feature/a".into()), ..Default::default() };
    for (pr_state, review, label) in [
        (PullRequestState::Open, Some(PullRequestReviewDecision::Approved), "Waiting to land"),
        (PullRequestState::Merged, None, "Landed"),
        (PullRequestState::Closed, None, "Closed"),
    ] {
        status.state = pr_state;
        status.review_decision = review;
        state.update(vcx, |state, cx| { state.github.set_ready_for_test(status.clone(), false); cx.notify(); });
        vcx.run_until_parked();
        draw(vcx);
        assert!(row_bounds(vcx, format!("required-actions-lifecycle-{}-{label}", m4::R_UI)).is_some(), "{label}");
    }
}

/// Global Required Actions: rows (duplicates folded), a missing origin Chat
/// stays inspectable but cannot be opened, Resolve sends the note, history
/// is collapsed, Open lands in the origin Chat.
#[gpui::test]
fn global_required_actions_list_resolve_open_and_missing_chat(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), m4::snapshot("s1"), reply_ok);
    let list = open_global(&overview, vcx);
    assert!(vcx.debug_bounds("required-actions-panel").is_some());
    assert!(row_bounds(vcx, format!("required-actions-row-{}", m4::R_UI)).is_some());
    assert!(row_bounds(vcx, format!("required-actions-row-{}", m4::R_API)).is_some());
    assert!(
        row_bounds(vcx, format!("required-actions-row-{}", m4::R_UI_DUP)).is_none(),
        "the duplicate folds into its canonical request"
    );
    let rows = list.read_with(vcx, |list, _| list.rows());
    assert_eq!(rows.open.len(), 2);
    let missing = rows
        .open
        .iter()
        .find(|r| r.request_id == m4::R_API)
        .unwrap();
    assert_eq!(missing.chat_label, "Chat unavailable");
    assert_eq!(missing.path, "Launch v2 \u{203a} API");

    // Open on a missing Chat does nothing; the row stays.
    click(vcx, format!("required-actions-open-{}", m4::R_API));
    overview.read_with(vcx, |o, _| {
        assert!(o.required_actions_panel.is_some());
        assert!(!o.chat_panel_open);
    });

    // History is collapsed until opened.
    assert!(row_bounds(vcx, format!("required-actions-history-row-{}", m4::R_AUTH)).is_none());
    click(vcx, "required-actions-history-toggle".into());
    assert!(row_bounds(vcx, format!("required-actions-history-row-{}", m4::R_AUTH)).is_some());

    // Resolve with a note.
    click(vcx, format!("required-actions-reply-{}", m4::R_UI));
    assert!(vcx.debug_bounds("required-actions-note").is_some());
    list.update(vcx, |list, cx| list.set_note("Picked palette B", cx));
    list.update(vcx, |list, cx| list.resolve(m4::R_UI.into(), Some("Picked palette B".into()), cx));
    vcx.run_until_parked();
    let recorded = calls.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["op"], "resolveUserActionRequest");
    assert_eq!(recorded[0]["userActionRequestId"], m4::R_UI);
    assert_eq!(recorded[0]["note"], "Picked palette B");
    assert!(
        recorded[0]["operationId"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    list.read_with(vcx, |list, _| assert!(list.resolving.is_none()));

    // Resolve without a note omits it.
    list.update(vcx, |list, cx| list.resolve(m4::R_API.into(), None, cx));
    vcx.run_until_parked();
    assert!(calls.lock().unwrap()[1].get("note").is_none());

    // Open on an available Chat closes the surface and opens the Chat.
    select_chat(&overview, vcx, CHAT_UI);
    click(vcx, format!("required-actions-open-{}", m4::R_UI));
    overview.read_with(vcx, |o, _| {
        assert!(o.required_actions_panel.is_none());
        assert!(o.chat_panel_open);
    });
}

/// A failed resolve keeps the row and reuses the operation id on retry.
#[gpui::test]
fn failed_resolve_retries_with_the_same_operation_id(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let fail = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let flag = fail.clone();
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), m4::snapshot("s1"), move |_| {
        if flag.swap(false, std::sync::atomic::Ordering::SeqCst) {
            Err(mast_rpc::RpcError::Failed(
                "work-outline/invalid: try again".into(),
            ))
        } else {
            Ok(serde_json::json!({}))
        }
    });
    let list = open_global(&overview, vcx);
    list.update(vcx, |list, cx| {
        list.resolve(m4::R_UI.into(), Some("ok".into()), cx)
    });
    vcx.run_until_parked();
    list.read_with(vcx, |list, _| {
        assert_eq!(list.error.as_deref(), Some("try again"))
    });
    list.update(vcx, |list, cx| {
        list.resolve(m4::R_UI.into(), Some("ok".into()), cx)
    });
    vcx.run_until_parked();
    let recorded = calls.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0]["operationId"], recorded[1]["operationId"]);
}

/// Space-level views: item details list the item's subtree, the Space-root
/// details list the whole Space; Open from details goes to the Chat.
#[gpui::test]
fn space_level_required_actions_in_details(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (overview, _calls, vcx) = m4_overview(cx, dir.path(), m4::snapshot("s1"), reply_ok);
    let details = open_details(&overview, vcx, API);
    assert!(vcx.debug_bounds("work-item-required-actions").is_some());
    let rows = details.read_with(vcx, |d, cx| d.required_actions_list().read(cx).rows());
    let open: Vec<_> = rows.open.iter().map(|r| r.request_id.as_str()).collect();
    assert_eq!(open, [m4::R_API]);
    assert_eq!(rows.resolved.len(), 1, "Auth endpoints sits under API");
    // Open by default while something is open.
    assert!(row_bounds(vcx, format!("required-actions-row-{}", m4::R_API)).is_some());

    // A leaf without requests: the section stays collapsed with a zero count.
    let details = open_details(&overview, vcx, HOUSEKEEPING);
    assert!(details.read_with(vcx, |d, cx| {
        d.required_actions_list().read(cx).rows().open.is_empty()
    }));
    assert!(vcx.debug_bounds("required-actions-list").is_none());

    // Space root: every request of the Space.
    let details = open_details(
        &overview,
        vcx,
        crate::work_outline::details_panel::SPACE_ROOT_ITEM_ID,
    );
    let rows = details.read_with(vcx, |d, cx| d.required_actions_list().read(cx).rows());
    assert_eq!(rows.open.len(), 2);
    select_chat(&overview, vcx, CHAT_UI);
    click(vcx, format!("required-actions-open-{}", m4::R_UI));
    overview.read_with(vcx, |o, _| {
        assert!(o.work_item_details.is_none());
        assert!(o.chat_panel_open);
    });
}

fn completion_reply(params: &serde_json::Value) -> Result<serde_json::Value, mast_rpc::RpcError> {
    // The host refuses to complete Housekeeping: a request arrived after the
    // click (the local snapshot still shows none).
    if params["op"] == "updateWorkItem"
        && params["workItemId"] == HOUSEKEEPING
        && params["changes"].get("resolveOpenRequests").is_none()
    {
        return Err(mast_rpc::RpcError::Failed(
            mast_proto::WorkOutlineError::open_user_action_requests(2).to_wire_message(),
        ));
    }
    Ok(serde_json::json!({}))
}

#[gpui::test]
fn waiting_control_sends_a_deadline(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), m4::snapshot("s1"), completion_reply);
    let _details = open_details_expanded(&overview, vcx, UI);
    draw(vcx);
    assert!(row_bounds(vcx, "work-item-waiting-control".into()).is_some());
    click(vcx, "waiting-tomorrow".into());
    vcx.run_until_parked();
    let recorded = calls.lock().unwrap();
    assert!(recorded.iter().any(|call| call["changes"]["waitingUntil"].is_i64()));
}

/// Completing an item with open requests asks first, then sends
/// `resolveOpenRequests`; without requests it completes directly; a host
/// refusal (`openUserActionRequests`) asks with the host's count.
#[gpui::test]
fn completing_with_open_requests_confirms_and_resolves(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), m4::snapshot("s1"), completion_reply);
    let details = open_details(&overview, vcx, UI);
    details.update(vcx, |d, cx| d.set_status(WorkItemStatus::Completed, cx));
    let request = details
        .update(vcx, |d, _| d.captured_confirm.take())
        .expect("completion asks");
    assert!(request.body.contains("1 open user action request"));
    assert_eq!(request.confirm_label.as_ref(), "Complete and resolve");
    vcx.update(|window, cx| (request.on_decision)(false, window, cx));
    vcx.run_until_parked();
    assert!(calls.lock().unwrap().is_empty(), "Cancel writes nothing");

    details.update(vcx, |d, cx| d.set_status(WorkItemStatus::Completed, cx));
    let request = details
        .update(vcx, |d, _| d.captured_confirm.take())
        .unwrap();
    vcx.update(|window, cx| (request.on_decision)(true, window, cx));
    vcx.run_until_parked();
    let recorded = calls.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["op"], "updateWorkItem");
    assert_eq!(recorded[0]["changes"]["status"], "completed");
    assert_eq!(recorded[0]["changes"]["resolveOpenRequests"], true);

    // Other statuses are never gated.
    details.update(vcx, |d, cx| d.set_status(WorkItemStatus::Pending, cx));
    vcx.run_until_parked();
    assert!(details.read_with(vcx, |d, _| d.captured_confirm.is_none()));
    assert!(
        calls.lock().unwrap()[1]["changes"]
            .get("resolveOpenRequests")
            .is_none()
    );

    // No local requests: completes directly; the host refusal then asks.
    calls.lock().unwrap().clear();
    let details = open_details(&overview, vcx, HOUSEKEEPING);
    details.update(vcx, |d, cx| d.set_status(WorkItemStatus::Completed, cx));
    vcx.run_until_parked();
    assert_eq!(calls.lock().unwrap().len(), 1);
    let request = details
        .update(vcx, |d, _| d.captured_confirm.take())
        .expect("host refusal asks");
    assert!(request.body.contains("2 open user action requests"));
    vcx.update(|window, cx| (request.on_decision)(true, window, cx));
    vcx.run_until_parked();
    let recorded = calls.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[1]["changes"]["resolveOpenRequests"], true);
}

/// Outline rows show the descendant totals and drop the attention total
/// (revealing the base status) once the last request resolves.
#[gpui::test]
fn rollup_totals_render_and_clear_when_the_last_request_resolves(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (overview, _calls, vcx) = m4_overview(cx, dir.path(), m4::snapshot("s1"), reply_ok);
    let totals = |key: String| format!("outline-totals-{key}");
    assert!(row_bounds(vcx, totals(row_key::item("s1", LAUNCH))).is_some());
    assert!(
        row_bounds(vcx, totals(row_key::item("s1", UI))).is_some(),
        "blocked leaf"
    );
    assert!(row_bounds(vcx, totals(row_key::item("s1", HOUSEKEEPING))).is_none());
    let model_totals = overview.read_with(vcx, |o, cx| {
        let row = o
            .outline
            .read(cx)
            .model()
            .row(&row_key::item("s1", LAUNCH))
            .unwrap()
            .item()
            .cloned()
            .unwrap();
        crate::work_outline::required_actions::status_totals(&row.rollup).map(|t| t.label())
    });
    assert_eq!(
        model_totals.as_deref(),
        Some("3 active \u{b7} 1 user action required")
    );

    // The last request on UI resolves: effective status falls back to Active.
    let mut resolved = m4::snapshot("s1");
    for request in &mut resolved.user_action_requests {
        if request.work_item_id == UI {
            m4::resolve(request, m4::NOW + 20, None);
        }
    }
    for item in &mut resolved.items {
        if item.id == UI {
            item.effective_status = WorkItemEffectiveStatus::Active;
            item.rollup.unresolved_user_action_count = 0;
            item.rollup.user_action_required_count = 0;
        }
        if item.id == LAUNCH {
            item.rollup.user_action_required_count = 0;
        }
    }
    overview.update(vcx, |o, cx| {
        o.set_outline_loads(fixture_loads(Some(resolved)), cx)
    });
    draw(vcx);
    assert!(row_bounds(vcx, totals(row_key::item("s1", UI))).is_none());
    let ui = overview.read_with(vcx, |o, cx| {
        o.outline
            .read(cx)
            .model()
            .row(&row_key::item("s1", UI))
            .unwrap()
            .item()
            .cloned()
            .unwrap()
    });
    assert_eq!(ui.effective_status, WorkItemEffectiveStatus::Active);
    assert!(!ui.needs_user_action());
}

#[gpui::test]
fn needs_you_shows_pending_instruction_proposals_and_opens_review(cx: &mut gpui::TestAppContext) {
    use mast_proto::InstructionProposalStatus;

    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = m4::snapshot("s1");
    snapshot.user_action_requests.clear();
    let (overview, _, vcx) = m4_overview(cx, dir.path(), snapshot.clone(), proposal_reply);

    let space_label =
        overview.read_with(vcx, |o, cx| o.required_action_spaces(cx)[0].label.clone());
    click(vcx, "outline-required-actions-Needs You (2)".into());
    for proposal_id in [m4::P_ROOT, m4::P_UI] {
        assert!(row_bounds(vcx, format!("required-actions-proposal-{proposal_id}")).is_some());
    }
    assert!(vcx.debug_bounds("required-actions-empty").is_none());
    assert!(vcx.debug_bounds("required-actions-count-2").is_some());
    assert!(row_bounds(vcx, format!("required-actions-proposal-{}", m4::P_API)).is_none());
    assert!(
        row_bounds(
            vcx,
            format!(
                "required-actions-proposal-target-{}-{space_label} · UI",
                m4::P_UI
            ),
        )
        .is_some()
    );

    click(
        vcx,
        format!("required-actions-proposal-review-{}", m4::P_ROOT),
    );
    let details = overview.read_with(vcx, |o, _| o.work_item_details.clone().unwrap());
    details.read_with(vcx, |d, cx| {
        assert_eq!(
            d.item_id,
            crate::work_outline::details_panel::SPACE_ROOT_ITEM_ID
        );
        assert!(d.section_is_open("proposals", cx));
    });
    assert!(row_bounds(vcx, format!("work-item-proposal-{}", m4::P_ROOT)).is_some());

    open_global(&overview, vcx);
    click(
        vcx,
        format!("required-actions-proposal-review-{}", m4::P_UI),
    );
    let details = overview.read_with(vcx, |o, _| o.work_item_details.clone().unwrap());
    details.read_with(vcx, |d, cx| {
        assert_eq!(d.item_id, UI);
        assert!(d.section_is_open("proposals", cx));
    });
    assert!(row_bounds(vcx, format!("work-item-proposal-{}", m4::P_UI)).is_some());

    // The next outline snapshot contains both reviewed outcomes.
    for proposal in &mut snapshot.instruction_proposals {
        if proposal.id == m4::P_ROOT {
            proposal.status = InstructionProposalStatus::Rejected;
        } else if proposal.id == m4::P_UI {
            proposal.status = InstructionProposalStatus::Approved;
        }
    }
    overview.update(vcx, |o, cx| {
        o.set_outline_loads(fixture_loads(Some(snapshot)), cx)
    });
    open_global(&overview, vcx);
    for proposal_id in [m4::P_ROOT, m4::P_UI] {
        assert!(row_bounds(vcx, format!("required-actions-proposal-{proposal_id}")).is_none());
    }
    assert!(vcx.debug_bounds("required-actions-empty").is_some());
    assert!(vcx.debug_bounds("required-actions-count-2").is_none());
    assert!(
        vcx.debug_bounds("outline-required-actions-Needs You")
            .is_some()
    );
    assert!(
        vcx.debug_bounds("outline-required-actions-Needs You (2)")
            .is_none()
    );
}

#[gpui::test]
fn needs_you_pill_and_header_count_the_same_visible_actions(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = m4::snapshot("s1");
    snapshot
        .user_action_requests
        .retain(|request| [m4::R_UI, m4::R_UI_DUP].contains(&request.id.as_str()));
    snapshot.user_action_requests[0].priority = Some(mast_proto::UserActionPriority::Fyi);
    snapshot
        .instruction_proposals
        .retain(|proposal| proposal.id == m4::P_ROOT);
    let (overview, _, vcx) = m4_overview(cx, dir.path(), snapshot, proposal_reply);
    let state = overview.read_with(vcx, |o, _| o.state.clone());
    state.update(vcx, |state, cx| {
        state.sessions = vec![mast_proto::Session {
            chat_id: CHAT_UI.into(),
            device_id: "d".into(),
            status: mast_proto::SessionStatus::AwaitingInput,
            started_at: None,
            updated_at: chrono::Utc::now(),
            last_completed_turn: None,
            last_turn_tool_failures: None,
            todo_progress: None, job_wait: None,
            awaiting_input: Some(mast_proto::AwaitingInput {
                request_id: "native-approval".into(),
                questions: vec![mast_proto::UserInputQuestion {
                    id: "question".into(),
                    header: "Approve command".into(),
                    question: "Allow this command?".into(),
                    options: vec!["Yes".into(), "No".into()],
                    multi_select: false,
                    allow_custom: false,
                    approval_scope: Some(mast_proto::ApprovalScope::Visible),
                    command_approval: None,
                    permission: None,
                }],
            }),
        }];
        cx.notify();
    });
    draw(vcx);

    // The entry counts what waits on David (native input, proposal) and shows the
    // FYI request apart; the two add up to the header's count.
    assert!(vcx.debug_bounds("outline-required-actions-fyi").is_some(), "+1 FYI beside the entry");
    click(vcx, "outline-required-actions-Needs You (2)".into());
    assert!(vcx.debug_bounds("required-actions-count-3").is_some());
    for heading in ["Awaiting input", "FYI", "Proposed instructions"] {
        assert!(
            row_bounds(vcx, format!("required-actions-group-count-{heading}-1")).is_some(),
            "{heading} should count one card"
        );
    }
    let id = mast_proto::derive_id("native-approval", "question");
    assert!(row_bounds(vcx, format!("approval-card-{id}")).is_some());
    let fyi = row_bounds(vcx, format!("required-actions-row-{}", m4::R_UI)).unwrap();
    assert!(row_bounds(vcx, format!("required-actions-row-{}", m4::R_UI_DUP)).is_none());
    let heading = vcx
        .debug_bounds("required-actions-group-Proposed instructions")
        .unwrap();
    let proposal = row_bounds(vcx, format!("required-actions-proposal-{}", m4::P_ROOT)).unwrap();
    assert!(fyi.top() < heading.top() && heading.top() < proposal.top());

    let list = overview.read_with(vcx, |o, _| o.required_actions_panel().unwrap());
    list.update(vcx, |list, cx| list.select_request(m4::R_UI.into(), cx));
    draw(vcx);
    assert!(vcx.debug_bounds("required-actions-count-3").is_some());
    assert!(
        vcx.debug_bounds("required-actions-group-count-Selected request-1")
            .is_some()
    );
    assert!(vcx.debug_bounds("required-actions-group-FYI").is_none());
}

#[gpui::test]
fn needs_you_routes_template_and_missing_instruction_proposals(cx: &mut gpui::TestAppContext) {
    use crate::work_outline::details_panel::SPACE_ROOT_ITEM_ID;
    use mast_proto::work_outline_user_actions::ProposalTargetScope;

    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = m4::snapshot("s1");
    snapshot.user_action_requests.clear();
    let mut template = m4::proposal("template", "s1", Some(UI), CHAT_UI, "Template rule");
    template.target.scope = ProposalTargetScope::ChildTemplate;
    template.target.container_work_item_id = Some(LAUNCH.into());
    let missing = m4::proposal("missing", "s1", Some("gone"), CHAT_UI, "Missing item rule");
    snapshot.instruction_proposals = vec![template, missing];
    let (overview, _, vcx) = m4_overview(cx, dir.path(), snapshot, proposal_reply);
    let space_label =
        overview.read_with(vcx, |o, cx| o.required_action_spaces(cx)[0].label.clone());

    for (proposal, label, expected_item) in [
        ("template", "Launch v2", LAUNCH),
        ("missing", "Unknown item", SPACE_ROOT_ITEM_ID),
    ] {
        open_global(&overview, vcx);
        assert!(
            row_bounds(
                vcx,
                format!("required-actions-proposal-target-{proposal}-{space_label} · {label}"),
            )
            .is_some()
        );
        click(vcx, format!("required-actions-proposal-review-{proposal}"));
        let details = overview.read_with(vcx, |o, _| o.work_item_details.clone().unwrap());
        details.read_with(vcx, |d, cx| {
            assert_eq!(d.item_id, expected_item);
            assert!(d.section_is_open("proposals", cx));
        });
    }
}

fn proposals_snapshot() -> WorkOutlineSnapshot {
    let mut snapshot = m4::snapshot("s1");
    // Open rows show their detail, which would push the proposals out of the test window.
    snapshot.user_action_requests.iter_mut().for_each(|request| request.info = None);
    snapshot.instruction_proposals.push(m4::proposal(
        "prop-house",
        "s1",
        Some(HOUSEKEEPING),
        CHAT_API,
        "Sweep stale branches weekly.",
    ));
    snapshot
}

fn proposal_reply(params: &serde_json::Value) -> Result<serde_json::Value, mast_rpc::RpcError> {
    Ok(match params["op"].as_str() {
        Some("approveWorkItemInstructionProposal") => serde_json::json!({"instructionId": "i-p"}),
        _ => serde_json::json!({}),
    })
}

/// The nonmodal indicator opens the review; Approve sends the edited text,
/// through the drift confirmation when assigned Chats are affected.
#[gpui::test]
fn proposals_approve_with_edits_and_drift_confirmation(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), proposals_snapshot(), proposal_reply);
    // Compact indicators on the item and Space rows; nothing opens by itself.
    assert!(
        row_bounds(
            vcx,
            format!("outline-proposals-{}", row_key::item("s1", UI))
        )
        .is_some()
    );
    assert!(row_bounds(vcx, format!("outline-proposals-{}", row_key::space("s1"))).is_some());
    assert!(overview.read_with(vcx, |o, _| o.work_item_details.is_none()));
    click(
        vcx,
        format!("outline-proposals-{}", row_key::item("s1", UI)),
    );
    let details = overview.read_with(vcx, |o, _| o.work_item_details.clone().unwrap());
    details.read_with(vcx, |d, cx| {
        assert_eq!(d.item_id, UI);
        assert!(d.section_is_open("proposals", cx));
    });
    assert!(row_bounds(vcx, format!("work-item-proposal-{}", m4::P_UI)).is_some());

    // Review: editable text, target, reach.
    click(vcx, format!("work-item-proposal-review-{}", m4::P_UI));
    assert!(vcx.debug_bounds("work-item-proposal-target").is_some());
    details.update(vcx, |d, cx| {
        d.set_proposal_text("Use the design tokens.", cx)
    });
    // An edited review counts as an unsaved draft.
    assert!(details.read_with(vcx, |d, cx| d.has_unsaved_draft(cx)));
    click(vcx, "work-item-proposal-approve".into());
    let request = details
        .update(vcx, |d, _| d.captured_drift.take())
        .expect("chat-ui is assigned to UI: drift confirmation");
    assert_eq!(request.impact.chat_ids, [CHAT_UI.to_string()]);
    vcx.update(|window, cx| (request.on_decision)(false, window, cx));
    vcx.run_until_parked();
    assert!(calls.lock().unwrap().is_empty());
    details.update(vcx, |d, cx| d.approve_proposal(cx));
    let request = details.update(vcx, |d, _| d.captured_drift.take()).unwrap();
    vcx.update(|window, cx| (request.on_decision)(true, window, cx));
    vcx.run_until_parked();
    let recorded = calls.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["op"], "approveWorkItemInstructionProposal");
    assert_eq!(recorded[0]["proposalId"], m4::P_UI);
    assert_eq!(recorded[0]["approvedText"], "Use the design tokens.");
    details.read_with(vcx, |d, _| assert!(d.proposal_review.is_none()));

    // No assigned Chat below Housekeeping: approves without asking.
    calls.lock().unwrap().clear();
    overview.update(vcx, |o, cx| {
        o.open_proposals("s1".into(), HOUSEKEEPING.into(), cx)
    });
    vcx.run_until_parked();
    draw(vcx);
    let details = overview.read_with(vcx, |o, _| o.work_item_details.clone().unwrap());
    vcx.update(|window, cx| {
        details.update(cx, |d, cx| {
            d.begin_proposal_review("prop-house".into(), window, cx)
        })
    });
    details.update(vcx, |d, cx| d.approve_proposal(cx));
    vcx.run_until_parked();
    assert!(details.read_with(vcx, |d, _| d.captured_drift.is_none()));
    let recorded = calls.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["approvedText"], "Sweep stale branches weekly.");
}

/// Reject takes an optional reason; reviewed outcomes stay in a collapsed
/// history.
#[gpui::test]
fn proposals_reject_with_reason_and_show_history(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), proposals_snapshot(), proposal_reply);
    overview.update(vcx, |o, cx| {
        o.open_proposals(
            "s1".into(),
            crate::work_outline::details_panel::SPACE_ROOT_ITEM_ID.into(),
            cx,
        )
    });
    vcx.run_until_parked();
    draw(vcx);
    let details = overview.read_with(vcx, |o, _| o.work_item_details.clone().unwrap());
    click(vcx, format!("work-item-proposal-review-{}", m4::P_ROOT));
    click(vcx, "work-item-proposal-reject".into());
    assert!(vcx.debug_bounds("work-item-proposal-reason").is_some());
    assert!(
        calls.lock().unwrap().is_empty(),
        "the first click only asks for a reason"
    );
    details.update(vcx, |d, cx| d.set_reject_reason("Linters run in CI", cx));
    click(vcx, "work-item-proposal-reject".into());
    let recorded = calls.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["op"], "rejectWorkItemInstructionProposal");
    assert_eq!(recorded[0]["proposalId"], m4::P_ROOT);
    assert_eq!(recorded[0]["reason"], "Linters run in CI");

    // API carries a rejected proposal: listed in the collapsed history.
    overview.update(vcx, |o, cx| o.open_proposals("s1".into(), API.into(), cx));
    vcx.run_until_parked();
    draw(vcx);
    assert!(row_bounds(vcx, format!("work-item-proposal-history-{}", m4::P_API)).is_none());
    click(vcx, "work-item-proposals-history-toggle".into());
    assert!(row_bounds(vcx, format!("work-item-proposal-history-{}", m4::P_API)).is_some());
}

/// Agent-created items name the Chat that created them.
#[gpui::test]
fn agent_created_items_show_their_chat(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = m4::snapshot("s1");
    for item in &mut snapshot.items {
        if item.id == UI {
            item.created_by = Some(m4::agent(CHAT_UI));
        }
    }
    let (overview, _calls, vcx) = m4_overview(cx, dir.path(), snapshot, reply_ok);
    open_details(&overview, vcx, API);
    assert!(
        vcx.debug_bounds("work-item-created-by").is_none(),
        "user-created"
    );
    open_details(&overview, vcx, UI);
    assert!(vcx.debug_bounds("work-item-created-by").is_some());
    select_chat(&overview, vcx, CHAT_UI);
    click(vcx, "work-item-created-by-chat".into());
    overview.read_with(vcx, |o, _| {
        assert!(o.work_item_details.is_none());
        assert!(o.chat_panel_open);
    });
}

// --------------------------------------------------------------------------
// Reply & resolve
// --------------------------------------------------------------------------

fn is_reply_send(params: &serde_json::Value) -> bool {
    params.get("prompt").is_some() || params.get("holdForTurnEnd").is_some()
}

fn is_resolve(params: &serde_json::Value) -> bool {
    params["op"] == "resolveUserActionRequest"
}

fn sends(calls: &OutlineCalls) -> Vec<serde_json::Value> {
    calls
        .lock()
        .unwrap()
        .iter()
        .filter(|p| is_reply_send(p))
        .cloned()
        .collect()
}

fn resolves(calls: &OutlineCalls) -> Vec<serde_json::Value> {
    calls
        .lock()
        .unwrap()
        .iter()
        .filter(|p| is_resolve(p))
        .cloned()
        .collect()
}

fn turn_reply(state: &str, detail: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "chatId": CHAT_UI,
        "messageId": "m-reply",
        "commandId": "c-reply",
        "state": state,
        "detail": detail,
    })
}

/// The host accepts the reply Turn and the resolve.
fn reply_started(params: &serde_json::Value) -> Result<serde_json::Value, mast_rpc::RpcError> {
    if params.get("prompt").is_some() {
        Ok(turn_reply("started", None))
    } else if params.get("holdForTurnEnd").is_some() {
        Ok(serde_json::json!({"id": "q-reply"}))
    } else {
        reply_ok(params)
    }
}

const PALETTE_REPLY: &str = "Re: \"Approve the color palette\": Answered in Mast by you (request req-ui): Picked palette B";

/// Reply & resolve: the row's primary action opens the note; Reply stays
/// disabled until a note is typed; Enter sends exactly one message with the
/// formatted text to the origin Chat, then resolves with the same note under
/// its own derived operation id; the answered row offers Open chat.
#[gpui::test]
fn reply_and_resolve_sends_one_message_then_resolves(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), m4::snapshot("s1"), reply_started);
    let list = open_global(&overview, vcx);
    click(vcx, format!("required-actions-reply-{}", m4::R_UI));
    assert!(vcx.debug_bounds("required-actions-note").is_some());

    // Empty note: Reply & resolve is disabled (click and direct call alike).
    click(vcx, "required-actions-reply-submit".into());
    list.update(vcx, |list, cx| list.submit_reply(cx));
    vcx.run_until_parked();
    assert!(calls.lock().unwrap().is_empty());

    // Type the note and press Enter.
    let input = list.read_with(vcx, |list, _| list.note_input());
    let focus = input.read_with(vcx, gpui::Focusable::focus_handle);
    vcx.update(|window, cx| {
        crate::composer::init(cx, crate::settings::ComposerSendBehavior::default());
        window.activate_window();
        window.focus(&focus, cx);
    });
    draw(vcx);
    vcx.simulate_input("Picked palette B");
    draw(vcx);
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    draw(vcx);

    let recorded = calls.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2, "one send, one resolve: {recorded:?}");
    let send = &recorded[0];
    assert_eq!(send["chatId"], CHAT_UI);
    assert_eq!(send["prompt"]["text"], PALETTE_REPLY);
    let reply_op = send["operationId"].as_str().unwrap().to_owned();
    let resolve = &recorded[1];
    assert!(is_resolve(resolve));
    assert_eq!(resolve["userActionRequestId"], m4::R_UI);
    assert_eq!(resolve["note"], "Picked palette B");
    assert_eq!(
        resolve["operationId"],
        mast_proto::work_outline::derive_id(
            &reply_op,
            crate::work_outline::required_actions::REPLY_RESOLVE_ROLE
        )
        .as_str()
    );
    list.read_with(vcx, |list, _| {
        assert!(list.resolving.is_none());
        assert!(list.replies.is_empty());
        assert!(list.error.is_none());
    });
    assert!(
        vcx.debug_bounds("required-actions-replied-open-chat")
            .is_some()
    );

    // The host confirms the resolve: the history row links the Chat.
    let mut resolved = m4::snapshot("s1");
    for request in &mut resolved.user_action_requests {
        if request.work_item_id == UI {
            m4::resolve(request, m4::NOW + 20, Some("Picked palette B"));
        }
    }
    overview.update(vcx, |o, cx| {
        o.set_outline_loads(fixture_loads(Some(resolved)), cx)
    });
    draw(vcx);
    click(vcx, "required-actions-history-toggle".into());
    assert!(
        row_bounds(
            vcx,
            format!("required-actions-history-open-chat-{}", m4::R_UI)
        )
        .is_some()
    );
    select_chat(&overview, vcx, CHAT_UI);
    click(
        vcx,
        format!("required-actions-history-open-chat-{}", m4::R_UI),
    );
    overview.read_with(vcx, |o, _| assert!(o.chat_panel_open));
}

/// An answer an agent carried from the user's own chat message shows as the
/// user's in the history, with a link to the chat it was typed in.
#[gpui::test]
fn a_carried_user_answer_shows_its_source_chat(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = m4::snapshot("s1");
    for request in &mut snapshot.user_action_requests {
        if request.id == m4::R_AUTH {
            m4::resolve_with_answer(
                request,
                m4::NOW + 10,
                CHAT_UI,
                "msg-7",
                "make linear tickets",
            );
        }
    }
    let (overview, _calls, vcx) = m4_overview(cx, dir.path(), snapshot, reply_ok);
    let list = open_global(&overview, vcx);
    let selector = format!("required-actions-history-answer-source-{}", m4::R_AUTH);
    assert!(
        row_bounds(vcx, selector.clone()).is_none(),
        "history starts collapsed"
    );
    click(vcx, "required-actions-history-toggle".into());
    let rows = list.read_with(vcx, |list, _| list.rows());
    let resolution = rows.resolved[0].resolution.as_ref().unwrap();
    assert_eq!(resolution.by, "you");
    assert!(row_bounds(vcx, selector.clone()).is_some());
    select_chat(&overview, vcx, CHAT_UI);
    click(vcx, selector);
    overview.read_with(vcx, |o, _| assert!(o.chat_panel_open));
}

/// A refused send never resolves: a capability error (the host can't
/// deliver the Chat's instructions) and a rejected Turn (a context reset
/// waiting on confirmation) show their message; a retry of the same note
/// reuses the reply's operation id.
#[gpui::test]
fn reply_send_rejections_keep_the_request_open(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let attempt = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = attempt.clone();
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), m4::snapshot("s1"), move |params| {
        if params.get("prompt").is_none() {
            return reply_ok(params);
        }
        match counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 => Err(mast_rpc::RpcError::Failed(
                mast_proto::WorkOutlineError::new(
                    mast_proto::WorkOutlineErrorCode::Capability,
                    "Update Mast on the Chat's device to deliver Work Outline instructions",
                )
                .to_wire_message(),
            )),
            _ => Ok(turn_reply(
                "rejected",
                Some("Codex needs a fresh session for the new instructions"),
            )),
        }
    });
    let list = open_global(&overview, vcx);
    let reply = |list: &Entity<crate::work_outline::required_actions_view::RequiredActionsList>,
                 vcx: &mut gpui::VisualTestContext| {
        list.update(vcx, |list, cx| {
            list.reply_and_resolve(m4::R_UI.into(), "Yes".into(), cx)
        });
        vcx.run_until_parked();
        draw(vcx);
    };

    reply(&list, vcx);
    let error = list.read_with(vcx, |list, _| list.error.clone()).unwrap();
    assert!(
        error.contains("deliver Work Outline instructions"),
        "{error}"
    );
    assert!(vcx.debug_bounds("required-actions-error").is_some());
    assert!(resolves(&calls).is_empty(), "capability error: no resolve");

    reply(&list, vcx);
    let error = list.read_with(vcx, |list, _| list.error.clone()).unwrap();
    assert!(error.contains("fresh session"), "{error}");
    assert!(
        vcx.debug_bounds("required-actions-error-open-chat")
            .is_some(),
        "the Chat holds the reset confirmation"
    );
    assert!(resolves(&calls).is_empty(), "rejected Turn: no resolve");
    let sent = sends(&calls);
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["operationId"], sent[1]["operationId"]);
    list.read_with(vcx, |list, _| {
        assert!(
            list.replies
                .get(m4::R_UI)
                .is_some_and(|intent| !intent.sent)
        )
    });
}

/// Sent but not resolved: the retry only resolves (no second message), with
/// the same derived resolve operation id.
#[gpui::test]
fn reply_retry_after_a_failed_resolve_only_resolves(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let fail = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let flag = fail.clone();
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), m4::snapshot("s1"), move |params| {
        if is_resolve(params) && flag.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err(mast_rpc::RpcError::Failed(
                "work-outline/invalid: try again".into(),
            ));
        }
        reply_started(params)
    });
    let list = open_global(&overview, vcx);
    for _ in 0..2 {
        list.update(vcx, |list, cx| {
            list.reply_and_resolve(m4::R_UI.into(), "Picked palette B".into(), cx)
        });
        vcx.run_until_parked();
    }
    let sent = sends(&calls);
    assert_eq!(sent.len(), 1, "the retry never sends twice");
    assert_eq!(sent[0]["prompt"]["text"], PALETTE_REPLY);
    let resolved = resolves(&calls);
    assert_eq!(resolved.len(), 2);
    assert_eq!(resolved[0]["operationId"], resolved[1]["operationId"]);
    assert_eq!(resolved[1]["note"], "Picked palette B");
    list.read_with(vcx, |list, _| {
        assert!(list.error.is_none());
        assert!(list.replies.is_empty());
    });
}

/// A busy origin Chat gets the reply as a queued row held for the turn end
/// (the composer's queue send), then the request resolves.
#[gpui::test]
fn reply_to_a_busy_chat_queues_then_resolves(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), m4::snapshot("s1"), reply_started);
    let state = overview.read_with(vcx, |o, _| o.state.clone());
    state.update(vcx, |state, _| {
        state.begin_pending_send(CHAT_UI, "m-busy", chrono::Utc::now())
    });
    let list = open_global(&overview, vcx);
    list.update(vcx, |list, cx| {
        list.reply_and_resolve(m4::R_UI.into(), "Picked palette B".into(), cx)
    });
    vcx.run_until_parked();
    let recorded = calls.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2, "{recorded:?}");
    assert_eq!(recorded[0]["chatId"], CHAT_UI);
    assert_eq!(recorded[0]["text"], PALETTE_REPLY);
    assert_eq!(recorded[0]["holdForTurnEnd"], true);
    assert!(is_resolve(&recorded[1]));
}

/// An unavailable origin Chat offers only Resolve: Reply & resolve is
/// disabled (its row button opens nothing) and Enter resolves with the note.
#[gpui::test]
fn unavailable_chat_disables_reply_and_resolve_still_works(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), m4::snapshot("s1"), reply_started);
    let list = open_global(&overview, vcx);
    click(vcx, format!("required-actions-reply-{}", m4::R_API));
    list.read_with(vcx, |list, _| assert!(list.resolving.is_none()));

    vcx.update(|window, cx| {
        list.update(cx, |list, cx| {
            list.begin_resolve(m4::R_API.into(), window, cx)
        })
    });
    list.update(vcx, |list, cx| list.set_note("Went with OAuth", cx));
    draw(vcx);
    click(vcx, "required-actions-reply-submit".into());
    list.update(vcx, |list, cx| {
        list.reply_and_resolve(m4::R_API.into(), "Went with OAuth".into(), cx)
    });
    vcx.run_until_parked();
    assert!(calls.lock().unwrap().is_empty(), "no reply can be sent");

    // Enter falls back to Resolve.
    list.update(vcx, |list, cx| list.submit_note(cx));
    vcx.run_until_parked();
    let recorded = calls.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert!(is_resolve(&recorded[0]));
    assert_eq!(recorded[0]["userActionRequestId"], m4::R_API);
    assert_eq!(recorded[0]["note"], "Went with OAuth");
}

/// Work Item Details embeds the same list: Reply & resolve works there and
/// the section stays open (with Open chat) after its last request resolved.
#[gpui::test]
fn details_required_actions_offer_reply_and_resolve(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), m4::snapshot("s1"), reply_started);
    let details = open_details(&overview, vcx, UI);
    click(vcx, format!("required-actions-reply-{}", m4::R_UI));
    let list = details.read_with(vcx, |d, _| d.required_actions_list());
    list.update(vcx, |list, cx| list.set_note("Picked palette B", cx));
    draw(vcx);
    click(vcx, "required-actions-reply-submit".into());
    assert_eq!(sends(&calls).len(), 1);
    assert_eq!(resolves(&calls).len(), 1);
    let mut resolved = m4::snapshot("s1");
    for request in &mut resolved.user_action_requests {
        if request.work_item_id == UI {
            m4::resolve(request, m4::NOW + 20, Some("Picked palette B"));
        }
    }
    overview.update(vcx, |o, cx| {
        o.set_outline_loads(fixture_loads(Some(resolved)), cx)
    });
    draw(vcx);
    assert!(
        vcx.debug_bounds("required-actions-replied-open-chat")
            .is_some()
    );
}

const INSTRUCTION_UI: &str = "ins-ui";

/// A snapshot where `UI` carries one instruction and the given proposals
/// target it (`(id, action, proposed text, base text)`).
fn modification_snapshot(
    instruction_text: &str,
    proposals: &[(&str, &str, &str, &str)],
) -> WorkOutlineSnapshot {
    let mut snapshot = m4::snapshot("s1");
    snapshot.instructions.push(
        serde_json::from_value(serde_json::json!({
            "id": INSTRUCTION_UI,
            "spaceId": "s1",
            "workItemId": UI,
            "text": instruction_text,
            "orderKey": "a0",
        }))
        .unwrap(),
    );
    for (id, action, text, base) in proposals {
        let mut proposal = m4::proposal(id, "s1", Some(UI), CHAT_API, text);
        proposal.action = serde_json::from_value(serde_json::json!(action)).unwrap();
        proposal.instruction_id = Some(INSTRUCTION_UI.into());
        proposal.base_text = Some((*base).into());
        proposal.rationale = Some("CI runs both".into());
        snapshot.instruction_proposals.push(proposal);
    }
    snapshot
}

fn open_ui_proposals(
    overview: &Entity<Overview>,
    vcx: &mut gpui::VisualTestContext,
) -> Entity<crate::work_outline::details_panel::WorkItemDetails> {
    overview.update(vcx, |o, cx| o.open_proposals("s1".into(), UI.into(), cx));
    vcx.run_until_parked();
    draw(vcx);
    overview.read_with(vcx, |o, _| o.work_item_details.clone().unwrap())
}

/// An edit shows as a diff with its rationale; Accept goes through the drift
/// confirmation and sends the proposed text without `allowStale`.
#[gpui::test]
fn edit_proposal_shows_a_diff_and_accepts(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let snapshot = modification_snapshot(
        "Run the linter.",
        &[(
            "p-edit",
            "edit",
            "Run the linter and tests.",
            "Run the linter.",
        )],
    );
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), snapshot, proposal_reply);
    let details = open_ui_proposals(&overview, vcx);
    assert!(row_bounds(vcx, "work-item-proposal-diff-p-edit".into()).is_some());
    assert!(row_bounds(vcx, "work-item-proposal-rationale-p-edit".into()).is_some());
    assert!(row_bounds(vcx, "work-item-proposal-stale-p-edit".into()).is_none());
    assert!(row_bounds(vcx, "work-item-proposal-review-p-edit".into()).is_some());
    click(vcx, "work-item-proposal-accept-p-edit".into());
    let request = details
        .update(vcx, |d, _| d.captured_drift.take())
        .expect("chat-ui is assigned to UI: drift confirmation");
    vcx.update(|window, cx| (request.on_decision)(true, window, cx));
    vcx.run_until_parked();
    let recorded = calls.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["op"], "approveWorkItemInstructionProposal");
    assert_eq!(recorded[0]["proposalId"], "p-edit");
    assert_eq!(recorded[0]["approvedText"], "Run the linter and tests.");
    assert!(recorded[0].get("allowStale").is_none());
}

#[gpui::test]
fn space_proposal_chip_opens_container_proposals(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = m4::snapshot("s1");
    snapshot.user_action_requests.iter_mut().for_each(|request| request.info = None);
    snapshot.items.iter_mut().find(|item| item.id == LAUNCH).unwrap().container_template = Some(mast_proto::ContainerTemplate {
        root: mast_proto::RuleNode { id: "root".into(), ..Default::default() }, ..Default::default()
    });
    let mut proposal = m4::proposal("space-template", "s1", Some(UI), CHAT_UI, "Rule");
    proposal.target.scope = mast_proto::work_outline_user_actions::ProposalTargetScope::ChildTemplate;
    proposal.target.container_work_item_id = Some(LAUNCH.into());
    proposal.target.rule_node_id = Some("root".into());
    snapshot.instruction_proposals = vec![proposal];
    let (overview, _, vcx) = m4_overview(cx, dir.path(), snapshot, proposal_reply);
    click(vcx, format!("outline-proposals-{}", row_key::space("s1")));
    let details = overview.read_with(vcx, |o, _| o.work_item_details.clone().unwrap());
    details.read_with(vcx, |d, cx| assert!(d.section_is_open("proposals", cx)));
    assert!(row_bounds(vcx, "work-item-proposal-space-template".into()).is_some());
    click(vcx, "template-proposal-container-space-template".into());
    let details = overview.read_with(vcx, |o, _| o.work_item_details.clone().unwrap());
    details.read_with(vcx, |d, cx| {
        assert_eq!(d.item_id, LAUNCH);
        assert!(d.section_is_open("proposals", cx));
    });
    assert!(row_bounds(vcx, "work-item-proposal-space-template".into()).is_some());
}

#[gpui::test]
fn container_template_button_shows_and_applies_proposal(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = m4::snapshot("s1");
    snapshot.user_action_requests.iter_mut().for_each(|request| request.info = None);
    snapshot.items.iter_mut().find(|item| item.id == LAUNCH).unwrap().container_template = Some(mast_proto::ContainerTemplate {
        root: mast_proto::RuleNode { id: "root".into(), ..Default::default() }, ..Default::default()
    });
    let mut proposal = m4::proposal("inline", "s1", Some(UI), CHAT_UI, "Rule");
    proposal.target.scope = mast_proto::work_outline_user_actions::ProposalTargetScope::ChildTemplate;
    proposal.target.container_work_item_id = Some(LAUNCH.into());
    proposal.target.rule_node_id = Some("root".into());
    snapshot.instruction_proposals = vec![proposal];
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), snapshot, proposal_reply);
    overview.update(vcx, |o, cx| o.open_work_item_details("s1".into(), LAUNCH.into(), cx));
    let details = overview.read_with(vcx, |o, _| o.work_item_details.clone().unwrap());
    details.update(vcx, |d, cx| d.set_all_sections_for_test(true, cx));
    vcx.run_until_parked();
    draw(vcx);
    assert!(row_bounds(vcx, "work-item-template-proposals-inline".into()).is_none());
    click(vcx, "work-item-template-proposals".into());
    assert!(row_bounds(vcx, "work-item-template-proposals-inline".into()).is_some());
    click(vcx, "template-apply-inline".into());
    vcx.run_until_parked();
    let recorded = calls.lock().unwrap().clone();
    assert_eq!(recorded[0]["proposalId"], "inline");
    assert_eq!(recorded[0]["op"], "approveWorkItemInstructionProposal");
    assert!(recorded[0].get("projectOnly").is_none());
}

#[gpui::test]
fn legacy_template_proposal_only_enables_a_resolvable_root(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = m4::snapshot("s1");
    snapshot.item(LAUNCH).unwrap();
    let container = snapshot.items.iter_mut().find(|item| item.id == LAUNCH).unwrap();
    container.container_template = Some(mast_proto::ContainerTemplate {
        root: mast_proto::RuleNode { id: "root".into(), ..Default::default() }, ..Default::default()
    });
    let mut proposal = m4::proposal("legacy", "s1", Some(UI), CHAT_UI, "Rule");
    proposal.target.scope = mast_proto::work_outline_user_actions::ProposalTargetScope::ChildTemplate;
    proposal.target.container_work_item_id = Some(LAUNCH.into());
    snapshot.instruction_proposals = vec![proposal];
    let (overview, _, vcx) = m4_overview(cx, dir.path(), snapshot.clone(), proposal_reply);
    open_ui_proposals(&overview, vcx);
    assert!(row_bounds(vcx, "template-rule-root".into()).is_some());
    assert!(row_bounds(vcx, "template-apply-legacy".into()).is_some());
    snapshot.instruction_proposals[0].target.work_item_id = Some(HOUSEKEEPING.into());
    let (overview, _, vcx) = m4_overview(cx, dir.path(), snapshot, proposal_reply);
    overview.update(vcx, |o, cx| o.open_proposals("s1".into(), LAUNCH.into(), cx));
    vcx.run_until_parked();
    draw(vcx);
    assert!(row_bounds(vcx, "template-rule-unresolved".into()).is_some());
    assert!(row_bounds(vcx, "template-apply-legacy".into()).is_none());
}

#[gpui::test]
fn template_proposal_shows_template_actions(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = modification_snapshot("Before", &[("p-template", "edit", "After", "Before")]);
    let target = &mut snapshot.instruction_proposals.last_mut().unwrap().target;
    target.scope = mast_proto::work_outline_user_actions::ProposalTargetScope::ChildTemplate;
    target.container_work_item_id = Some("container".into());
    target.rule_node_id = Some("rule".into());
    target.rule_instruction_id = Some("instruction".into());
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), snapshot, proposal_reply);
    open_ui_proposals(&overview, vcx);
    assert!(row_bounds(vcx, "child-template-proposal".into()).is_some());
    assert!(row_bounds(vcx, "work-item-proposal-diff-p-template".into()).is_some());
    assert!(row_bounds(vcx, "template-apply-p-template".into()).is_some());
    assert!(row_bounds(vcx, "project-apply-p-template".into()).is_some());
    click(vcx, "project-apply-p-template".into());
    vcx.run_until_parked();
    let recorded = calls.lock().unwrap().clone();
    assert_eq!(recorded[0]["projectOnly"], true);
}

/// An edit whose instruction changed since the base is stale: the three-way
/// view shows, and Apply anyway sends `allowStale`.
#[gpui::test]
fn stale_edit_shows_three_way_and_applies_anyway(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let snapshot = modification_snapshot(
        "Run clippy.",
        &[(
            "p-edit",
            "edit",
            "Run the linter and tests.",
            "Run the linter.",
        )],
    );
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), snapshot, proposal_reply);
    let details = open_ui_proposals(&overview, vcx);
    assert!(row_bounds(vcx, "work-item-proposal-stale-p-edit".into()).is_some());
    assert!(row_bounds(vcx, "work-item-proposal-now-p-edit".into()).is_some());
    assert!(row_bounds(vcx, "work-item-proposal-diff-p-edit".into()).is_some());
    click(vcx, "work-item-proposal-accept-p-edit".into());
    if let Some(request) = details.update(vcx, |d, _| d.captured_drift.take()) {
        vcx.update(|window, cx| (request.on_decision)(true, window, cx));
        vcx.run_until_parked();
    }
    let recorded = calls.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["allowStale"], true);
}

/// A remove shows the struck-through instruction and the rationale; Dismiss
/// rejects without a reason.
#[gpui::test]
fn remove_proposal_shows_strikethrough_and_dismisses(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let snapshot = modification_snapshot(
        "Run the linter.",
        &[("p-rm", "remove", "", "Run the linter.")],
    );
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), snapshot, proposal_reply);
    open_ui_proposals(&overview, vcx);
    assert!(row_bounds(vcx, "work-item-proposal-diff-p-rm".into()).is_some());
    assert!(row_bounds(vcx, "work-item-proposal-rationale-p-rm".into()).is_some());
    assert!(
        row_bounds(vcx, "work-item-proposal-review-p-rm".into()).is_none(),
        "a remove has no editor"
    );
    click(vcx, "work-item-proposal-dismiss-p-rm".into());
    let recorded = calls.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["op"], "rejectWorkItemInstructionProposal");
    assert_eq!(recorded[0]["proposalId"], "p-rm");
    assert!(recorded[0].get("reason").is_none());
}

/// Proposals that touch one instruction share a group; an add stands alone.
#[gpui::test]
fn proposals_for_one_instruction_group_together(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let snapshot = modification_snapshot(
        "Run the linter.",
        &[
            (
                "p-a",
                "edit",
                "Run the linter and tests.",
                "Run the linter.",
            ),
            ("p-b", "remove", "", "Run the linter."),
        ],
    );
    let (overview, _calls, vcx) = m4_overview(cx, dir.path(), snapshot, proposal_reply);
    open_ui_proposals(&overview, vcx);
    let group = row_bounds(vcx, format!("work-item-proposal-group-{INSTRUCTION_UI}"))
        .expect("one group for both");
    for id in ["p-a", "p-b"] {
        let card = row_bounds(vcx, format!("work-item-proposal-{id}")).unwrap();
        assert!(group.contains(&card.center()), "{id} sits in the group");
    }
    // The pre-existing add proposal on UI is outside the group.
    let add = row_bounds(vcx, format!("work-item-proposal-{}", m4::P_UI)).unwrap();
    assert!(!group.contains(&add.center()));
}

#[gpui::test]
fn typed_action_buttons_and_note_prompt_relay_decision(cx: &mut gpui::TestAppContext) {
    use mast_proto::work_outline_user_actions::UserActionKind;
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = m4::snapshot("s1");
    for request in &mut snapshot.user_action_requests {
        if request.id == m4::R_UI || request.id == m4::R_UI_DUP {
            request.kind = Some(UserActionKind::Review);
        }
    }
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), snapshot, reply_started);
    let list = open_global(&overview, vcx);
    assert!(row_bounds(vcx, format!("required-actions-approve-{}", m4::R_UI)).is_some());
    click(vcx, format!("required-actions-decision-{}", m4::R_UI));
    assert!(vcx.debug_bounds("required-actions-note").is_some());
    list.update(vcx, |list, cx| list.set_note("Fix tests", cx));
    click(vcx, "required-actions-decision-submit".into());
    let recorded = calls.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2, "{recorded:?}");
    assert!(
        recorded[0]["prompt"]["text"]
            .as_str()
            .unwrap()
            .contains("Changes requested in Mast by you (request req-ui): Fix tests")
    );
    assert_eq!(recorded[1]["outcome"], "changesRequested");
    assert_eq!(recorded[1]["via"], "card");
    assert_eq!(recorded[1]["values"]["action"], "changesRequested");
    assert_eq!(recorded[1]["note"], "Fix tests");
}

#[gpui::test]
fn typed_action_button_sets_follow_request_kind(cx: &mut gpui::TestAppContext) {
    use mast_proto::work_outline_user_actions::UserActionKind;
    for (kind, verdict, reply) in [
        (UserActionKind::Approve, true, false),
        (UserActionKind::Review, true, false),
        (UserActionKind::Handoff, true, false),
        (UserActionKind::Ask, false, true),
        (UserActionKind::Choose, false, true),
        (UserActionKind::Notice, false, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut snapshot = m4::snapshot("s1");
        for request in &mut snapshot.user_action_requests {
            if request.id == m4::R_UI || request.id == m4::R_UI_DUP { request.kind = Some(kind); }
        }
        let (overview, _, vcx) = m4_overview(cx, dir.path(), snapshot, reply_started);
        let _list = open_global(&overview, vcx);
        assert_eq!(row_bounds(vcx, format!("required-actions-approve-{}", m4::R_UI)).is_some(), verdict, "{kind:?}");
        assert_eq!(row_bounds(vcx, format!("required-actions-decision-{}", m4::R_UI)).is_some(), verdict, "{kind:?}");
        assert_eq!(row_bounds(vcx, format!("required-actions-reply-{}", m4::R_UI)).is_some(), reply, "{kind:?}");
        assert!(row_bounds(vcx, format!("required-actions-resolve-{}", m4::R_UI)).is_some(), "{kind:?}");
    }
}

#[gpui::test]
fn recommended_choice_button_relays_and_resolves_once(cx: &mut gpui::TestAppContext) {
    use mast_proto::work_outline_user_actions::{RequestOption, UserActionKind};
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = m4::snapshot("s1");
    let request = snapshot.user_action_requests.iter_mut().find(|request| request.id == m4::R_UI).unwrap();
    request.kind = Some(UserActionKind::Choose);
    request.options = vec![RequestOption {
        id: "b".into(),
        label: "Palette B".into(),
        detail: None,
        recommended: true,
    }];
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), snapshot, reply_started);
    let list = open_global(&overview, vcx);
    click(vcx, format!("required-actions-option-{}-0-choose", m4::R_UI));
    vcx.run_until_parked();
    assert_eq!(sends(&calls).len(), 1);
    assert!(sends(&calls)[0]["prompt"]["text"].as_str().unwrap().contains("Palette B"));
    assert_eq!(resolves(&calls).len(), 1);
    assert_eq!(resolves(&calls)[0]["outcome"], "done");
    assert_eq!(resolves(&calls)[0]["values"]["optionId"], "b");
    list.update(vcx, |list, cx| list.choose_option(m4::R_UI.into(), "b".into(), cx));
    vcx.run_until_parked();
    assert_eq!(sends(&calls).len(), 1, "retry must not send again");
    assert_eq!(resolves(&calls).len(), 1, "retry must not resolve again");
}

#[gpui::test]
fn menu_choice_relays_and_resolves_once(cx: &mut gpui::TestAppContext) {
    use mast_proto::work_outline_user_actions::{RequestOption, UserActionKind};
    use crate::menu_bar::RequestDecision;
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = m4::snapshot("s1");
    let request = snapshot.user_action_requests.iter_mut().find(|request| request.id == m4::R_UI).unwrap();
    request.kind = Some(UserActionKind::Choose);
    request.options = vec![RequestOption { id: "b".into(), label: "Palette B".into(), detail: None, recommended: false }];
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), snapshot, reply_started);
    let list = open_global(&overview, vcx);
    list.update(vcx, |list, cx| {
        list.external_decision(m4::R_UI.into(), RequestDecision::Choose("b".into()), cx);
        list.external_decision(m4::R_UI.into(), RequestDecision::Choose("b".into()), cx);
    });
    vcx.run_until_parked();
    list.update(vcx, |list, cx| list.external_decision(m4::R_UI.into(), RequestDecision::Choose("b".into()), cx));
    vcx.run_until_parked();
    assert_eq!(sends(&calls).len(), 1);
    assert_eq!(resolves(&calls).len(), 1);
    assert_eq!(resolves(&calls)[0]["values"]["optionId"], "b");
    assert_eq!(resolves(&calls)[0]["via"], "card");
}

/// A menu decision whose resolve fails after the reply went out retries the
/// resolve only, and both resolves carry a provenance the engine accepts.
#[gpui::test]
fn failed_menu_resolve_retries_with_via_card(cx: &mut gpui::TestAppContext) {
    use mast_proto::work_outline_user_actions::{RequestOption, UserActionKind};
    use crate::menu_bar::RequestDecision;
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = m4::snapshot("s1");
    let request = snapshot.user_action_requests.iter_mut().find(|request| request.id == m4::R_UI).unwrap();
    request.kind = Some(UserActionKind::Choose);
    request.options = vec![RequestOption { id: "b".into(), label: "Palette B".into(), detail: None, recommended: false }];
    let fail = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let flag = fail.clone();
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), snapshot, move |params| {
        if is_resolve(params) && flag.swap(false, std::sync::atomic::Ordering::SeqCst) {
            Err(mast_rpc::RpcError::Failed("work-outline/invalid: Invalid resolution provenance".into()))
        } else {
            reply_started(params)
        }
    });
    let list = open_global(&overview, vcx);
    list.update(vcx, |list, cx| {
        list.external_decision(m4::R_UI.into(), RequestDecision::Choose("b".into()), cx)
    });
    vcx.run_until_parked();
    list.read_with(vcx, |list, _| {
        assert!(list.error.as_deref().is_some_and(|error| error.contains("Your reply was sent")))
    });
    list.update(vcx, |list, cx| list.choose_option(m4::R_UI.into(), "b".into(), cx));
    vcx.run_until_parked();
    assert_eq!(sends(&calls).len(), 1, "the retry must not send the reply again");
    let recorded = resolves(&calls);
    assert_eq!(recorded.len(), 2);
    assert!(recorded.iter().all(|resolve| resolve["via"] == "card"));
    list.read_with(vcx, |list, _| assert!(list.error.is_none()));
}

#[gpui::test]
fn menu_dismiss_all_handles_available_and_missing_chats_once(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = m4::snapshot("s1");
    let mut later = snapshot.user_action_requests.iter().find(|request| request.id == m4::R_API).unwrap().clone();
    later.id = "later".into();
    snapshot.user_action_requests.push(later);
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), snapshot, reply_started);
    overview.update(vcx, |overview, cx| {
        overview.dismiss_required_actions(
            vec![m4::R_UI.into(), m4::R_API.into(), m4::R_UI.into(), m4::R_AUTH.into(), "missing".into()],
            cx,
        );
    });
    vcx.run_until_parked();
    let resolved = resolves(&calls);
    assert_eq!(resolved.len(), 2, "{resolved:?}");
    for id in [m4::R_UI, m4::R_API] {
        let resolution = resolved.iter().find(|params| params["userActionRequestId"] == id).unwrap();
        assert_eq!(resolution["outcome"], "dismissed");
        assert_eq!(resolution["via"], "card");
    }
    let sent = sends(&calls);
    assert_eq!(sent.len(), 1);
    assert!(sent[0]["prompt"]["text"].as_str().unwrap().contains("Dismissed in Mast by you"));
}

#[gpui::test]
fn menu_dismiss_failure_stays_visible_when_another_dismissal_succeeds(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), m4::snapshot("s1"), |params| {
        if params["userActionRequestId"] == m4::R_API {
            Err(mast_rpc::RpcError::Failed("Dismiss failed".into()))
        } else {
            reply_started(params)
        }
    });
    overview.update(vcx, |overview, cx| {
        overview.dismiss_required_actions(vec![m4::R_API.into(), m4::R_UI.into()], cx);
    });
    vcx.run_until_parked();
    let list = overview.read_with(vcx, |overview, _| overview.required_actions_panel().unwrap());
    list.read_with(vcx, |list, _| {
        assert!(list.rows().open.iter().any(|row| row.request_id == m4::R_API));
        assert!(list.error.as_ref().unwrap().contains("Dismiss failed"));
    });
    assert_eq!(resolves(&calls).len(), 2);
    assert_eq!(sends(&calls).len(), 1);
}

#[gpui::test]
fn inline_ask_reply_relays_and_resolves(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), m4::snapshot("s1"), reply_started);
    let list = open_global(&overview, vcx);
    let input = list.read_with(vcx, |list, _| list.inline_reply_input(m4::R_UI).unwrap());
    input.update(vcx, |input, cx| input.set_text("Palette B", cx));
    draw(vcx);
    click(vcx, format!("required-actions-inline-submit-{}", m4::R_UI));
    vcx.run_until_parked();
    assert_eq!(sends(&calls).len(), 1);
    assert!(sends(&calls)[0]["prompt"]["text"].as_str().unwrap().contains("Palette B"));
    assert_eq!(resolves(&calls).len(), 1);
}

#[gpui::test]
fn focused_choice_card_accepts_number_key(cx: &mut gpui::TestAppContext) {
    use mast_proto::work_outline_user_actions::{RequestOption, UserActionKind};
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = m4::snapshot("s1");
    let request = snapshot.user_action_requests.iter_mut().find(|request| request.id == m4::R_UI).unwrap();
    request.kind = Some(UserActionKind::Choose);
    request.options = vec![
        RequestOption { id: "a".into(), label: "Palette A".into(), detail: None, recommended: false },
        RequestOption { id: "b".into(), label: "Palette B".into(), detail: None, recommended: false },
    ];
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), snapshot, reply_started);
    let list = open_global(&overview, vcx);
    let focus = list.read_with(vcx, |list, _| list.choice_focus(m4::R_UI).unwrap());
    vcx.update(|window, cx| { window.activate_window(); window.focus(&focus, cx); });
    draw(vcx);
    vcx.simulate_keystrokes("2");
    vcx.run_until_parked();
    assert_eq!(sends(&calls).len(), 1);
    assert_eq!(resolves(&calls)[0]["values"]["optionId"], "b");
}

fn queue_sends(calls: &OutlineCalls) -> Vec<serde_json::Value> {
    sends(calls)
        .into_iter()
        .filter(|params| params.get("holdForTurnEnd").is_some())
        .collect()
}

/// The delivery id is a function of the request, the decision and the attempt:
/// stable for a retry, a restarted client and a second device; a different
/// request, answer or attempt is a different delivery. It does not depend on
/// the request text the message quotes, so editing the request after it was
/// answered still replays the first delivery.
#[test]
fn reply_operation_id_follows_the_request_the_answer_and_the_attempt() {
    use crate::work_outline::required_actions::{decision_message, reply_operation_id};
    let id = reply_operation_id("req-a", "answered", "Yes", 0);
    assert_eq!(id, reply_operation_id("req-a", "answered", "Yes", 0));
    assert_ne!(id, reply_operation_id("req-b", "answered", "Yes", 0));
    assert_ne!(id, reply_operation_id("req-a", "answered", "No", 0));
    assert_ne!(id, reply_operation_id("req-a", "chosen", "Yes", 0));
    assert_ne!(id, reply_operation_id("req-a", "answered", "Yes", 1));
    assert_ne!(
        reply_operation_id("req-a", "answered", "Yes", 1),
        reply_operation_id("req-a", "answered", "Yes", 2)
    );
    assert!(mast_proto::work_outline::derive_id(&id, "message").len() <= 64);
    // The two messages differ in the quoted request text; the id is the same.
    assert_ne!(
        decision_message("Ship?", "req-a", "answered", "Yes"),
        decision_message("Ship it now?", "req-a", "answered", "Yes")
    );
}

/// Restart with a fresh client between "sent" and "resolved": the in-memory
/// intent is gone, yet re-answering sends under the same operation id (the
/// host replays its earlier delivery), and the resolve id is unchanged. A
/// second device answering the same way does the same; a different answer is
/// its own delivery.
#[gpui::test]
fn reply_after_a_restart_replays_the_same_delivery(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let fail = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let flag = fail.clone();
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), m4::snapshot("s1"), move |params| {
        if is_resolve(params) && flag.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err(mast_rpc::RpcError::Failed(
                "work-outline/invalid: host restarting".into(),
            ));
        }
        reply_started(params)
    });
    let list = open_global(&overview, vcx);
    let answer = |list: &Entity<crate::work_outline::required_actions_view::RequiredActionsList>,
                  vcx: &mut gpui::VisualTestContext,
                  note: &str| {
        list.update(vcx, |list, cx| {
            list.reply_and_resolve(m4::R_UI.into(), note.into(), cx)
        });
        vcx.run_until_parked();
    };
    answer(&list, vcx, "Picked palette B");
    assert_eq!(resolves(&calls).len(), 1, "the first resolve failed");
    // The client restarts: nothing in memory remembers the send.
    list.update(vcx, |list, _| list.replies.clear());
    answer(&list, vcx, "Picked palette B");
    let sent = sends(&calls);
    assert_eq!(sent.len(), 2, "the fresh client sends again: {sent:?}");
    assert_eq!(sent[0]["operationId"], sent[1]["operationId"]);
    assert_eq!(sent[1]["prompt"]["text"], PALETTE_REPLY);
    let resolved = resolves(&calls);
    assert_eq!(resolved.len(), 2);
    assert_eq!(resolved[0]["operationId"], resolved[1]["operationId"]);
    list.read_with(vcx, |list, _| assert!(list.error.is_none()));

    // A different answer for the same request is a different delivery.
    let other = crate::work_outline::required_actions::reply_operation_id(
        m4::R_UI,
        "answered",
        "Picked palette C",
        0,
    );
    assert_ne!(other, sent[0]["operationId"].as_str().unwrap());
}

/// A busy origin Chat: the queue send carries the delivery's message id (the
/// id the idle path derives from the same operation id), so a lost reply and
/// a retry replay one held row; a retry that finds the Chat idle sends the
/// idle path's operation id whose message id is that same row.
#[gpui::test]
fn busy_chat_reply_retries_replay_one_delivery_on_either_path(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lost = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = lost.clone();
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), m4::snapshot("s1"), move |params| {
        if params.get("holdForTurnEnd").is_some()
            && counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2
        {
            // The host queued it, but the reply never arrived.
            return Err(mast_rpc::RpcError::Failed("connection lost".into()));
        }
        reply_started(params)
    });
    let state = overview.read_with(vcx, |o, _| o.state.clone());
    state.update(vcx, |state, _| {
        state.begin_pending_send(CHAT_UI, "m-busy", chrono::Utc::now())
    });
    let list = open_global(&overview, vcx);
    let answer = |list: &Entity<crate::work_outline::required_actions_view::RequiredActionsList>,
                  vcx: &mut gpui::VisualTestContext| {
        list.update(vcx, |list, cx| {
            list.reply_and_resolve(m4::R_UI.into(), "Picked palette B".into(), cx)
        });
        vcx.run_until_parked();
    };
    answer(&list, vcx);
    assert!(resolves(&calls).is_empty(), "a lost reply never resolves");
    answer(&list, vcx);
    assert!(resolves(&calls).is_empty(), "a second lost reply never resolves");
    let queued = queue_sends(&calls);
    assert_eq!(queued.len(), 2, "{queued:?}");
    let message_id = queued[0]["messageId"].as_str().expect("queue send carries an id");
    assert_eq!(queued[1]["messageId"], message_id);

    // The restarted client finds the Chat idle: the idle path's operation id
    // yields the held row's message id, so the host replays that row.
    list.update(vcx, |list, _| list.replies.clear());
    state.update(vcx, |state, _| state.end_pending_send(CHAT_UI, "m-busy"));
    answer(&list, vcx);
    let idle: Vec<_> = sends(&calls)
        .into_iter()
        .filter(|params| params.get("prompt").is_some())
        .collect();
    assert_eq!(idle.len(), 1, "{idle:?}");
    assert_eq!(
        message_id,
        mast_proto::work_outline::derive_id(
            idle[0]["operationId"].as_str().unwrap(),
            mast_proto::work_outline::roles::MESSAGE
        )
    );
    assert_eq!(idle[0]["prompt"]["text"], PALETTE_REPLY);
    assert_eq!(resolves(&calls).len(), 1, "the delivered answer resolves once");
}

/// A busy-Chat send whose row drained before the retry: the idle path reports
/// the id as taken (it cannot verify a drained row), and the UI asks the
/// queue to replay that id instead of leaving the request stuck or sending a
/// second copy; the request then resolves.
#[gpui::test]
fn drained_held_reply_is_confirmed_through_the_queue_not_resent(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), m4::snapshot("s1"), |params| {
        if params.get("prompt").is_some() {
            return Err(mast_rpc::RpcError::Failed(
                mast_proto::WorkOutlineError::new(
                    mast_proto::WorkOutlineErrorCode::OperationConflict,
                    "Cannot verify the original turn inputs; its command is unavailable",
                )
                .to_wire_message(),
            ));
        }
        reply_started(params)
    });
    let list = open_global(&overview, vcx);
    list.update(vcx, |list, cx| {
        list.reply_and_resolve(m4::R_UI.into(), "Picked palette B".into(), cx)
    });
    vcx.run_until_parked();
    let idle: Vec<_> = sends(&calls)
        .into_iter()
        .filter(|params| params.get("prompt").is_some())
        .collect();
    let queued = queue_sends(&calls);
    assert_eq!((idle.len(), queued.len()), (1, 1), "{:?}", calls.lock().unwrap());
    assert_eq!(
        queued[0]["messageId"],
        mast_proto::work_outline::derive_id(
            idle[0]["operationId"].as_str().unwrap(),
            mast_proto::work_outline::roles::MESSAGE
        )
        .as_str()
    );
    assert_eq!(queued[0]["text"], PALETTE_REPLY);
    assert_eq!(resolves(&calls).len(), 1);
    list.read_with(vcx, |list, _| assert!(list.error.is_none()));
}

fn answer_palette(
    list: &Entity<crate::work_outline::required_actions_view::RequiredActionsList>,
    vcx: &mut gpui::VisualTestContext,
) {
    list.update(vcx, |list, cx| {
        list.reply_and_resolve(m4::R_UI.into(), "Picked palette B".into(), cx)
    });
    vcx.run_until_parked();
}

/// The host replays a rejected delivery id as rejected, so a retry of the same
/// answer would be refused for ever. After a host rejection the same answer is
/// sent again under a new attempt's id; it then delivers and resolves once.
#[gpui::test]
fn a_host_rejected_reply_is_retried_under_a_new_delivery_id(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let reject_once = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let flag = reject_once.clone();
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), m4::snapshot("s1"), move |params| {
        if params.get("prompt").is_some() && flag.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Ok(turn_reply("rejected", Some("Codex needs a fresh session")));
        }
        reply_started(params)
    });
    let list = open_global(&overview, vcx);
    answer_palette(&list, vcx);
    let error = list.read_with(vcx, |list, _| list.error.clone()).unwrap();
    assert!(error.contains("fresh session"), "{error}");
    assert!(resolves(&calls).is_empty(), "a rejected reply never resolves");

    answer_palette(&list, vcx);
    let sent = sends(&calls);
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_ne!(sent[0]["operationId"], sent[1]["operationId"], "the retry is a new delivery");
    assert_eq!(sent[0]["prompt"]["text"], sent[1]["prompt"]["text"]);
    assert_eq!(sent[1]["prompt"]["text"], PALETTE_REPLY);
    assert_eq!(resolves(&calls).len(), 1, "the delivered answer resolves once");
    list.read_with(vcx, |list, _| {
        assert!(list.error.is_none());
        assert!(list.replies.is_empty());
    });
}

/// The same on the busy-Chat path: the host refuses the queue send under an id
/// whose earlier command it rejected, and the retry carries a new message id.
#[gpui::test]
fn a_rejected_queue_send_is_retried_under_a_new_message_id(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let queued = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = queued.clone();
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), m4::snapshot("s1"), move |params| {
        if params.get("holdForTurnEnd").is_some()
            && counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0
        {
            return Err(mast_rpc::RpcError::Failed(mast_proto::REJECTED_MESSAGE_ID_ERROR.into()));
        }
        reply_started(params)
    });
    let state = overview.read_with(vcx, |o, _| o.state.clone());
    state.update(vcx, |state, _| {
        state.begin_pending_send(CHAT_UI, "m-busy", chrono::Utc::now())
    });
    let list = open_global(&overview, vcx);
    answer_palette(&list, vcx);
    let error = list.read_with(vcx, |list, _| list.error.clone()).unwrap();
    assert!(error.contains("Reply not delivered"), "{error}");
    assert!(resolves(&calls).is_empty());

    answer_palette(&list, vcx);
    let sent = queue_sends(&calls);
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_ne!(sent[0]["messageId"], sent[1]["messageId"], "the retry holds a new row");
    assert_eq!(resolves(&calls).len(), 1);
    list.read_with(vcx, |list, _| assert!(list.error.is_none()));
}

/// An engine that does not advertise id replay could queue the text a second
/// time if asked to confirm a drained earlier send, so the confirmation is not
/// attempted: nothing is queued, nothing resolves, the request stays open.
#[gpui::test]
fn drained_reply_is_not_confirmed_through_a_host_without_id_replay(cx: &mut gpui::TestAppContext) {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let _guard = runtime.enter();
    let dir = tempfile::tempdir().unwrap();
    let (overview, calls, vcx) = m4_overview(cx, dir.path(), m4::snapshot("s1"), |params| {
        if params.get("prompt").is_some() {
            return Err(mast_rpc::RpcError::Failed(
                mast_proto::WorkOutlineError::new(
                    mast_proto::WorkOutlineErrorCode::OperationConflict,
                    "Cannot verify the original turn inputs; its command is unavailable",
                )
                .to_wire_message(),
            ));
        }
        reply_started(params)
    });
    let state = overview.read_with(vcx, |o, _| o.state.clone());
    let (out, _requests) = tokio::sync::mpsc::channel::<String>(16);
    let (_replies, inbound) = tokio::sync::mpsc::channel::<String>(16);
    state.update(vcx, |state, _| {
        // A queueing engine from before id replay existed.
        let engine = crate::state::EngineHandle::from_test_client(mast_rpc::RpcClient::new(out, inbound))
            .with_test_capability(mast_proto::capabilities::MESSAGE_QUEUE_V1);
        state.set_test_engine(engine);
    });
    let list = open_global(&overview, vcx);
    answer_palette(&list, vcx);
    assert!(queue_sends(&calls).is_empty(), "no unverifiable re-send: {:?}", calls.lock().unwrap());
    assert!(resolves(&calls).is_empty());
    let error = list.read_with(vcx, |list, _| list.error.clone()).unwrap();
    assert!(error.contains("Can\u{2019}t confirm"), "{error}");
}

/// The section opens by itself while a request is open, whatever the user stored;
/// once none is, the stored closed choice applies again. The body is the list.
#[gpui::test]
fn required_actions_is_forced_open_while_requests_exist_even_if_stored_closed(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = m4::snapshot("s1");
    snapshot.user_action_requests.retain(|request| request.id == m4::R_UI);
    let (overview, _calls, vcx) = m4_overview(cx, dir.path(), snapshot.clone(), reply_ok);
    let details = open_details(&overview, vcx, UI);
    details.update(vcx, |d, cx| d.store_section_choice("required-actions", false, cx));
    draw(vcx);
    let stored = crate::overview_positions::load_string_set(dir.path(), crate::overview_positions::DETAILS_SECTIONS_FILE);
    assert!(stored.contains("closed:item:required-actions"), "the closed choice is stored: {stored:?}");
    assert!(
        !details.read_with(vcx, |d, cx| d.section_is_open("required-actions", cx)),
        "the stored choice reads closed"
    );

    assert!(row_bounds(vcx, "work-item-required-actions".into()).is_some());
    assert!(row_bounds(vcx, "required-actions-list".into()).is_some(), "an open request forces the body open");
    assert!(row_bounds(vcx, format!("required-actions-row-{}", m4::R_UI)).is_some());
    assert!(
        row_bounds(vcx, "detail-section-required-actions-toggle".into()).is_some(),
        "and the header still shows"
    );

    let mut resolved = snapshot;
    m4::resolve(&mut resolved.user_action_requests[0], m4::NOW + 1, None);
    overview.update(vcx, |o, cx| o.set_outline_loads(fixture_loads(Some(resolved)), cx));
    draw(vcx);
    assert!(
        row_bounds(vcx, "required-actions-list".into()).is_none(),
        "with nothing open the stored closed choice applies"
    );
    assert!(row_bounds(vcx, "detail-section-required-actions-toggle".into()).is_some());
    assert!(!details.read_with(vcx, |d, cx| d.section_is_open("required-actions", cx)));
}

/// Two open requests on the UI item, each with a detail note.
fn two_requests_with_detail() -> WorkOutlineSnapshot {
    let mut snapshot = m4::snapshot("s1");
    snapshot.user_action_requests.retain(|request| request.id == m4::R_UI);
    let mut second = m4::request("req-second", "s1", UI, CHAT_UI, "Answer the second question");
    second.info = Some("More **context** for the second".into());
    snapshot.user_action_requests.push(second);
    snapshot
}

fn info_drawn(vcx: &mut gpui::VisualTestContext, id: &str) -> bool {
    row_bounds(vcx, format!("required-actions-info-{id}")).is_some()
}

#[gpui::test]
fn opening_required_actions_keeps_every_card_collapsed(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (overview, _calls, vcx) = m4_overview(cx, dir.path(), two_requests_with_detail(), reply_ok);
    open_details(&overview, vcx, UI);
    for id in [m4::R_UI, "req-second"] {
        assert!(row_bounds(vcx, format!("required-actions-row-{id}")).is_some(), "{id} is listed");
        assert!(row_bounds(vcx, format!("required-actions-info-toggle-{id}")).is_some(), "{id} offers Details");
        assert!(!info_drawn(vcx, id), "{id} starts with its detail hidden");
    }
}

#[gpui::test]
fn clicking_a_card_opens_only_that_card(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (overview, _calls, vcx) = m4_overview(cx, dir.path(), two_requests_with_detail(), reply_ok);
    open_details(&overview, vcx, UI);
    click(vcx, format!("required-actions-info-toggle-{}", m4::R_UI));
    assert!(info_drawn(vcx, m4::R_UI));
    assert!(!info_drawn(vcx, "req-second"), "the other card stays collapsed");
    click(vcx, format!("required-actions-info-toggle-{}", m4::R_UI));
    assert!(!info_drawn(vcx, m4::R_UI), "a second click hides it again");
}

/// R13 cap on the real list: a long Ask with Details open, then with the
/// resolve form open, stays within the cap and keeps its buttons inside
/// the card. The pinned title stays clamped; the full text scrolls.
#[gpui::test]
fn a_long_ask_keeps_its_actions_inside_the_capped_card(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = m4::snapshot("s1");
    snapshot.user_action_requests.retain(|request| request.id == m4::R_UI);
    snapshot.user_action_requests[0].text = "A very long question that keeps going. ".repeat(40);
    snapshot.user_action_requests[0].info = Some("More context. ".repeat(80));
    let (overview, _calls, vcx) = m4_overview(cx, dir.path(), snapshot, reply_ok);
    open_details(&overview, vcx, UI);
    let id = m4::R_UI;
    let cap = px(340.0 + 1.0);
    let inside = |vcx: &mut gpui::VisualTestContext, what: &str| {
        let card = row_bounds(vcx, format!("required-actions-row-{id}")).expect("the card is drawn");
        assert!(card.size.height <= cap, "{what}: the card {card:?} stays within the cap");
        card
    };
    click(vcx, format!("required-actions-info-toggle-{id}"));
    draw(vcx);
    assert!(info_drawn(vcx, id), "Details is open");
    let card = inside(vcx, "Details open");
    let title = row_bounds(vcx, format!("required-actions-text-{id}")).unwrap();
    assert!(title.size.height < px(40.0), "the pinned title stays two lines: {title:?}");
    assert!(row_bounds(vcx, format!("required-actions-full-text-{id}")).is_some(), "the full text is in the body");
    let open = row_bounds(vcx, format!("required-actions-open-{id}")).expect("Open is drawn");
    assert!(open.top() >= card.top() && open.bottom() <= card.bottom() + px(0.5), "Open {open:?} inside {card:?}");

    click(vcx, format!("required-actions-reply-{id}"));
    draw(vcx);
    let card = inside(vcx, "resolve form open");
    let submit = row_bounds(vcx, "required-actions-resolve-submit".into()).expect("Resolve is drawn");
    assert!(submit.top() >= card.top() && submit.bottom() <= card.bottom() + px(0.5), "Resolve {submit:?} inside {card:?}");
}

#[gpui::test]
fn required_actions_forced_open_ignores_a_stored_collapse_and_keeps_cards_collapsed(
    cx: &mut gpui::TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let (overview, _calls, vcx) = m4_overview(cx, dir.path(), two_requests_with_detail(), reply_ok);
    let details = open_details(&overview, vcx, UI);
    details.update(vcx, |d, cx| d.store_section_choice("required-actions", false, cx));
    draw(vcx);
    assert!(!details.read_with(vcx, |d, cx| d.section_is_open("required-actions", cx)));
    assert!(row_bounds(vcx, "required-actions-list".into()).is_some(), "open requests force the body open");
    for id in [m4::R_UI, "req-second"] {
        assert!(!info_drawn(vcx, id), "{id} is collapsed inside the forced-open section");
    }
}

#[gpui::test]
fn a_rule_proposal_starts_with_its_detail_hidden(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = m4::snapshot("s1");
    snapshot.user_action_requests.retain(|request| request.id == m4::R_UI);
    let request = &mut snapshot.user_action_requests[0];
    request.kind = Some(mast_proto::work_outline_user_actions::UserActionKind::Approve);
    request.text = "Review proposed approval rule: Rust tests".into();
    request.dedupe_key = Some(format!("{}{}", mast_proto::APPROVAL_RULE_PROPOSAL_DEDUPE_PREFIX, "0f".repeat(16)));
    request.info = Some("Review this proposed rule. Accept rule enables it.".into());
    let (overview, _calls, vcx) = m4_overview(cx, dir.path(), snapshot, reply_ok);
    open_details(&overview, vcx, UI);
    assert!(!info_drawn(vcx, m4::R_UI), "the proposal's detail starts hidden");
    click(vcx, format!("required-actions-info-toggle-{}", m4::R_UI));
    assert!(info_drawn(vcx, m4::R_UI), "Details shows it");
}

#[gpui::test]
fn collapsing_required_actions_clears_info_visibility(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let open = two_requests_with_detail();
    let (overview, _calls, vcx) = m4_overview(cx, dir.path(), open.clone(), reply_ok);
    let details = open_details(&overview, vcx, UI);
    details.update(vcx, |d, cx| d.store_section_choice("required-actions", false, cx));
    draw(vcx);
    click(vcx, format!("required-actions-info-toggle-{}", m4::R_UI));
    assert!(info_drawn(vcx, m4::R_UI));

    let mut resolved = open.clone();
    for request in &mut resolved.user_action_requests {
        m4::resolve(request, m4::NOW + 1, None);
    }
    overview.update(vcx, |o, cx| o.set_outline_loads(fixture_loads(Some(resolved)), cx));
    draw(vcx);
    assert!(row_bounds(vcx, "required-actions-list".into()).is_none(), "the stored closed choice applies again");

    overview.update(vcx, |o, cx| o.set_outline_loads(fixture_loads(Some(open)), cx));
    draw(vcx);
    assert!(row_bounds(vcx, "required-actions-row-req-ui".into()).is_some());
    assert!(!info_drawn(vcx, m4::R_UI), "closing the section folded the detail");
}

#[gpui::test]
fn a_collapsed_request_card_keeps_answer_and_reply_controls(cx: &mut gpui::TestAppContext) {
    use mast_proto::work_outline_user_actions::{RequestOption, UserActionKind};
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = m4::snapshot("s1");
    snapshot.user_action_requests.retain(|request| request.id == m4::R_UI);
    let choose = &mut snapshot.user_action_requests[0];
    choose.kind = Some(UserActionKind::Choose);
    choose.options = vec![
        RequestOption { id: "a".into(), label: "A".into(), detail: None, recommended: false },
        RequestOption { id: "b".into(), label: "B".into(), detail: None, recommended: true },
    ];
    let mut ask = m4::request("req-ask", "s1", UI, CHAT_UI, "Which name?");
    ask.kind = Some(UserActionKind::Ask);
    ask.info = Some("Some context".into());
    snapshot.user_action_requests.push(ask);
    let (overview, _calls, vcx) = m4_overview(cx, dir.path(), snapshot, reply_ok);
    open_details(&overview, vcx, UI);
    assert!(!info_drawn(vcx, m4::R_UI) && !info_drawn(vcx, "req-ask"), "both cards are collapsed");
    for selector in [
        format!("required-actions-option-{}-0", m4::R_UI),
        format!("required-actions-option-{}-1", m4::R_UI),
        format!("required-actions-reply-{}", m4::R_UI),
        format!("required-actions-resolve-{}", m4::R_UI),
        "required-actions-inline-submit-req-ask".to_owned(),
        "required-actions-reply-req-ask".to_owned(),
        "required-actions-resolve-req-ask".to_owned(),
    ] {
        assert!(row_bounds(vcx, selector.clone()).is_some(), "{selector} stays on a collapsed card");
    }
}

/// Directive notices and the Manager chat's chip open the project's details
/// with the Directives section revealed, even when David collapsed it, from
/// the same item's page and from another one.
#[gpui::test]
fn open_directives_reveals_the_section(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = m4::snapshot("s1");
    for item in &mut snapshot.items {
        if item.id == API {
            item.is_project = true;
        }
    }
    let (overview, _calls, vcx) = m4_overview(cx, dir.path(), snapshot, reply_ok);
    let details = open_details(&overview, vcx, API);
    details.update(vcx, |d, cx| d.set_all_sections_for_test(false, cx));
    assert!(!details.update(vcx, |d, cx| d.section_open_for_test("directives", cx)));
    overview.update(vcx, |o, cx| o.open_directives("s1".into(), API.into(), cx));
    vcx.run_until_parked();
    assert!(details.update(vcx, |d, cx| d.section_open_for_test("directives", cx)), "same page");

    let _ = open_details(&overview, vcx, UI);
    overview.update(vcx, |o, cx| o.open_directives("s1".into(), API.into(), cx));
    vcx.run_until_parked();
    let details = overview.read_with(vcx, |o, _| o.work_item_details.clone().unwrap());
    assert_eq!(details.read_with(vcx, |d, _| d.item_id.clone()), API);
    assert!(details.update(vcx, |d, cx| d.section_open_for_test("directives", cx)), "from another page");
}

#[gpui::test]
fn a_filter_compact_does_not_offer_falls_back_to_all(cx: &mut gpui::TestAppContext) {
    use crate::ui_style::UiStyle;
    use mast_proto::work_outline_user_actions::UserActionKind;
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = m4::snapshot("s1");
    snapshot.user_action_requests.retain(|request| request.id == m4::R_UI);
    snapshot.user_action_requests[0].kind = Some(UserActionKind::Ask);
    let (overview, _calls, vcx) = m4_overview(cx, dir.path(), snapshot, reply_ok);
    let set_layout = |vcx: &mut gpui::VisualTestContext, style: UiStyle| {
        vcx.update(|_, cx| cx.set_global(Theme::default().with_ui_style(style)));
    };
    set_layout(vcx, UiStyle::GUIDED);
    let list = open_global(&overview, vcx);
    let row = format!("required-actions-row-{}", m4::R_UI);
    assert!(row_bounds(vcx, row.clone()).is_some(), "the Ask shows under All");

    click(vcx, "needs-you-filter-reviews".into());
    draw(vcx);
    assert!(row_bounds(vcx, row.clone()).is_none(), "Reviews hides the Ask");
    assert!(vcx.debug_bounds("required-actions-filter-empty").is_some(), "an empty filter says so");

    // Compact has no Reviews chip, so the list falls back to All.
    set_layout(vcx, UiStyle::COMPACT);
    list.update(vcx, |_, cx| cx.notify());
    draw(vcx);
    assert!(row_bounds(vcx, row).is_some(), "Compact shows the Ask again");
    assert!(vcx.debug_bounds("required-actions-filter-empty").is_none());
    assert!(vcx.debug_bounds("needs-you-filter-reviews").is_none(), "Compact offers no Reviews chip");
}

#[gpui::test]
fn the_origin_card_shows_the_origin_chats_last_turns(cx: &mut gpui::TestAppContext) {
    use crate::ui_style::UiStyle;
    use crate::work_outline::store::fixture_ids::CHAT_UI;
    use mast_doc::{MessagePart, MessageRole, SessionMessageEntry};
    let dir = tempfile::tempdir().unwrap();
    let (overview, _calls, vcx) = m4_overview(cx, dir.path(), m4::snapshot("s1"), reply_ok);
    vcx.update(|_, cx| cx.set_global(Theme::default().with_ui_style(UiStyle::GUIDED)));
    vcx.simulate_resize(gpui::size(px(1800.0), px(1000.0)));
    overview.update(vcx, |o, _| o.details_width.width = 1100.0);
    let list = open_global(&overview, vcx);
    list.update(vcx, |list, cx| list.select_request(m4::R_UI.into(), cx));
    draw(vcx);
    assert!(vcx.debug_bounds("needs-you-origin").is_some(), "Guided at 1100 px has the origin column");
    let state = overview.read_with(vcx, |o, _| o.state.clone());
    assert_eq!(
        list.read_with(vcx, |list, _| list.origin_tail.held_chat().map(str::to_owned)),
        Some(CHAT_UI.to_owned()),
        "the selected request's origin chat is watched"
    );
    let entry = |id: &str, role, text: &str| SessionMessageEntry {
        id: id.into(),
        role,
        parts: vec![MessagePart::Text { id: format!("{id}-t"), text: text.into() }],
        created_at: 0,
        device_id: "d".into(),
        status: None,
        continuation_of: None,
    };
    state.update(vcx, |state, _| {
        state.set_subagent_snapshot(
            CHAT_UI.into(),
            vec![
                entry("1", MessageRole::User, "Pick a palette for the dashboard."),
                entry("2", MessageRole::Assistant, "Two options drafted."),
                entry("3", MessageRole::User, "Show both side by side."),
                entry("4", MessageRole::Assistant, "Waiting on your choice of palette."),
            ],
        )
    });
    draw(vcx);
    let tail = vcx.debug_bounds("needs-you-origin-tail").expect("the tail renders");
    for ix in 0..3 {
        let turn = row_bounds(vcx, format!("needs-you-origin-turn-{ix}"))
            .unwrap_or_else(|| panic!("turn {ix} renders"));
        assert!(tail.contains(&turn.origin), "turn {ix} sits in the tail");
    }
    assert!(vcx.debug_bounds("needs-you-origin-turn-3").is_none(), "only the last three turns show");

    // The watch is the list's own: it does not follow the selected chat,
    // and it is released when the origin column goes away.
    select_chat(&overview, vcx, "some-other-chat");
    draw(vcx);
    assert!(vcx.debug_bounds("needs-you-origin-turn-2").is_some());
    overview.update(vcx, |o, _| o.details_width.width = 500.0);
    draw(vcx);
    assert!(vcx.debug_bounds("needs-you-origin").is_none());
    assert!(list.read_with(vcx, |list, _| list.origin_tail.held_chat().is_none()));
}

/// A chat the origin tail watches can also be the main chat: opening it from
/// the card must keep the main view's prepared rows and replay baseline. The
/// sub-watch writes and the deferred unwatch on close touch only its own maps.
#[gpui::test]
fn opening_the_origin_chat_keeps_its_main_transcript_cache(cx: &mut gpui::TestAppContext) {
    use crate::ui_style::UiStyle;
    use crate::work_outline::required_actions_view::RequiredActionsEvent;
    use crate::work_outline::store::fixture_ids::CHAT_UI;
    use mast_doc::{MessagePart, MessageRole, SessionMessageEntry};
    let dir = tempfile::tempdir().unwrap();
    let (overview, _calls, vcx) = m4_overview(cx, dir.path(), m4::snapshot("s1"), reply_ok);
    vcx.update(|_, cx| cx.set_global(Theme::default().with_ui_style(UiStyle::GUIDED)));
    vcx.simulate_resize(gpui::size(px(1800.0), px(1000.0)));
    overview.update(vcx, |o, _| o.details_width.width = 1100.0);
    let list = open_global(&overview, vcx);
    list.update(vcx, |list, cx| list.select_request(m4::R_UI.into(), cx));
    draw(vcx);
    vcx.run_until_parked();
    assert_eq!(
        list.read_with(vcx, |list, _| list.origin_tail.held_chat().map(str::to_owned)),
        Some(CHAT_UI.to_owned())
    );
    let state = overview.read_with(vcx, |o, _| o.state.clone());
    let entries = vec![SessionMessageEntry {
        id: "m1".into(),
        role: MessageRole::User,
        parts: vec![MessagePart::Text { id: "m1-t".into(), text: "Pick a palette.".into() }],
        created_at: 0,
        device_id: "d".into(),
        status: None,
        continuation_of: None,
    }];
    let update = mast_doc::TranscriptUpdate {
        frame: mast_doc::TranscriptFrame::reset(&entries),
        context_usage: None,
        replay_baseline: Some(mast_doc::TranscriptBaseline::capture(&entries)),
    };
    let prepared = crate::transcript::TranscriptPreparation::default().prepare(&update).unwrap();
    // The main view shows the same chat, with its own rows and baseline.
    let baseline = state.update(vcx, |state, cx| {
        state.selected_chat = Some(CHAT_UI.into());
        state.receive_transcript_update(update, cx).unwrap();
        state.prepared_transcripts.insert(CHAT_UI.into(), prepared.clone());
        state.transcript_baseline(CHAT_UI).cloned().unwrap()
    });
    let main_cache_intact = |state: &crate::state::AppState| {
        state.prepared_transcripts.get(CHAT_UI).is_some_and(|p| std::sync::Arc::ptr_eq(p, &prepared))
            && state.transcript_baseline(CHAT_UI).is_some_and(|b| std::sync::Arc::ptr_eq(b, &baseline))
    };
    // A sub-watch frame for the same doc leaves the main maps alone.
    state.update(vcx, |state, _| state.set_subagent_snapshot(CHAT_UI.into(), entries.clone()));
    assert!(state.read_with(vcx, |state, _| main_cache_intact(state)), "a sub frame overwrote the main cache");

    // Open chat from the card: the list closes and its deferred unwatch runs.
    list.update(vcx, |_, cx| cx.emit(RequiredActionsEvent::OpenChat(CHAT_UI.into())));
    drop(list);
    vcx.run_until_parked();
    assert!(overview.read_with(vcx, |o, _| o.required_actions_panel().is_none()));
    state.read_with(vcx, |state, _| {
        assert!(state.sub_transcript(CHAT_UI).is_empty(), "the origin tail's watch is released");
        assert_eq!(state.selected_chat.as_deref(), Some(CHAT_UI));
        assert!(main_cache_intact(state), "the unwatch dropped the main chat's rows or baseline");
    });
}

/// R13: a choice with many options stops at the layout's cap (232 px in
/// Compact) and its body scrolls instead of the card growing.
#[gpui::test]
fn a_many_option_choice_stops_at_the_layout_cap(cx: &mut gpui::TestAppContext) {
    use crate::ui_style::UiStyle;
    use mast_proto::work_outline_user_actions::{RequestOption, UserActionKind};
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = m4::snapshot("s1");
    snapshot.user_action_requests.retain(|request| request.id == m4::R_UI);
    let request = &mut snapshot.user_action_requests[0];
    request.kind = Some(UserActionKind::Choose);
    request.options = (0..14)
        .map(|ix| RequestOption {
            id: format!("o{ix}"),
            label: format!("Palette {ix}"),
            detail: Some("A longer explanation of what this palette changes".into()),
            recommended: ix == 0,
        })
        .collect();
    let (overview, _calls, vcx) = m4_overview(cx, dir.path(), snapshot, reply_ok);
    let list = open_global(&overview, vcx);
    for style in [UiStyle::COMPACT, UiStyle::MINIMAL, UiStyle::GUIDED] {
        vcx.update(|_, cx| cx.set_global(Theme::default().with_ui_style(style)));
        list.update(vcx, |_, cx| cx.notify());
        draw(vcx);
        draw(vcx);
        let card = row_bounds(vcx, format!("required-actions-row-{}", m4::R_UI)).expect("the card is drawn");
        let cap = style.tokens.needs_card_max_h;
        let height = f32::from(card.size.height);
        assert!(height <= cap + 0.5, "{:?}: card {height} px, cap {cap} px", style.layout);
        assert!(height >= cap - 0.5, "{:?}: fourteen options reach the cap", style.layout);
    }
}
