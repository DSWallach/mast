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
fn matrix_summary_counts_verified_rows() {
    let row = |verified| MatrixRow { req_id: "REQ-1".into(), verified, evidence: String::new() };
    assert_eq!(matrix_summary(&[row(true), row(false), row(true)]), (2, 3));
    assert_eq!(matrix_summary(&[]), (0, 0));
}

#[test]
fn token_counts_are_compact() {
    assert_eq!(compact_tokens(950), "950");
    assert_eq!(compact_tokens(12_300), "12.3k");
    assert_eq!(compact_tokens(2_500_000), "2.5M");
}
