//! Ledger v2 resolution (T3): status and weight across kind, source,
//! approval and lapse; the override acceptance path; offered supersession and
//! Undo.

use super::*;
use crate::work_outline::WorkOutlineActorKind;

const HOUR: i64 = 60 * 60 * 1000;
const DAY: i64 = 24 * HOUR;
const T0: i64 = 1_700_000_000_000;

fn user() -> WorkOutlineActor {
    WorkOutlineActor { kind: WorkOutlineActorKind::User, device_id: "dev-a".into(), ..Default::default() }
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

fn import_source() -> DirectiveSource {
    DirectiveSource::Import { locator: "status:decisions:1".into() }
}

/// A v2 row as `proposeDirective` writes it: the default lapse is stored.
fn v2(id: &str, seq: u32, kind: DirectiveKind, source: DirectiveSource) -> DirectiveRecord {
    let scope = DirectiveScope::space_root();
    let approved = source.is_user_message();
    DirectiveRecord {
        id: id.into(),
        space_id: "space".into(),
        seq,
        kind,
        expires_when: Some(default_lapse(kind, &scope, approved, T0)),
        scope,
        text: format!("text of {id}"),
        source,
        created_at: T0,
        ledger_version: LEDGER_VERSION_2,
        overrides: (kind == DirectiveKind::Override)
            .then(|| DirectiveOverrides::Instruction { instruction_id: "ins-1".into() }),
        ..Default::default()
    }
}

/// Approve `record` at `at` the way the registry does: the approval and the
/// recomputed lapse land in one update.
fn approve(mut record: DirectiveRecord, at: i64) -> DirectiveRecord {
    record.approval = Some(DirectiveApproval { by: user(), at, text: None, supersedes: None });
    record.expires_when = Some(default_lapse(record.kind, &record.scope, true, at));
    record
}

fn resolve(records: &[DirectiveRecord], now: i64) -> Vec<DirectiveView> {
    resolve_directives(records, &[], &BTreeSet::new(), now)
}

fn one(record: &DirectiveRecord, now: i64) -> DirectiveView {
    resolve(std::slice::from_ref(record), now).remove(0)
}

#[derive(Clone, Copy, Debug)]
enum Src {
    Agent,
    Cited,
    Import,
}

#[derive(Clone, Copy, Debug)]
enum Review {
    None,
    Approved,
    Rejected,
}

#[test]
fn directive_v2_resolver_table() {
    use DirectiveKind::{Decision, Focus, Override, Task};
    use DirectiveWeight as W;
    // (kind, source, review, now offset) → (status, approved, weight)
    let active = DirectiveStatus::Active;
    let expired = || DirectiveStatus::Expired { reason: EXPIRY_TIME_REASON.into() };
    let rejected = DirectiveStatus::Rejected { reason: Some("no".into()) };
    #[rustfmt::skip]
    let rows: Vec<(DirectiveKind, Src, Review, i64, DirectiveStatus, bool, W)> = vec![
        // Agent and import rows are in force unapproved; never auto-rejected.
        (Decision, Src::Agent,  Review::None,     HOUR,        active.clone(),   false, W::Unapproved),
        (Focus,    Src::Agent,  Review::None,     6 * DAY,     active.clone(),   false, W::Unapproved),
        (Task,     Src::Import, Review::None,     HOUR,        active.clone(),   false, W::Unapproved),
        // ...until their stored lapse (creation + 7 days).
        (Decision, Src::Agent,  Review::None,     7 * DAY,     expired(),        false, W::None),
        // A verified user citation is approved at creation, no 24h window.
        (Decision, Src::Cited,  Review::None,     HOUR,        active.clone(),   true,  W::Approved),
        (Task,     Src::Cited,  Review::None,     2 * DAY,     active.clone(),   true,  W::Approved),
        (Focus,    Src::Cited,  Review::None,     7 * DAY,     expired(),        true,  W::None),
        // Approval by the register (at +3 days); the lapse restarts at approval.
        (Decision, Src::Agent,  Review::Approved, 8 * DAY,     active.clone(),   true,  W::Approved),
        (Decision, Src::Agent,  Review::Approved, 10 * DAY,    expired(),        true,  W::None),
        // Rejected rows are out of force.
        (Decision, Src::Agent,  Review::Rejected, HOUR,        rejected.clone(), false, W::None),
        (Decision, Src::Cited,  Review::Rejected, HOUR,        rejected.clone(), false, W::None),
        // Overrides: no effect unapproved; approved outranks instructions
        // until 24 hours after approval.
        (Override, Src::Agent,  Review::None,     HOUR,        active.clone(),   false, W::Inert),
        (Override, Src::Import, Review::None,     HOUR,        active.clone(),   false, W::Inert),
        (Override, Src::Cited,  Review::None,     HOUR,        active.clone(),   true,  W::Override),
        (Override, Src::Cited,  Review::None,     DAY,         expired(),        true,  W::None),
        (Override, Src::Agent,  Review::Approved, 3 * DAY + HOUR, active.clone(), true, W::Override),
        (Override, Src::Agent,  Review::Approved, 4 * DAY,     expired(),        true,  W::None),
        (Override, Src::Agent,  Review::Rejected, HOUR,        rejected.clone(), false, W::None),
    ];
    for (i, (kind, src, review, now, status, approved, weight)) in rows.into_iter().enumerate() {
        let source = match src {
            Src::Agent => agent_source(),
            Src::Cited => cited(),
            Src::Import => import_source(),
        };
        let mut record = v2("d", 1, kind, source);
        match review {
            Review::None => {}
            Review::Approved => record = approve(record, T0 + 3 * DAY),
            Review::Rejected => {
                record.rejection = Some(DirectiveMark { by: user(), at: T0 + 1, reason: Some("no".into()) })
            }
        }
        let view = one(&record, T0 + now);
        let case = format!("row {i}: {kind:?} {src:?} {review:?} at +{}h", now / HOUR);
        assert_eq!(view.status, status, "{case}");
        assert_eq!(view.approved, approved, "{case}");
        assert_eq!(view.weight, weight, "{case}");
        assert!(!view.provisional, "{case}: v2 rows are never provisional");
        assert_eq!(view.has_effect(), weight > W::Inert, "{case}");
        assert_eq!(view.unapproved(), view.in_force() && !approved, "{case}");
    }
}

#[test]
fn directive_weights_rank_override_over_instructions_over_approved_over_unapproved() {
    use DirectiveWeight as W;
    assert!(W::Override > W::Instruction);
    assert!(W::Instruction > W::Approved);
    assert!(W::Approved > W::Unapproved);
    assert!(W::Unapproved > W::Inert);
    assert!(W::Inert > W::None);
    assert!(W::Override.outranks_instructions());
    assert!(!W::Approved.outranks_instructions());
}

#[test]
fn directive_agent_override_has_no_effect_until_approved_then_lapses_after_24_hours() {
    let block = |views: &[DirectiveView]| {
        crate::directives_render::render_directive_block(views, None, &render_options()).map(|b| b.text)
    };
    let proposed = v2("o", 1, DirectiveKind::Override, agent_source());
    let views = resolve(std::slice::from_ref(&proposed), T0 + HOUR);
    assert_eq!(views[0].weight, DirectiveWeight::Inert);
    assert!(views[0].in_force() && !views[0].has_effect());
    assert!(override_for_instruction(&views, "ins-1").is_none());
    assert!(effective_overrides(&views).is_empty());
    // Nothing an agent reads: no block at all.
    assert_eq!(block(&views), None);

    let approved_at = T0 + 3 * HOUR;
    let approved = approve(proposed, approved_at);
    assert_eq!(approved.expires_when, Some(DirectiveExpiry::At { at: approved_at + DAY }));
    let views = resolve(std::slice::from_ref(&approved), approved_at + DAY - 1);
    assert_eq!(override_for_instruction(&views, "ins-1").map(|v| v.id.as_str()), Some("o"));
    assert!(override_for_instruction(&views, "ins-2").is_none());
    let text = block(&views).unwrap();
    let in_force = text.find("In force:").unwrap();
    assert!(text[in_force..].contains("text of o"), "{text}");

    let views = resolve(std::slice::from_ref(&approved), approved_at + DAY);
    assert!(matches!(views[0].status, DirectiveStatus::Expired { .. }));
    assert!(override_for_instruction(&views, "ins-1").is_none());
    let text = block(&views).unwrap();
    assert!(!text[..text.find("Retired").unwrap_or(text.len())].contains("text of o"), "{text}");
}

fn render_options() -> crate::directives_render::BlockOptions<'static> {
    crate::directives_render::BlockOptions { project_title: "p", ..Default::default() }
}

