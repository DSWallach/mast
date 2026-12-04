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
    DirectiveApproval { by: user(), at, text: None, supersedes: None, lapse_set: false }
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

// ── copy retirement (IS-T4) ─────────────────────────────────────────────

fn superseding(id: &str, seq: u32, created_at: i64, targets: &[&str]) -> DirectiveRecord {
    let mut r = record(id, seq, created_at, cited());
    r.supersedes = targets.iter().map(|t| (*t).to_owned()).collect();
    r
}

fn target_of(views: &[DirectiveView], id: &str, now: i64) -> Option<RetireTarget> {
    let view = views.iter().find(|v| v.id == id).unwrap();
    retire_target(views, view, now)
}

#[test]
fn an_approved_directive_replaced_by_a_user_cited_one_retires_its_copies_to_the_replacement() {
    let mut old = record("old", 1, 0, agent_source());
    old.approval = Some(approval(1));
    let new = superseding("new", 2, 10, &["old"]);
    let views = resolve(&[old, new], 20);
    let target = target_of(&views, "old", 20).expect("retired");
    assert_eq!(target.terminal_id.as_deref(), Some("new"));
    assert_eq!(target.terminal_state, Some(TerminalState::InForce));
    assert_eq!(target.labels, vec!["D-2".to_owned()]);
    assert_eq!(target.text, "text of new");
    assert!(target_of(&views, "new", 20).is_none(), "the replacement applies");
}

#[test]
fn an_agent_only_directive_that_expires_never_retires_a_copy() {
    // A7: `expiresWhen: At{at: 1}` on an unreviewed agent proposal resolves expired.
    let mut agent = record("a", 1, 0, agent_source());
    agent.expires_when = Some(DirectiveExpiry::At { at: 1 });
    let views = resolve(&[agent], 10 * HOUR);
    assert!(matches!(status_of(&views, "a"), DirectiveStatus::Expired { .. }));
    assert!(!views[0].ever_in_force());
    assert!(target_of(&views, "a", 10 * HOUR).is_none());
}

#[test]
fn an_agent_created_directive_a_user_message_supersedes_is_not_ever_in_force() {
    // A8: an agent controls D-a's text and a real user message cites D-b over it.
    let agent_text = record("a", 1, 0, agent_source());
    let replacement = superseding("b", 2, 10, &["a"]);
    let views = resolve(&[agent_text, replacement], 20);
    assert!(matches!(status_of(&views, "a"), DirectiveStatus::Superseded { .. }));
    assert!(target_of(&views, "a", 20).is_none());

    // The same chain with the target imported retires normally.
    let imported = record("i", 1, 0, DirectiveSource::Import { locator: "projectMemory:PM-007".into() });
    let replacement = superseding("b", 2, 10, &["i"]);
    let views = resolve(&[imported, replacement], 20);
    assert!(target_of(&views, "i", 20).is_some());
}

#[test]
fn an_at_expiry_counts_only_after_the_clock_skew_margin() {
    let mut cited_rule = record("a", 1, 0, cited());
    cited_rule.expires_when = Some(DirectiveExpiry::At { at: HOUR });
    let at = |now| target_of(&resolve(std::slice::from_ref(&cited_rule), now), "a", now);
    assert!(at(HOUR + 1).is_none(), "expired, but inside the margin");
    assert!(at(HOUR + limits::EXPIRY_MARGIN_MS - 1).is_none());
    let target = at(HOUR + limits::EXPIRY_MARGIN_MS).expect("past the margin");
    assert_eq!(target.terminal_id, None);
    assert_eq!(target.text, EXPIRY_TIME_REASON);
}

#[test]
fn chains_and_diamonds_end_at_the_earliest_created_terminal() {
    let mut d7 = record("d7", 7, 0, agent_source());
    d7.approval = Some(approval(1));
    let d9 = superseding("d9", 9, 10, &["d7"]);
    let d12 = superseding("d12", 12, 20, &["d9"]);
    let views = resolve(&[d7.clone(), d9.clone(), d12], 30);
    let target = target_of(&views, "d7", 30).unwrap();
    assert_eq!(target.terminal_id.as_deref(), Some("d12"), "through D-9 to D-12");

    // A diamond: two directives replace D-7 and both stay in force.
    let d10 = superseding("d10", 10, 15, &["d7"]);
    let views = resolve(&[d7, d9, d10], 30);
    let target = target_of(&views, "d7", 30).unwrap();
    assert_eq!(target.terminal_id.as_deref(), Some("d9"), "the earliest created");
    assert_eq!(target.labels, vec!["D-10".to_owned(), "D-9".to_owned()]);
}

#[test]
fn an_expired_replacement_does_not_restore_the_old_rule() {
    let mut old = record("old", 1, 0, agent_source());
    old.approval = Some(approval(1));
    let mut new = superseding("new", 2, 10, &["old"]);
    new.expires_when = Some(DirectiveExpiry::At { at: 100 });
    let views = resolve(&[old, new], 1000);
    assert!(matches!(status_of(&views, "new"), DirectiveStatus::Expired { .. }));
    let target = target_of(&views, "old", 1000).unwrap();
    assert_eq!(target.terminal_state, Some(TerminalState::Expired));
}

