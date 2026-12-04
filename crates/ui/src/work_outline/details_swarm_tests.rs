use super::*;
use crate::work_outline::store::{fixture_ids::*, fixture_snapshot};
use mast_engine::quota_probes::ProviderHeadroom;
use mast_proto::{ScopedUsageWindow, StandingRole, UsageWindowScope};

fn lead(scope: &str, chat: Option<&str>) -> StandingRole {
    StandingRole {
        id: mast_proto::standing_role_id(StandingRoleKind::Lead, scope),
        role: StandingRoleKind::Lead,
        scope_item_id: scope.into(),
        current_chat_id: chat.map(str::to_owned),
        chain: chat.map(str::to_owned).into_iter().collect(),
        fallback_chain: Vec::new(),
        state: StandingRoleState::Idle,
        worker_model: None,
        read_only: None,
        disabled_at_ms: None,
    }
}

#[test]
fn leads_are_active_and_scoped_to_the_project_subtree() {
    let mut snapshot = fixture_snapshot("s");
    snapshot.standing_roles = vec![
        lead(API_AUTH, Some("c1")),
        lead(UI, Some("c2")),
        lead(API, None),
    ];
    let rows = lead_rows(&snapshot, API, &[]);
    assert_eq!(rows.len(), 1, "UI is outside API; API's role has no chat");
    assert_eq!(rows[0].chat_id.as_deref(), Some("c1"));
    assert_eq!(rows[0].state, "in progress");
}

#[test]
fn a_blocked_digest_shows_blocked_with_its_blocker_count() {
    let mut snapshot = fixture_snapshot("s");
    snapshot.standing_roles = vec![lead(API_AUTH, Some("c1"))];
    let digest = LeadDigest {
        lead_item_id: API_AUTH.into(),
        status: LeadDigestStatus::Blocked,
        blockers: vec!["x".into(), "y".into()],
        ..LeadDigest::default()
    };
    let rows = lead_rows(&snapshot, API, &[digest]);
    assert_eq!((rows[0].state, rows[0].blockers), ("blocked", 2));
}

#[test]
fn doc_freshness_counts_each_status_and_lists_only_non_fresh() {
    let row = |id: &str, status| LivingDocRow { doc_id: id.into(), drift_status: status, ..LivingDocRow::default() };
    let docs = doc_freshness(&[
        row("a", DocDriftStatus::Fresh),
        row("b", DocDriftStatus::OwedUpdate),
        row("c", DocDriftStatus::DriftDetected),
        row("d", DocDriftStatus::PendingReview),
    ]);
    assert_eq!((docs.fresh, docs.owed, docs.drift, docs.review), (1, 1, 1, 1));
    assert_eq!(docs.attention.len(), 3);
    assert_eq!(docs.attention[1], ("c".to_owned(), "Drift detected"));
}

#[test]
fn quota_row_uses_the_fullest_window_and_falls_back_to_the_estimate() {
    let window = |label: &str, used: f32, credit| ScopedUsageWindow {
        label: label.into(),
        used_fraction: used,
        resets_at: None,
        scope: UsageWindowScope::AccountWide,
        credit_budget_fraction: credit,
        models: Vec::new(),
    };
    let headroom = QuotaHeadroom {
        providers: vec![
            ProviderHeadroom { harness: "codex".into(), windows: vec![window("5h", 0.2, None), window("Week", 0.1, Some(0.6))], ..Default::default() },
            ProviderHeadroom { harness: "antigravity".into(), estimated: Some(0.4), ..Default::default() },
            ProviderHeadroom { harness: "claude-code".into(), ..Default::default() },
        ],
    };
    let rows = quota_rows(&headroom);
    assert_eq!((rows[0].window.as_str(), rows[0].used), ("Week", 0.6));
    assert_eq!((rows[1].window.as_str(), rows[1].used), ("Estimated", 0.4));
    assert!(rows[2].window.is_empty());
}

#[test]
fn matrix_rows_come_from_a_plan_with_requirements_only() {
    let plan = include_str!("../../../../docs/artifact-kit/plan-example.json");
    assert_eq!(matrix_rows(plan), None, "the example plan has no requirements");
    assert_eq!(matrix_rows("not json"), None);
    let mut value: serde_json::Value = serde_json::from_str(plan).unwrap();
    for ticket in value["tickets"].as_array_mut().unwrap() {
        ticket["contextPacket"] = serde_json::json!({"tier": 2, "estimatedTokens": 4000});
    }
    let first = value["tickets"][0]["id"].as_str().unwrap().to_owned();
    value["requirements"] = serde_json::json!([
        {"id": "REQ-1", "text": "first", "tickets": [first], "acceptanceCommands": ["cargo test", "cargo clippy"], "docRequirements": ["docs/a.md"]}
    ]);
    let rows = matrix_rows(&value.to_string()).expect("a valid matrix");
    assert_eq!(rows, [MatrixRow { req_id: "REQ-1".into(), text: "first".into(), tickets: 1, commands: 2, docs: 1 }]);
    // An empty matrix does not validate, so it is not shown.
    value["requirements"] = serde_json::json!([]);
    assert_eq!(matrix_rows(&value.to_string()), None);
}