#[test]
fn directive_override_for_instruction_picks_the_newest() {
    let mut older = approve(v2("a", 1, DirectiveKind::Override, cited()), T0);
    let mut newer = approve(v2("b", 2, DirectiveKind::Override, cited()), T0 + HOUR);
    newer.created_at = T0 + HOUR;
    older.text = "older".into();
    let views = resolve(&[older, newer], T0 + 2 * HOUR);
    assert_eq!(effective_overrides(&views).len(), 2);
    assert_eq!(override_for_instruction(&views, "ins-1").map(|v| v.id.as_str()), Some("b"));
}

#[test]
fn directive_default_lapse_by_kind_and_scope() {
    let root = DirectiveScope::space_root();
    let item = DirectiveScope::work_item("item-1");
    assert_eq!(
        default_lapse(DirectiveKind::Decision, &item, true, T0),
        DirectiveExpiry::ItemCompleted { work_item_id: "item-1".into() }
    );
    assert_eq!(default_lapse(DirectiveKind::Focus, &root, false, T0), DirectiveExpiry::At { at: T0 + 7 * DAY });
    assert_eq!(default_lapse(DirectiveKind::Task, &root, true, T0), DirectiveExpiry::At { at: T0 + 7 * DAY });
    assert_eq!(default_lapse(DirectiveKind::Override, &root, true, T0), DirectiveExpiry::At { at: T0 + DAY });
    assert_eq!(default_lapse(DirectiveKind::Override, &item, true, T0), DirectiveExpiry::At { at: T0 + DAY });
    assert_eq!(default_lapse(DirectiveKind::Override, &root, false, T0), DirectiveExpiry::At { at: T0 + 7 * DAY });
    assert_eq!(renewed_lapse(DirectiveKind::Decision, T0), T0 + 7 * DAY);
    assert_eq!(renewed_lapse(DirectiveKind::Override, T0), T0 + DAY);
}