#[test]
fn a_rejected_provisional_replacement_puts_the_old_rule_back() {
    let mut old = record("old", 1, 0, agent_source());
    old.approval = Some(approval(1));
    let mut new = superseding("new", 2, 10, &["old"]);
    assert!(target_of(&resolve(&[old.clone(), new.clone()], 20), "old", 20).is_some());
    new.rejection = Some(mark(30, "wrong"));
    assert!(target_of(&resolve(&[old, new], 40), "old", 40).is_none());
}

#[test]
fn copies_read_their_state_from_the_directive_and_the_retirement() {
    let mut old = record("old", 1, 0, agent_source());
    old.approval = Some(approval(1));
    let new = superseding("new", 2, 10, &["old"]);
    let copy = |retirement: Option<CopyRetirement>| DirectiveCopy {
        id: "c1".into(),
        directive_id: "old".into(),
        kind: DirectiveCopyKind::ClaudeMemory,
        locator: "/m.md".into(),
        device_id: Some("dev-a".into()),
        hash: None,
        retired_at: None,
        retirement,
        state: CopyState::default(),
        recorded_by: None,
        recorded_at: 1,
    };
    let retired = CopyRetirement {
        at: 25,
        by_device_id: "dev-a".into(),
        outcome: RetirementOutcome::Retired,
        reason: None,
        terminal_id: Some("new".into()),
        terminal_state: Some(TerminalState::InForce),
        op_id: "op".into(),
    };
    let state = |copies: Vec<DirectiveCopy>, records: &[DirectiveRecord]| {
        let views = resolve_directives(records, &copies, &BTreeSet::new(), 30);
        views.into_iter().find(|v| v.id == "old").unwrap().copies[0].state.clone()
    };
    let both = [old.clone(), new];
    assert_eq!(state(vec![copy(None)], &both).kind, CopyStateKind::Pending);
    assert_eq!(state(vec![copy(None)], &both).device_id.as_deref(), Some("dev-a"));
    assert_eq!(state(vec![copy(Some(retired.clone()))], &both).kind, CopyStateKind::Retired);
    let owed = CopyRetirement { outcome: RetirementOutcome::Owed, ..retired.clone() };
    assert_eq!(state(vec![copy(Some(owed))], &both).kind, CopyStateKind::Owed);
    let refused = CopyRetirement { outcome: RetirementOutcome::Refused, ..retired.clone() };
    assert_eq!(state(vec![copy(Some(refused))], &both).kind, CopyStateKind::Refused);
    // The directive applies again: a retired copy is waiting to be restored.
    assert_eq!(state(vec![copy(Some(retired))], &[old]).kind, CopyStateKind::Pending);
    assert_eq!(state(vec![copy(None)], &[record("old", 1, 0, agent_source())]).kind, CopyStateKind::Active);
}

#[test]
fn unknown_retirement_values_read_leniently() {
    let r: CopyRetirement = serde_json::from_value(serde_json::json!({
        "outcome": "somethingNew", "terminalState": "elsewhere", "at": 1
    }))
    .unwrap();
    assert_eq!(r.outcome, RetirementOutcome::Unknown);
    assert_eq!(r.terminal_state, Some(TerminalState::Unknown));
    let state: CopyState = serde_json::from_value(serde_json::json!({"kind": "later"})).unwrap();
    assert_eq!(state.kind, CopyStateKind::Unknown);
}

#[test]
fn an_old_list_reply_decodes_without_an_approved_base() {
    let old: ListDirectivesReply = serde_json::from_value(serde_json::json!({"directives": []})).unwrap();
    assert_eq!(old.approved_base, None);
    assert!(serde_json::to_value(&old).unwrap().get("approvedBase").is_none());
    let reply: ListDirectivesReply = serde_json::from_value(serde_json::json!({
        "directives": [],
        "approvedBase": {"revisionId": "r-7", "generation": 7, "approvedAt": 1_700_000_000_000_i64}
    }))
    .unwrap();
    assert_eq!(
        reply.approved_base,
        Some(ApprovedBase { revision_id: "r-7".into(), generation: 7, approved_at: 1_700_000_000_000 })
    );
    assert_eq!(serde_json::to_value(&reply).unwrap()["approvedBase"]["generation"], 7);
}

#[test]
fn the_card_keys_and_fact_labels_are_pinned() {
    assert_eq!(DIRECTIVE_CARD_KEY_PREFIX, "directives:");
    assert_eq!(DIRECTIVE_AUTOCONFIRM_NOTICE_PREFIX, "directive-autoconfirm:");
    assert_eq!(DIRECTIVE_LAPSED_NOTICE_PREFIX, "directive-lapsed:");
    assert_eq!(
        [CARD_FACT_NEW, CARD_FACT_DROPPED, CARD_FACT_CHANGED, CARD_FACT_AGENT_PROPOSALS, CARD_FACT_AUTO_CONFIRMS_AT],
        ["New", "Dropped", "Changed", "Agent proposals", "Auto-confirms at"]
    );
}
