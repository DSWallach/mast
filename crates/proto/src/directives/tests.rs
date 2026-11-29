use super::*;
use crate::work_outline::WorkOutlineActorKind;

const HOUR: i64 = 60 * 60 * 1000;

fn user() -> WorkOutlineActor {
    WorkOutlineActor {
        kind: WorkOutlineActorKind::User,
        device_id: "dev-a".into(),
        ..Default::default()
    }
}

fn record(id: &str, seq: u32, created_at: i64, source: DirectiveSource) -> DirectiveRecord {
    DirectiveRecord {
        id: id.into(),
        space_id: "space".into(),
        seq,
        scope: DirectiveScope::space_root(),
        text: format!("text of {id}"),
        source,
        created_at,
        ..Default::default()
    }
}

fn agent_source() -> DirectiveSource {
    DirectiveSource::Agent { chat_id: "chat".into() }
}

fn cited() -> DirectiveSource {
    DirectiveSource::UserMessage {
        chat_id: "chat".into(),
        message_id: "m1".into(),
        excerpt: "instead".into(),
        content_hash: text_hash("instead"),
    }
}

fn approval(at: i64) -> DirectiveApproval {
    DirectiveApproval { by: user(), at, text: None, supersedes: None }
}

fn mark(at: i64, reason: &str) -> DirectiveMark {
    DirectiveMark { by: user(), at, reason: Some(reason.into()) }
}

fn resolve(records: &[DirectiveRecord], now: i64) -> Vec<DirectiveView> {
    resolve_directives(records, &[], &BTreeSet::new(), now)
}

fn status_of<'a>(views: &'a [DirectiveView], id: &str) -> &'a DirectiveStatus {
    &views.iter().find(|v| v.id == id).unwrap().status
}

#[test]
fn an_approval_beats_a_concurrent_rejection() {
    let mut pending = record("a", 1, 0, agent_source());
    pending.approval = Some(approval(10));
    pending.rejection = Some(mark(11, "no"));
    let mut provisional = record("b", 2, 0, cited());
    provisional.approval = Some(approval(20));
    provisional.rejection = Some(mark(19, "no"));
    let views = resolve(&[pending, provisional], 30);
    assert_eq!(status_of(&views, "a"), &DirectiveStatus::Active);
    assert_eq!(status_of(&views, "b"), &DirectiveStatus::Active);
    assert!(views.iter().all(|v| !v.provisional), "approval confirms");
}

#[test]
fn a_verified_user_source_is_provisional_then_confirms_after_a_day() {
    let records = [record("a", 1, 0, cited())];
    let early = resolve(&records, 23 * HOUR);
    assert_eq!(early[0].status, DirectiveStatus::Active);
    assert!(early[0].provisional);
    assert_eq!(early[0].auto_confirmed_at, None);
    let late = resolve(&records, 24 * HOUR);
    assert_eq!(late[0].status, DirectiveStatus::Active);
    assert!(!late[0].provisional);
    assert_eq!(late[0].auto_confirmed_at, Some(24 * HOUR));
}

#[test]
fn an_agent_proposal_is_never_in_force_and_lapses_after_seven_days() {
    let records = [record("a", 1, 0, agent_source())];
    assert_eq!(resolve(&records, 6 * 24 * HOUR)[0].status, DirectiveStatus::Proposed);
    assert_eq!(
        resolve(&records, 7 * 24 * HOUR)[0].status,
        DirectiveStatus::Rejected { reason: Some(UNREVIEWED_REASON.into()) }
    );
    let mut approved_late = records[0].clone();
    approved_late.approval = Some(approval(8 * 24 * HOUR));
    assert_eq!(resolve(&[approved_late], 9 * 24 * HOUR)[0].status, DirectiveStatus::Active);
}