#[test]
fn directive_item_scoped_row_lapses_when_the_item_completes() {
    let mut record = v2("d", 1, DirectiveKind::Task, cited());
    record.scope = DirectiveScope::work_item("item-1");
    record.expires_when = Some(default_lapse(record.kind, &record.scope, true, T0));
    let open = resolve_directives(std::slice::from_ref(&record), &[], &BTreeSet::new(), T0 + 30 * DAY);
    assert_eq!(open[0].status, DirectiveStatus::Active, "no time lapse for an item-scoped row");
    let done = BTreeSet::from(["item-1".to_owned()]);
    let closed = resolve_directives(std::slice::from_ref(&record), &[], &done, T0 + HOUR);
    assert!(matches!(closed[0].status, DirectiveStatus::Expired { .. }));
}

#[test]
fn directive_unapproved_replacement_does_not_supersede_until_approved() {
    let old = approve(v2("old", 1, DirectiveKind::Decision, agent_source()), T0);
    let mut new = v2("new", 2, DirectiveKind::Decision, agent_source());
    new.created_at = T0 + HOUR;
    new.supersedes = vec!["old".into()];
    let views = resolve(&[old.clone(), new.clone()], T0 + 2 * HOUR);
    assert_eq!(views[0].status, DirectiveStatus::Active, "an unapproved link does nothing");
    assert_eq!(views[1].weight, DirectiveWeight::Unapproved);

    let new = approve(new, T0 + 2 * HOUR);
    let views = resolve(&[old, new], T0 + 3 * HOUR);
    assert!(matches!(&views[0].status, DirectiveStatus::Superseded { by, .. } if by == &vec!["new".to_owned()]));
}