#[gpui::test]
fn opening_details_swarm_requests_living_docs_from_the_owner_device(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::AppContext;
    use std::sync::Arc;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = runtime.enter();

    for owner in [Some("owner-device"), None, Some("")] {
        let (out, mut requests) = tokio::sync::mpsc::channel::<String>(16);
        let (_replies, inbound) = tokio::sync::mpsc::channel::<String>(16);
        let state = cx.new(|_| crate::state::AppState::new());
        state.update(cx, |state, _| {
            state.set_test_engine(crate::state::EngineHandle::from_test_client(
                mast_rpc::RpcClient::new(out, inbound),
            ));
        });

        let mut snapshot = fixture_snapshot("space-1");
        snapshot.execution_space = owner.map(|device_id| mast_proto::ExecutionSpace {
            space_id: "space-1".into(),
            device_id: device_id.into(),
            ..Default::default()
        });
        let details = cx.new(|cx| {
            let mut details = WorkItemDetails::new(
                state,
                gpui::WeakEntity::new_invalid(),
                "space-1".into(),
                LAUNCH.into(),
                cx,
            );
            details.set_data(Some(Arc::new(snapshot)), Arc::default());
            details
        });
        let mut living_docs_requests = || {
            let mut params = Vec::new();
            while let Ok(frame) = requests.try_recv() {
                let request: serde_json::Value = serde_json::from_str(&frame).unwrap();
                if request["method"] == mast_rpc::methods::GET_LIVING_DOCS {
                    params.push(request["params"].clone());
                }
            }
            params
        };

        cx.run_until_parked();
        assert!(living_docs_requests().is_empty(), "closed Swarm must do no reads");
        details.update(cx, |details, cx| {
            details.reveal_section("swarm", cx);
            let open = details.section_open("swarm", false, cx);
            details.sync_swarm_reads(open, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            living_docs_requests(),
            [serde_json::json!({
                "spaceId": "space-1",
                "projectId": LAUNCH,
                "targetDeviceId": owner.filter(|id| !id.is_empty()),
            })]
        );
    }
}

#[test]
fn docs_say_why_they_are_empty_and_never_read_as_all_clear() {
    let doc = |status| LivingDocRow { doc_id: "repo:a.md".into(), drift_status: status, ..LivingDocRow::default() };
    assert_eq!(docs_lines(&Load::Idle), ["Reading Living Docs\u{2026}"]);
    assert_eq!(docs_lines(&Load::Loading), ["Reading Living Docs\u{2026}"]);
    assert_eq!(docs_lines(&Load::Failed), ["Living Docs unavailable."]);
    assert_eq!(docs_lines(&Load::Ready(Vec::new())), ["No Living Docs recorded."]);
    let lines = docs_lines(&Load::Ready(vec![doc(DocDriftStatus::DriftDetected)]));
    assert_eq!(lines[0], "0 fresh, 0 owed update, 1 drift detected");
    assert_eq!(lines[1], "Drift detected: repo:a.md");
}

#[test]
fn matrix_states_never_flash_a_wrong_answer() {
    let body = |state: MatrixState| matrix_lines(&state).1;
    assert_eq!(body(MatrixState::Idle), ["Reading the pinned plan\u{2026}"]);
    assert_eq!(body(MatrixState::Loading), ["Reading the pinned plan\u{2026}"]);
    assert_eq!(body(MatrixState::NoPinnedPlan), ["No pinned plan."]);
    assert_eq!(body(MatrixState::NoRequirements), ["The pinned plan has no requirements matrix."]);
    assert_eq!(body(MatrixState::Unavailable), ["Pinned plan unavailable."]);
    let row = MatrixRow { req_id: "REQ-1".into(), text: "first".into(), tickets: 1, commands: 2, docs: 3 };
    let (heading, lines) = matrix_lines(&MatrixState::Ready(vec![row]));
    assert_eq!(heading, "Verification matrix (1 requirements)");
    assert_eq!(lines, ["REQ-1: first \u{2014} 1 ticket(s), 2 command(s), 3 doc(s)"]);
}

#[test]
fn a_section_nobody_opened_has_asked_for_nothing() {
    // Reads start only in `sync_swarm_reads`; until then every read is idle.
    let state = SwarmState::default();
    assert!(!state.started);
    assert_eq!(state.docs, Load::Idle);
    assert_eq!(state.headroom, Load::Idle);
    assert_eq!(state.matrix, MatrixState::Idle);
}