#[test]
fn a_provisional_supersession_retires_its_target_until_rejected() {
    let mut old = record("d7", 7, 0, agent_source());
    old.approval = Some(approval(1));
    let mut new = record("d3", 3, 100, cited());
    new.supersedes = vec!["d7".into()];
    let views = resolve(&[old.clone(), new.clone()], 200);
    assert_eq!(
        status_of(&views, "d7"),
        &DirectiveStatus::Superseded { by: vec!["d3".into()], at: 100 }
    );
    assert!(views.iter().find(|v| v.id == "d3").unwrap().provisional);

    new.rejection = Some(mark(150, "wrong"));
    let views = resolve(&[old, new], 200);
    assert_eq!(status_of(&views, "d7"), &DirectiveStatus::Active, "rejecting the source reverts");
}

#[test]
fn an_unapproved_agent_supersession_has_no_effect() {
    let mut old = record("d7", 7, 0, agent_source());
    old.approval = Some(approval(1));
    let mut new = record("d3", 3, 100, agent_source());
    new.supersedes = vec!["d7".into()];
    let views = resolve(&[old, new.clone()], 200);
    assert_eq!(status_of(&views, "d7"), &DirectiveStatus::Active);
    assert_eq!(status_of(&views, "d3"), &DirectiveStatus::Proposed);

    new.approval = Some(approval(300));
    let mut old = record("d7", 7, 0, agent_source());
    old.approval = Some(approval(1));
    let views = resolve(&[old, new], 400);
    assert_eq!(
        status_of(&views, "d7"),
        &DirectiveStatus::Superseded { by: vec!["d3".into()], at: 300 }
    );
}

#[test]
fn an_expired_source_does_not_revive_its_target() {
    let mut old = record("d7", 7, 0, agent_source());
    old.approval = Some(approval(1));
    let mut new = record("d3", 3, 100, cited());
    new.supersedes = vec!["d7".into()];
    new.expiry = Some(mark(150, "landed"));
    let views = resolve(&[old, new], 200);
    assert_eq!(status_of(&views, "d3"), &DirectiveStatus::Expired { reason: "landed".into() });
    assert!(matches!(status_of(&views, "d7"), DirectiveStatus::Superseded { .. }));
}

#[test]
fn approval_links_replace_proposed_links() {
    let mut a = record("a", 1, 0, agent_source());
    a.approval = Some(approval(1));
    let mut b = record("b", 2, 0, agent_source());
    b.approval = Some(approval(1));
    let mut c = record("c", 3, 10, agent_source());
    c.supersedes = vec!["a".into()];
    c.approval = Some(DirectiveApproval { supersedes: Some(vec!["b".into()]), ..approval(20) });
    let views = resolve(&[a, b, c], 30);
    assert_eq!(status_of(&views, "a"), &DirectiveStatus::Active);
    assert!(matches!(status_of(&views, "b"), DirectiveStatus::Superseded { .. }));
}

#[test]
fn a_cycle_from_concurrent_edits_keeps_only_the_older_link() {
    // Peer 1 approved a → b; peer 2 approved b → a. After sync the older
    // source's link wins on every device.
    let mut a = record("a", 1, 10, agent_source());
    a.approval = Some(DirectiveApproval { supersedes: Some(vec!["b".into()]), ..approval(30) });
    let mut b = record("b", 2, 20, agent_source());
    b.approval = Some(DirectiveApproval { supersedes: Some(vec!["a".into()]), ..approval(31) });
    for records in [vec![a.clone(), b.clone()], vec![b, a]] {
        let views = resolve(&records, 40);
        assert_eq!(status_of(&views, "a"), &DirectiveStatus::Active);
        assert!(matches!(status_of(&views, "b"), DirectiveStatus::Superseded { .. }));
    }
}

#[test]
fn the_write_time_cycle_check_refuses_self_links_and_cycles() {
    let mut a = record("a", 1, 0, agent_source());
    a.approval = Some(approval(1));
    let mut b = record("b", 2, 1, agent_source());
    b.supersedes = vec!["a".into()];
    b.approval = Some(approval(2));
    let records = [a, b];
    assert_eq!(
        supersedes_cycle(&records, &[("c".into(), "c".into())], 5),
        Some(("c".into(), "c".into()))
    );
    assert_eq!(
        supersedes_cycle(&records, &[("a".into(), "b".into())], 5),
        Some(("a".into(), "b".into()))
    );
    assert_eq!(supersedes_cycle(&records, &[("c".into(), "b".into())], 5), None);
    // Replacing b's own links removes the old edge first.
    assert_eq!(supersedes_cycle(&records, &[("b".into(), "c".into())], 5), None);
}