#[test]
fn directive_topic_match_is_offered_never_applied() {
    let mut old = approve(v2("old", 1, DirectiveKind::Decision, agent_source()), T0);
    old.topic = "cargo.slots".into();
    let mut new = v2("new", 2, DirectiveKind::Decision, cited());
    new.created_at = T0 + HOUR;
    new.topic = "cargo.slots".into();
    let mut other = v2("other", 3, DirectiveKind::Decision, cited());
    other.created_at = T0 + HOUR;
    other.topic = "cargo.jobs".into();
    let views = resolve(&[old, new, other], T0 + 2 * HOUR);
    assert_eq!(views[0].status, DirectiveStatus::Active, "the older row stays in force");
    assert_eq!(views[1].offered_supersedes, vec!["old".to_owned()]);
    assert!(views[2].offered_supersedes.is_empty());
    assert!(views[0].offered_supersedes.is_empty(), "only a newer row offers");
}

#[test]
fn directive_user_cited_row_is_undoable_until_seen() {
    let old = approve(v2("old", 1, DirectiveKind::Decision, agent_source()), T0);
    let mut new = v2("new", 2, DirectiveKind::Decision, cited());
    new.created_at = T0 + HOUR;
    new.supersedes = vec!["old".into()];
    let views = resolve(&[old.clone(), new.clone()], T0 + 2 * HOUR);
    assert!(views[1].undoable && views[1].approved);
    assert!(matches!(views[0].status, DirectiveStatus::Superseded { .. }));

    // Undo (reject while undoable) restores what it replaced.
    let mut undone = new.clone();
    undone.rejection = Some(DirectiveMark { by: user(), at: T0 + 2 * HOUR, reason: None });
    let views = resolve(&[old.clone(), undone], T0 + 3 * HOUR);
    assert_eq!(views[0].status, DirectiveStatus::Active);

    // Once seen, it is no longer undoable.
    let mut seen = new;
    seen.seen = Some(DirectiveMark { by: user(), at: T0 + 2 * HOUR, reason: None });
    let views = resolve(&[old, seen], T0 + 3 * HOUR);
    assert!(!views[1].undoable);
    assert_eq!(views[1].updated_at, T0 + 2 * HOUR);
}

#[test]
fn directive_legacy_rows_keep_their_semantics() {
    // No ledgerVersion: a cited row is provisional for 24 hours; an agent row
    // is proposed and reads rejected (unreviewed) after 7 days.
    let mut cited_row = v2("c", 1, DirectiveKind::Rule, cited());
    cited_row.ledger_version = 0;
    cited_row.expires_when = None;
    let view = one(&cited_row, T0 + HOUR);
    assert!(view.provisional && !view.approved && !view.unapproved() && !view.undoable);
    assert_eq!(view.entry_state(), Some(DirectiveEntryState::Provisional));
    let mut agent_row = cited_row.clone();
    agent_row.source = agent_source();
    assert_eq!(one(&agent_row, T0 + HOUR).status, DirectiveStatus::Proposed);
    assert!(matches!(one(&agent_row, T0 + 8 * DAY).status, DirectiveStatus::Rejected { .. }));
}

