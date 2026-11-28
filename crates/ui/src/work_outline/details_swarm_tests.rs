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
    };
    let headroom = QuotaHeadroom {
        providers: vec![
            ProviderHeadroom { harness: "codex".into(), windows: vec![window("5h", 0.2, None), window("Week", 0.1, Some(0.6))], ..Default::default() },
            ProviderHeadroom { harness: "antigravity".into(), estimated: Some(0.4), ..Default::default() },
            ProviderHeadroom { harness: "claude-code".into(), ..Default::default() },
        ],
    };
    let rows = quota_rows(&headroom, &[("codex".into(), 12_000)]);
    assert_eq!((rows[0].window.as_str(), rows[0].used, rows[0].tokens), ("Week", 0.6, Some(12_000)));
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

#[test]
fn token_counts_are_compact() {
    assert_eq!(compact_tokens(950), "950");
    assert_eq!(compact_tokens(12_300), "12.3k");
    assert_eq!(compact_tokens(2_500_000), "2.5M");
}
