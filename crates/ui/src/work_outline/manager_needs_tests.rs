use std::sync::Arc;

use chrono::{Duration, TimeZone, Utc};
use mast_proto::work_outline_user_actions::{UserActionKind, WAITING_DUE_TEXT_PREFIX};

use super::*;
use crate::work_outline::required_actions::fixture::snapshot;

fn space(id: &str, label: &str) -> SpaceSnapshot {
    SpaceSnapshot { space_id: id.into(), label: label.into(), snapshot: Arc::new(snapshot(id)) }
}

fn empty(id: &str, label: &str) -> SpaceSnapshot {
    let mut snap = snapshot(id);
    snap.user_action_requests.clear();
    snap.instruction_proposals.clear();
    SpaceSnapshot { space_id: id.into(), label: label.into(), snapshot: Arc::new(snap) }
}

#[test]
fn the_mast_manager_sees_every_space_and_other_chats_their_subtree() {
    assert_eq!(needs_scope(true, None, None), Some(RequestScope::Global), "with no item of its own");
    assert_eq!(needs_scope(true, Some(("s1", "item")), None), Some(RequestScope::Global), "never only its subtree");
    assert_eq!(needs_scope(true, None, Some("s2")), Some(RequestScope::Space("s2".into())));
    assert_eq!(
        needs_scope(false, Some(("s1", "item")), Some("s2")),
        Some(RequestScope::Subtree { space_id: "s1".into(), item_id: "item".into() }),
        "a filter never widens another chat's list"
    );
    assert_eq!(needs_scope(false, None, None), None);
}

#[test]
fn space_counts_match_the_global_count_and_skip_quiet_spaces() {
    let spaces = vec![space("s1", "Masts"), empty("s2", "PhotoPhind"), space("s3", "FiliaCare")];
    // Each fixture Space: two canonical open requests (a third is a folded
    // duplicate, a fourth resolved) and two pending proposals.
    let counts = space_counts(&spaces, &["s3", "s2"]);
    assert_eq!(
        counts,
        vec![
            SpaceCount { space_id: "s1".into(), label: "Masts".into(), count: 4 },
            SpaceCount { space_id: "s2".into(), label: "PhotoPhind".into(), count: 1 },
            SpaceCount { space_id: "s3".into(), label: "FiliaCare".into(), count: 5 },
        ]
    );
    let total: usize = counts.iter().map(|count| count.count).sum();
    assert_eq!(total, crate::work_outline::required_actions::needs_you_count(&spaces, 2));
    assert!(space_counts(&[empty("s2", "PhotoPhind")], &[]).is_empty());
}

#[test]
fn a_stale_filter_falls_back_to_all_spaces() {
    let counts = space_counts(&[space("s1", "Masts")], &[]);
    assert_eq!(effective_filter(Some("s1"), &counts), Some("s1"));
    assert_eq!(effective_filter(Some("gone"), &counts), None);
    assert_eq!(effective_filter(None, &counts), None);
    assert_eq!(scope_note(None, &counts), "All Spaces");
    assert_eq!(scope_note(Some("s1"), &counts), "Masts \u{b7} of 4 in all Spaces");
}

#[test]
fn one_banner_per_offline_host_with_its_entries() {
    let counts = vec![
        SpaceCount { space_id: "a".into(), label: "A".into(), count: 2 },
        SpaceCount { space_id: "b".into(), label: "B".into(), count: 3 },
        SpaceCount { space_id: "c".into(), label: "C".into(), count: 1 },
        SpaceCount { space_id: "orphan".into(), label: "O".into(), count: 9 },
    ];
    let seen = Utc.with_ymd_and_hms(2026, 12, 4, 9, 0, 0).unwrap();
    let hosts = offline_hosts(
        &counts,
        |space| match space {
            "a" | "b" => Some("desktop".into()),
            "c" => Some("laptop".into()),
            _ => None,
        },
        |device| {
            Some(HostDevice {
                name: if device == "desktop" { "Desktop".into() } else { "Laptop".into() },
                online: device == "laptop",
                last_seen: Some(seen),
            })
        },
    );
    assert_eq!(
        hosts,
        vec![OfflineHost { device_id: "desktop".into(), name: "Desktop".into(), last_seen: Some(seen), entries: 5 }]
    );
    assert_eq!(
        offline_banner(&hosts[0], seen + Duration::minutes(12)),
        "Desktop is offline (last seen 12m ago). 5 entries from Spaces it hosts may be out of date. \
         Answers you give now are saved and reach it when it reconnects."
    );
    let one = OfflineHost { entries: 1, last_seen: None, ..hosts[0].clone() };
    assert!(offline_banner(&one, seen).starts_with("Desktop is offline. 1 entry from a Space it hosts"));
}

#[test]
fn due_waiting_items_read_due_and_handoffs_read_ready() {
    let due = format!("{WAITING_DUE_TEXT_PREFIX}check results");
    assert_eq!(kind_label(UserActionKind::Notice, true, &due), "Due");
    assert_eq!(kind_label(UserActionKind::Notice, false, &due), "Notice", "only the engine's notice");
    assert_eq!(kind_label(UserActionKind::Handoff, false, "Ready to merge: x"), "Ready");
    assert_eq!(kind_label(UserActionKind::Ask, false, "?"), "Ask");
}