#[test]
fn directive_kinds_proposable_and_legacy() {
    for name in ["focus", "task", "override", "decision"] {
        let kind = DirectiveKind::parse_proposable(name).unwrap();
        assert_eq!(kind.as_str(), name);
        assert!(kind.is_proposable() && !kind.is_legacy());
    }
    for name in ["rule", "preference", "bogus"] {
        assert!(DirectiveKind::parse_proposable(name).is_none(), "{name}");
    }
    assert!(DirectiveKind::Rule.is_legacy() && DirectiveKind::Preference.is_legacy());
    let rule: DirectiveKind = serde_json::from_str("\"rule\"").unwrap();
    assert_eq!(rule, DirectiveKind::Rule, "legacy kinds still read");
    let unknown: DirectiveKind = serde_json::from_str("\"someday\"").unwrap();
    assert_eq!(unknown, DirectiveKind::Unknown);
}

#[test]
fn directive_overrides_round_trip() {
    let by_id = DirectiveOverrides::Instruction { instruction_id: "ins-1".into() };
    let json = serde_json::to_value(&by_id).unwrap();
    assert_eq!(json, serde_json::json!({"kind": "instruction", "instructionId": "ins-1"}));
    let text = DirectiveOverrides::Text { scope: DirectiveScope::space_root(), quote: "no builds".into() };
    let back: DirectiveOverrides = serde_json::from_value(serde_json::to_value(&text).unwrap()).unwrap();
    assert_eq!(back, text);
    let newer: DirectiveOverrides = serde_json::from_value(serde_json::json!({"kind": "glob"})).unwrap();
    assert_eq!(newer, DirectiveOverrides::Unknown);
}

#[test]
fn directive_undoable_row_awaits_review_until_seen_or_approved() {
    let cited_row = v2("c", 1, DirectiveKind::Decision, cited());
    let view = one(&cited_row, T0 + HOUR);
    assert!(view.undoable && view.approved);
    assert!(view.awaits_review(), "an undoable row is on the card");

    let mut seen = cited_row.clone();
    seen.seen = Some(DirectiveMark { by: user(), at: T0 + HOUR, reason: None });
    assert!(!one(&seen, T0 + 2 * HOUR).awaits_review());

    // Accepting writes an approval, which closes the undo window.
    let accepted = approve(cited_row, T0 + HOUR);
    let view = one(&accepted, T0 + 2 * HOUR);
    assert!(!view.undoable && !view.awaits_review());
}

#[test]
fn directive_unapproved_override_is_not_rendered_in_force() {
    use crate::directives_render::{BlockOptions, render_directive_block};
    let mut decision = approve(v2("d", 1, DirectiveKind::Decision, agent_source()), T0);
    decision.text = "An approved decision.".into();
    let mut over = v2("o", 2, DirectiveKind::Override, agent_source());
    over.text = "Agent override waiting for approval.".into();
    let mut low = v2("u", 3, DirectiveKind::Decision, agent_source());
    low.text = "An agent decision nobody approved.".into();
    let options = BlockOptions { project_title: "p", ..BlockOptions::default() };

    let views = resolve(&[decision.clone(), over.clone(), low.clone()], T0 + HOUR);
    let keys_before = crate::directives_render::directive_keys(&views, None);
    let only_decision = crate::directives_render::directive_keys(&resolve(&[decision.clone()], T0 + HOUR), None);
    assert_eq!(keys_before.delivery_key, only_decision.delivery_key, "unapproved rows never send an update");
    assert!(!views[1].has_effect());
    let block = render_directive_block(&views, None, &options).unwrap().text;
    let in_force = block.find("In force:").unwrap();
    let unapproved = block.find(crate::directives_render::UNAPPROVED_HEADING).expect("an Unapproved section");
    assert!(block[in_force..unapproved].contains("An approved decision."), "{block}");
    assert!(!block[in_force..unapproved].contains("An agent decision nobody approved."), "{block}");
    assert!(block[unapproved..].contains("An agent decision nobody approved."), "{block}");
    assert!(!block.contains("Agent override waiting for approval."), "{block}");

    // Approved, it has effect and is listed.
    let views = resolve(&[decision, approve(over, T0 + HOUR), low], T0 + 2 * HOUR);
    let block = render_directive_block(&views, None, &options).unwrap().text;
    assert!(block.contains("Agent override waiting for approval."), "{block}");
}