#[test]
fn a_rejected_directive_links_do_not_count_toward_cycles() {
    let mut a = record("a", 1, 0, agent_source());
    a.supersedes = vec!["b".into()];
    a.rejection = Some(mark(1, "no"));
    let b = record("b", 2, 0, agent_source());
    assert_eq!(supersedes_cycle(&[a, b], &[("b".into(), "a".into())], 5), None);
}

#[test]
fn expires_when_item_completed_and_at_retire_a_directive() {
    let mut on_item = record("a", 1, 0, agent_source());
    on_item.approval = Some(approval(1));
    on_item.expires_when = Some(DirectiveExpiry::ItemCompleted { work_item_id: "item".into() });
    let mut timed = record("b", 2, 0, cited());
    timed.expires_when = Some(DirectiveExpiry::At { at: 50 });
    let records = [on_item, timed];
    let before = resolve_directives(&records, &[], &BTreeSet::new(), 10);
    assert!(before.iter().all(DirectiveView::in_force));
    let completed = BTreeSet::from(["item".to_owned()]);
    let after = resolve_directives(&records, &[], &completed, 60);
    assert!(matches!(status_of(&after, "a"), DirectiveStatus::Expired { reason } if reason.contains("item")));
    assert!(matches!(status_of(&after, "b"), DirectiveStatus::Expired { .. }));
}

#[test]
fn colliding_sequence_numbers_get_distinct_labels() {
    let first = record("aaaa1111", 4, 10, agent_source());
    let second = record("bbbb2222", 4, 20, agent_source());
    let views = resolve(&[second, first], 30);
    assert_eq!(views[0].label, "D-4");
    assert_eq!(views[1].label, "D-4.bbbb");
    assert!(find_directive(&views, "d-4").is_ok_and(|v| v.id == "aaaa1111"));
    assert!(find_directive(&views, "D-4.bbbb").is_ok_and(|v| v.id == "bbbb2222"));
    assert_eq!(find_directive(&views, "D-9").unwrap_err(), Vec::<String>::new());
}

#[test]
fn unknown_enums_from_a_newer_peer_read_leniently() {
    let row = serde_json::json!({
        "id": "x",
        "kind": "mandate",
        "scope": { "scope": "galaxy" },
        "source": { "kind": "oracle", "who": "?" },
        "expiresWhen": { "kind": "onFullMoon" },
        "text": "t",
        "createdAt": 1
    });
    let record: DirectiveRecord = serde_json::from_value(row).unwrap();
    assert_eq!(record.kind, DirectiveKind::Unknown);
    assert_eq!(record.scope.scope, DirectiveScopeKind::Unknown);
    let missing: DirectiveRecord = serde_json::from_value(serde_json::json!({"id": "y"})).unwrap();
    assert_eq!(missing.scope.scope, DirectiveScopeKind::Unknown, "a missing scope applies nowhere");
    assert_eq!(record.source, DirectiveSource::Unknown);
    assert_eq!(record.expires_when, Some(DirectiveExpiry::Unknown));
    let status: DirectiveStatus = serde_json::from_value(serde_json::json!({"state": "paused"})).unwrap();
    assert_eq!(status, DirectiveStatus::Proposed);
    let copy: DirectiveCopy =
        serde_json::from_value(serde_json::json!({"id": "c", "kind": "hologram"})).unwrap();
    assert_eq!(copy.kind, DirectiveCopyKind::Unknown);
    let state: DirectiveEntryState = serde_json::from_value(serde_json::json!("later")).unwrap();
    assert_eq!(state, DirectiveEntryState::Unknown);
    let action: DirectiveDecisionAction = serde_json::from_value(serde_json::json!("veto")).unwrap();
    assert_eq!(action, DirectiveDecisionAction::Unknown);
    // An unknown source is treated like an agent's: never in force unreviewed.
    let views = resolve(&[record], 2);
    assert_eq!(views[0].status, DirectiveStatus::Proposed);
}