/// One row of the extended resolver table: a record built by `make`, resolved
/// at `T0 + now` with `completed` items, and the expected view.
struct Case {
    name: &'static str,
    make: fn() -> DirectiveRecord,
    completed: &'static [&'static str],
    now: i64,
    status: DirectiveStatus,
    provisional: bool,
    approved: bool,
    weight: DirectiveWeight,
}

fn legacy(kind: DirectiveKind, source: DirectiveSource) -> DirectiveRecord {
    let mut record = v2("d", 1, kind, source);
    record.ledger_version = 0;
    record.expires_when = None;
    record
}

/// An approval written by a ledger-v1 device: the register only, the stored
/// creation-time lapse left as it was.
fn approve_on_v1(mut record: DirectiveRecord, at: i64) -> DirectiveRecord {
    record.approval = Some(DirectiveApproval { by: user(), at, text: None, supersedes: None });
    record
}

fn item_scoped(kind: DirectiveKind, source: DirectiveSource) -> DirectiveRecord {
    let mut record = v2("d", 1, kind, source);
    record.scope = DirectiveScope::work_item("w1");
    record.expires_when = Some(default_lapse(kind, &record.scope, record.source.is_user_message(), T0));
    record
}

#[test]
fn directive_v2_resolver_table_extended() {
    use DirectiveKind::{Decision, Override, Preference, Rule};
    use DirectiveWeight as W;
    let active = DirectiveStatus::Active;
    let expired = || DirectiveStatus::Expired { reason: EXPIRY_TIME_REASON.into() };
    let item_done = || DirectiveStatus::Expired { reason: "work item w1 completed".into() };
    let cases = vec![
        // Legacy rows keep the v1 semantics.
        Case { name: "legacy agent rule is proposed", make: || legacy(Rule, agent_source()), completed: &[],
               now: HOUR, status: DirectiveStatus::Proposed, provisional: false, approved: false, weight: W::None },
        Case { name: "legacy agent rule reads rejected after 7 days", make: || legacy(Rule, agent_source()), completed: &[],
               now: 8 * DAY, status: DirectiveStatus::Rejected { reason: Some(UNREVIEWED_REASON.into()) },
               provisional: false, approved: false, weight: W::None },
        Case { name: "legacy cited preference is provisional", make: || legacy(Preference, cited()), completed: &[],
               now: HOUR, status: active.clone(), provisional: true, approved: false, weight: W::Approved },
        Case { name: "legacy approved rule never lapses by time", make: || approve_on_v1(legacy(Rule, agent_source()), T0),
               completed: &[], now: 60 * DAY, status: active.clone(), provisional: false, approved: true, weight: W::Approved },
        // Instruction-sourced rows are unapproved until approved.
        Case { name: "instruction-sourced row is unapproved", make: || v2("d", 1, Decision, DirectiveSource::Instruction { instruction_id: "ins-1".into() }),
               completed: &[], now: HOUR, status: active.clone(), provisional: false, approved: false, weight: W::Unapproved },
        Case { name: "approved instruction-sourced row", make: || approve(v2("d", 1, Decision, DirectiveSource::Instruction { instruction_id: "ins-1".into() }), T0 + 3 * DAY),
               completed: &[], now: 8 * DAY, status: active.clone(), provisional: false, approved: true, weight: W::Approved },
        // itemCompleted: in force until the item completes, then lapsed.
        Case { name: "item-scoped row before completion", make: || item_scoped(Decision, agent_source()), completed: &[],
               now: 30 * DAY, status: active.clone(), provisional: false, approved: false, weight: W::Unapproved },
        Case { name: "item-scoped row after completion", make: || item_scoped(Decision, agent_source()), completed: &["w1"],
               now: HOUR, status: item_done(), provisional: false, approved: false, weight: W::None },
        // L6: an item-scoped override lapses on completion before its 24 hours.
        Case { name: "item-scoped override after completion", make: || item_scoped(Override, cited()), completed: &["w1"],
               now: HOUR, status: item_done(), provisional: false, approved: true, weight: W::None },
        // commitLanded never lapses by time.
        Case { name: "commitLanded row stays in force", make: || {
                   let mut r = approve(v2("d", 1, Decision, agent_source()), T0);
                   r.expires_when = Some(DirectiveExpiry::CommitLanded { sha: "abcdef1".into() });
                   r
               },
               completed: &[], now: 60 * DAY, status: active.clone(), provisional: false, approved: true, weight: W::Approved },
        // An approved override with no `at` cannot be checked: approved weight only.
        Case { name: "approved override without an at", make: || {
                   let mut r = approve(v2("d", 1, Override, agent_source()), T0);
                   r.expires_when = None;
                   r
               },
               completed: &[], now: 30 * DAY, status: active.clone(), provisional: false, approved: true, weight: W::Approved },
        // Mixed versions: a v2 row approved on a v1 device (register only)
        // still lapses from the approval.
        Case { name: "v1-approved override before approval + 24h", make: || approve_on_v1(v2("d", 1, Override, agent_source()), T0 + 3 * DAY),
               completed: &[], now: 3 * DAY + 23 * HOUR, status: active.clone(), provisional: false, approved: true, weight: W::Override },
        Case { name: "v1-approved override at approval + 24h", make: || approve_on_v1(v2("d", 1, Override, agent_source()), T0 + 3 * DAY),
               completed: &[], now: 4 * DAY, status: expired(), provisional: false, approved: true, weight: W::None },
        Case { name: "v1-approved decision past its creation lapse", make: || approve_on_v1(v2("d", 1, Decision, agent_source()), T0 + 3 * DAY),
               completed: &[], now: 9 * DAY, status: active.clone(), provisional: false, approved: true, weight: W::Approved },
        Case { name: "v1-approved decision at approval + 7 days", make: || approve_on_v1(v2("d", 1, Decision, agent_source()), T0 + 3 * DAY),
               completed: &[], now: 10 * DAY, status: expired(), provisional: false, approved: true, weight: W::None },
    ];
    for case in cases {
        let record = (case.make)();
        let completed: BTreeSet<String> = case.completed.iter().map(|s| s.to_string()).collect();
        let view = resolve_directives(std::slice::from_ref(&record), &[], &completed, T0 + case.now).remove(0);
        assert_eq!(view.status, case.status, "{}", case.name);
        assert_eq!(view.provisional, case.provisional, "{}", case.name);
        assert_eq!(view.approved, case.approved, "{}", case.name);
        assert_eq!(view.weight, case.weight, "{}", case.name);
        // The entry state agrees with the block: only rows taking full effect
        // count as in force.
        let listed_in_force = crate::directives_render::takes_full_effect(&view);
        assert_eq!(view.entry_state().is_some_and(|s| s.in_force()), listed_in_force, "{}", case.name);
    }
}

#[test]
fn directive_a_v2_cited_row_supersedes_a_legacy_rule() {
    let old = approve_on_v1(legacy(DirectiveKind::Rule, agent_source()), T0);
    let mut new = v2("new", 2, DirectiveKind::Decision, cited());
    new.created_at = T0 + HOUR;
    new.supersedes = vec!["d".into()];
    let views = resolve(&[old, new], T0 + 2 * HOUR);
    assert!(matches!(views[0].status, DirectiveStatus::Superseded { ref by, .. } if by == &vec!["new".to_owned()]));
    assert!(views[1].approved && views[1].in_force());
}

#[test]
fn directive_resolution_window_holds_the_same_views_throughout() {
    // D-118 F5: a resolve cached at `now` is reused anywhere in its window.
    let mut legacy_cited = v2("c", 1, DirectiveKind::Decision, cited());
    legacy_cited.ledger_version = 0;
    legacy_cited.expires_when = None;
    let mut legacy_proposal = v2("p", 2, DirectiveKind::Decision, agent_source());
    legacy_proposal.ledger_version = 0;
    legacy_proposal.expires_when = None;
    let records = vec![
        legacy_cited,
        legacy_proposal,
        v2("u", 3, DirectiveKind::Decision, agent_source()),
        approve(v2("o", 4, DirectiveKind::Override, agent_source()), T0 + 2 * HOUR),
        approve(v2("f", 5, DirectiveKind::Focus, agent_source()), T0 + DAY / 2),
    ];
    let mut now = T0;
    let mut windows = 0;
    while now < T0 + 10 * DAY {
        let (from, until) = resolution_window(&records, now);
        assert!(from <= now && now < until, "{from} <= {now} < {until}");
        let views = resolve(&records, now);
        let mut probes = vec![now, until.saturating_sub(1), now + (until.min(T0 + 20 * DAY) - now) / 2];
        if from > i64::MIN {
            probes.push(from);
        }
        for probe in probes {
            assert_eq!(resolve(&records, probe), views, "window [{from}, {until}) at {probe}");
        }
        windows += 1;
        now = if until == i64::MAX { break } else { until };
    }
    assert!(windows >= 6, "every lapse instant starts a new window ({windows})");
}