#[test]
fn source_and_status_round_trip_in_camel_case() {
    let source = cited();
    let value = serde_json::to_value(&source).unwrap();
    assert_eq!(value["kind"], "userMessage");
    assert_eq!(value["messageId"], "m1");
    assert_eq!(value["contentHash"], text_hash("instead"));
    assert_eq!(serde_json::from_value::<DirectiveSource>(value).unwrap(), source);
    let status = DirectiveStatus::Superseded { by: vec!["d3".into()], at: 5 };
    let value = serde_json::to_value(&status).unwrap();
    assert_eq!(value, serde_json::json!({"state": "superseded", "by": ["d3"], "at": 5}));
    assert_eq!(serde_json::to_value(DirectiveSource::User {}).unwrap(), serde_json::json!({"kind": "user"}));
}

#[test]
fn set_diffs_report_added_dropped_changed_and_carried() {
    let mut keep = record("keep", 1, 0, agent_source());
    keep.approval = Some(approval(1));
    let mut edit = record("edit", 2, 0, agent_source());
    edit.approval = Some(approval(1));
    let mut gone = record("gone", 3, 0, agent_source());
    gone.approval = Some(approval(1));
    let base_views = resolve(&[keep.clone(), edit.clone(), gone.clone()], 5);
    let base = current_entries(&base_views, None);
    assert_eq!(base.len(), 3);

    edit.approval = Some(DirectiveApproval { text: Some("new wording".into()), ..approval(6) });
    let mut new = record("new", 4, 6, cited());
    new.supersedes = vec!["gone".into()];
    let views = resolve(&[keep, edit, gone, new], 10);
    let target = current_entries(&views, None);
    let diff = diff_sets(&base, &target, &views);
    assert_eq!(diff.carried, vec!["keep".to_owned()]);
    assert_eq!(diff.added, vec!["new".to_owned()]);
    assert_eq!(diff.dropped.len(), 1);
    assert_eq!(diff.dropped[0].id, "gone");
    assert!(matches!(diff.dropped[0].status, DirectiveStatus::Superseded { .. }));
    assert_eq!(diff.changed.len(), 1);
    assert_eq!(diff.changed[0].old_text.as_deref(), Some("text of edit"));
    assert_eq!(diff.changed[0].new_text, "new wording");
    assert!(diff_sets(&target, &target, &views).is_empty());
    assert_eq!(set_hash(&target), set_hash(&target.iter().rev().cloned().collect::<Vec<_>>()));
}

#[test]
fn project_sets_hold_space_root_and_own_project_directives() {
    let mut root = record("root", 1, 0, agent_source());
    root.approval = Some(approval(1));
    let mut mine = record("mine", 2, 0, agent_source());
    mine.approval = Some(approval(1));
    mine.scope = DirectiveScope::work_item("p1");
    mine.project_item_id = Some("p1".into());
    let mut other = record("other", 3, 0, agent_source());
    other.approval = Some(approval(1));
    other.scope = DirectiveScope::work_item("p2");
    other.project_item_id = Some("p2".into());
    let views = resolve(&[root, mine, other], 5);
    let ids = |project: Option<&str>| {
        current_entries(&views, project).into_iter().map(|e| e.id).collect::<Vec<_>>()
    };
    assert_eq!(ids(Some("p1")), vec!["mine".to_owned(), "root".to_owned()]);
    assert_eq!(ids(None), vec!["root".to_owned()]);
}

#[test]
fn a_proposal_without_a_scope_targets_the_space_root() {
    let params: ProposeDirectiveParams =
        serde_json::from_value(serde_json::json!({"text": "t", "operationId": "op"})).unwrap();
    assert_eq!(params.scope, DirectiveScope::space_root());
}

#[test]
fn excerpts_match_across_whitespace_but_not_when_absent() {
    assert!(contains_excerpt("Instead of a/b/c,\n use  a–f.", "of a/b/c, use a–f"));
    assert!(!contains_excerpt("Instead of a/b/c", "a–f"));
    assert!(!contains_excerpt("anything", "   "));
}