#[test]
fn an_explicit_date_reads_as_stored_even_on_the_creation_default() {
    // David chose creation + 7 d on a row approved 2 days in: T15 keeps it.
    let mut record = approve(v2("d-explicit", 1, DirectiveKind::Decision, agent_source()), T0 + 2 * DAY);
    record.expires_when = Some(DirectiveExpiry::At { at: T0 + 7 * DAY });
    record.lapse_basis = Some(LapseBasis::Explicit);
    assert_eq!(effective_expiry(&record), Some(DirectiveExpiry::At { at: T0 + 7 * DAY }));
    // With no basis (a ledger-v1 approval) the creation default still reads
    // as the default from the approval.
    record.lapse_basis = None;
    assert_eq!(effective_expiry(&record), Some(DirectiveExpiry::At { at: T0 + 9 * DAY }));
}

#[test]
fn a_t15_date_on_the_creation_default_is_stored_so_older_readers_agree() {
    let scope = DirectiveScope::space_root();
    let kind = DirectiveKind::Decision;
    // A 5-day lifetime, approved 2 days after creation: approval + 5 d is
    // creation + 7 d, which a reader without lapseBasis would move to
    // approval + 7 d. It is stored 1 ms earlier instead.
    let approved_at = T0 + 2 * DAY;
    let at = old_reader_safe_at(kind, &scope, T0, Some(approved_at), approved_at + 5 * DAY);
    assert_eq!(at, T0 + 7 * DAY - 1);
    let mut old_reader = approve(v2("d-safe", 1, kind, agent_source()), approved_at);
    old_reader.expires_when = Some(DirectiveExpiry::At { at });
    old_reader.lapse_basis = None;
    assert_eq!(effective_expiry(&old_reader), Some(DirectiveExpiry::At { at }), "a pre-T15 reader reads the same date");
    // No collision, no change: another date, an unapproved row, or a date
    // that is the approval default anyway.
    assert_eq!(old_reader_safe_at(kind, &scope, T0, Some(approved_at), approved_at + 3 * DAY), approved_at + 3 * DAY);
    assert_eq!(old_reader_safe_at(kind, &scope, T0, None, T0 + 7 * DAY), T0 + 7 * DAY);
    assert_eq!(old_reader_safe_at(kind, &scope, T0, Some(T0), T0 + 7 * DAY), T0 + 7 * DAY);
}
