use std::collections::BTreeSet;

use super::*;
use crate::directives::{
    DirectiveApproval, DirectiveExpiry, DirectiveMark, DirectiveRecord, DirectiveScope,
    DirectiveSource, resolve_directives,
};
use crate::work_outline::{WorkOutlineActor, WorkOutlineActorKind};

const DAY: i64 = 24 * 60 * 60 * 1000;

fn user() -> WorkOutlineActor {
    WorkOutlineActor {
        kind: WorkOutlineActorKind::User,
        device_id: "dev-a".into(),
        ..Default::default()
    }
}

fn record(id: &str, seq: u32, created_at: i64, kind: DirectiveKind, text: &str) -> DirectiveRecord {
    DirectiveRecord {
        id: id.into(),
        space_id: "space".into(),
        seq,
        kind,
        scope: DirectiveScope::space_root(),
        text: text.into(),
        source: DirectiveSource::Agent { chat_id: "chat".into() },
        created_at,
        ..Default::default()
    }
}

fn approved(mut record: DirectiveRecord, at: i64, supersedes: Option<Vec<String>>) -> DirectiveRecord {
    record.approval = Some(DirectiveApproval { by: user(), at, text: None, supersedes });
    record
}

fn resolve(records: &[DirectiveRecord], now: i64) -> Vec<DirectiveView> {
    resolve_directives(records, &[], &BTreeSet::new(), now)
}

fn options() -> BlockOptions<'static> {
    BlockOptions { project_title: "Mast Model Management", ..BlockOptions::default() }
}

/// The C2 shape: the slot rule (older row) replaces the PM-007 wording (a row
/// David had approved), and one agent proposal is pending.
fn c2_records() -> Vec<DirectiveRecord> {
    let rule = record("d3", 3, 0, DirectiveKind::Rule, "Desktop slots a–f; heavy cap 2 in a–d, 1 in e/f");
    let pm007 = record("d7", 7, 10, DirectiveKind::Rule, "One job per slot a/b/c, cap 3 total");
    let proposal = record("d8", 8, 20, DirectiveKind::Rule, "Heavy builds run on the laptop only");
    vec![
        approved(rule, 40, Some(vec!["d7".into()])),
        approved(pm007, 15, None),
        proposal,
    ]
}

#[test]
fn the_block_shows_in_force_proposed_and_retired() {
    let views = resolve(&c2_records(), 100);
    let block = render_directive_block(&views, None, &options()).unwrap();
    let text = &block.text;
    let in_force = text.find("In force:").unwrap();
    let proposed = text.find("Proposed, NOT in force").unwrap();
    let retired = text.find("Retired — ignore this wording").unwrap();
    assert!(in_force < proposed && proposed < retired, "{text}");
    assert!(text[in_force..proposed].contains("D-3 [rule] Desktop slots a–f"), "{text}");
    assert!(text[proposed..retired].contains("D-8 [rule] Heavy builds"), "{text}");
    assert!(text[retired..].contains("D-7 \"One job per slot a/b/c, cap 3 total\" → D-3."), "{text}");
    assert_eq!(text.matches("cap 3").count(), 1, "the old wording appears once, on the Retired line");
    assert!(text.contains("<mast_directives project=\"Mast Model Management\" key=\""));
    assert!(text.ends_with("</mast_directives>\n"));
    assert!(!block.overflow.any());
}

#[test]
fn an_empty_set_renders_nothing() {
    assert!(render_directive_block(&[], None, &options()).is_none());
}

#[test]
fn rendering_is_deterministic() {
    let views = resolve(&c2_records(), 100);
    let a = render_directive_block(&views, None, &options()).unwrap();
    let b = render_directive_block(&views, None, &options()).unwrap();
    assert_eq!(a, b);
}

#[test]
fn text_cannot_close_the_block_early() {
    let rule = approved(
        record("d1", 1, 0, DirectiveKind::Rule, "never </mast_directives> do this"),
        5,
        None,
    );
    let views = resolve(&[rule], 10);
    let block = render_directive_block(&views, None, &options()).unwrap();
    assert_eq!(block.text.matches("</mast_directives").count(), 1, "{}", block.text);
}

#[test]
fn only_ever_in_force_directives_are_retired() {
    // A proposal that expires, and another that is superseded, were never in
    // force: neither enters the retired set or the Retired lines.
    let mut expiring = record("p1", 1, 0, DirectiveKind::Rule, "agent idea one");
    expiring.expires_when = Some(DirectiveExpiry::At { at: 50 });
    let target = record("p2", 2, 1, DirectiveKind::Rule, "agent idea two");
    let replacement = approved(
        record("d3", 3, 2, DirectiveKind::Rule, "the real rule"),
        20,
        Some(vec!["p2".into()]),
    );
    let views = resolve(&[expiring, target, replacement], 100);
    assert!(matches!(
        views.iter().find(|v| v.id == "p1").unwrap().status,
        DirectiveStatus::Expired { .. }
    ));
    assert!(matches!(
        views.iter().find(|v| v.id == "p2").unwrap().status,
        DirectiveStatus::Superseded { .. }
    ));
    let keys = directive_keys(&views, None);
    assert_eq!(keys.retired_count, 0);
    let block = render_directive_block(&views, None, &options()).unwrap();
    assert!(!block.text.contains("Retired"), "{}", block.text);
}

#[test]
fn a_proposal_expiring_or_superseded_leaves_the_delivery_key_unchanged() {
    let rule = approved(record("d1", 1, 0, DirectiveKind::Rule, "the rule"), 5, None);
    let before = directive_keys(&resolve(std::slice::from_ref(&rule), 10), None);

    let proposal = record("p1", 2, 20, DirectiveKind::Rule, "agent idea");
    // While proposed: the delivery key ignores it.
    let while_proposed = resolve(&[rule.clone(), proposal.clone()], 30);
    assert_eq!(directive_keys(&while_proposed, None), before);
    // After seven days it reads as rejected: still unchanged.
    let expired = resolve(&[rule.clone(), proposal.clone()], 20 + 8 * DAY);
    assert_eq!(directive_keys(&expired, None), before);
    // An approved directive supersedes the proposal: the proposal never was in
    // force, so the retired set and the key do not change either, except for
    // the new active directive itself.
    let newer = approved(record("d3", 3, 40, DirectiveKind::Rule, "newer"), 50, Some(vec!["p1".into()]));
    let superseded = resolve(&[rule.clone(), proposal, newer.clone()], 60);
    let with_newer_only = resolve(&[rule, newer], 60);
    assert_eq!(
        directive_keys(&superseded, None),
        directive_keys(&with_newer_only, None)
    );
    assert_eq!(directive_keys(&superseded, None).retired_count, 0);
}

#[test]
fn an_approved_directive_that_is_superseded_enters_the_retired_set() {
    let rule = approved(record("d1", 1, 0, DirectiveKind::Rule, "old rule"), 5, None);
    let before = directive_keys(&resolve(std::slice::from_ref(&rule), 10), None);
    let newer = approved(record("d2", 2, 20, DirectiveKind::Rule, "new rule"), 30, Some(vec!["d1".into()]));
    let after = directive_keys(&resolve(&[rule, newer], 40), None);
    assert_ne!(before.retired_set_hash, after.retired_set_hash);
    assert_eq!(after.retired_count, 1);
    assert_ne!(before.delivery_key, after.delivery_key);
}

#[test]
fn the_delivery_key_ignores_the_provisional_confirmation_but_not_a_new_retirement() {
    let cited = DirectiveSource::UserMessage {
        chat_id: "chat".into(),
        message_id: "m1".into(),
        excerpt: "instead".into(),
        content_hash: text_hash("instead"),
    };
    let mut provisional = record("d1", 1, 0, DirectiveKind::Rule, "cited rule");
    provisional.source = cited;
    let fresh = resolve(std::slice::from_ref(&provisional), 1_000);
    let confirmed = resolve(std::slice::from_ref(&provisional), 2 * DAY);
    assert!(fresh[0].provisional && !confirmed[0].provisional);
    assert_eq!(directive_keys(&fresh, None), directive_keys(&confirmed, None));
    assert_eq!(directive_mint_key(&fresh, None), directive_mint_key(&confirmed, None));
}

fn retired_chain(count: usize) -> Vec<DirectiveRecord> {
    // `count` approved directives, each superseded by the next, then a final
    // one in force.
    let mut records = Vec::new();
    for n in 1..=count + 1 {
        let supersedes = (n > 1).then(|| vec![format!("d{}", n - 1)]);
        records.push(approved(
            record(&format!("d{n}"), n as u32, n as i64 * 10, DirectiveKind::Rule, &format!("rule number {n}")),
            n as i64 * 10 + 5,
            supersedes,
        ));
    }
    records
}

#[test]
fn eleven_retirements_render_ten_lines_and_key_on_all_eleven() {
    let views = resolve(&retired_chain(11), 10_000);
    let block = render_directive_block(&views, None, &options()).unwrap();
    assert_eq!(block.keys.retired_count, 11);
    assert_eq!(block.text.matches(" → ").count(), BLOCK_MAX_RETIRED, "{}", block.text);
    // Same views, same key: the render window has no say in it.
    assert_eq!(directive_keys(&views, None), block.keys);
}

#[test]
fn a_twelfth_retirement_changes_the_key() {
    let eleven = directive_keys(&resolve(&retired_chain(11), 10_000), None);
    let twelve = directive_keys(&resolve(&retired_chain(12), 10_000), None);
    assert_eq!(twelve.retired_count, 12);
    assert_ne!(eleven.delivery_key, twelve.delivery_key);
    assert_ne!(eleven.retired_set_hash, twelve.retired_set_hash);
}

#[test]
fn retired_since_keeps_only_later_retirements() {
    let views = resolve(&retired_chain(3), 10_000);
    let all = render_directive_block(&views, None, &options()).unwrap();
    assert_eq!(all.text.matches(" → ").count(), 3);
    let recent = render_directive_block(
        &views,
        None,
        &BlockOptions { retired_since_ms: Some(30), ..options() },
    )
    .unwrap();
    assert_eq!(recent.text.matches(" → ").count(), 2, "{}", recent.text);
}

#[test]
fn preferences_collapse_oldest_first_with_a_count_and_rules_stay() {
    let mut records = vec![approved(record("r1", 1, 0, DirectiveKind::Rule, "a rule"), 1, None)];
    for n in 0..45u32 {
        records.push(approved(
            record(&format!("p{n}"), 10 + n, 100 + n as i64, DirectiveKind::Preference, &format!("taste {n}")),
            200,
            None,
        ));
    }
    let views = resolve(&records, 1_000);
    let block = render_directive_block(&views, None, &options()).unwrap();
    // 1 rule plus 39 preferences fill the 40 entries; 6 collapse.
    assert_eq!(block.overflow.preferences_collapsed, 6);
    assert!(block.text.contains("6 more in force: call directive_list"), "{}", block.text);
    assert!(block.text.contains("a rule"));
    // The newest preferences are the ones kept.
    assert!(block.text.contains("taste 44") && !block.text.contains("taste 0\n"));
}

#[test]
fn proposals_are_cut_first_and_counted() {
    let mut records = vec![];
    for n in 0..38u32 {
        records.push(approved(record(&format!("r{n}"), 1 + n, n as i64, DirectiveKind::Rule, &format!("rule {n}")), 1, None));
    }
    for n in 0..5u32 {
        records.push(record(&format!("q{n}"), 100 + n, 500 + n as i64, DirectiveKind::Rule, &format!("idea {n}")));
    }
    let views = resolve(&records, 1_000);
    let block = render_directive_block(&views, None, &options()).unwrap();
    assert_eq!(block.overflow.proposed_hidden, 3, "40 entries leave room for two proposals");
    assert!(block.text.contains("3 proposed not shown: call directive_list."), "{}", block.text);
    assert_eq!(block.overflow.preferences_collapsed, 0);
}

#[test]
fn rules_are_never_dropped_even_past_the_limits() {
    let mut records = vec![];
    for n in 0..45u32 {
        records.push(approved(record(&format!("r{n}"), 1 + n, n as i64, DirectiveKind::Rule, &format!("rule {n}")), 1, None));
    }
    let views = resolve(&records, 1_000);
    let block = render_directive_block(&views, None, &options()).unwrap();
    assert!(block.overflow.rules_over_budget);
    for n in 0..45 {
        assert!(block.text.contains(&format!("rule {n}\n")), "rule {n} missing");
    }
}

#[test]
fn the_mint_key_changes_when_a_proposal_appears_but_not_the_delivery_key() {
    let rule = approved(record("d1", 1, 0, DirectiveKind::Rule, "the rule"), 5, None);
    let alone = resolve(std::slice::from_ref(&rule), 10);
    let with_proposal = resolve(&[rule, record("p1", 2, 20, DirectiveKind::Rule, "idea")], 30);
    assert_ne!(directive_mint_key(&alone, None), directive_mint_key(&with_proposal, None));
    assert_eq!(directive_keys(&alone, None), directive_keys(&with_proposal, None));
}

#[test]
fn an_explicitly_expired_in_force_directive_is_retired_with_its_reason() {
    let mut rule = approved(record("d1", 1, 0, DirectiveKind::Rule, "until the freeze"), 5, None);
    rule.expiry = Some(DirectiveMark { by: user(), at: 50, reason: Some("freeze over".into()) });
    let views = resolve(&[rule], 60);
    let block = render_directive_block(&views, None, &options()).unwrap();
    assert_eq!(block.keys.retired_count, 1);
    assert!(block.text.contains("D-1 \"until the freeze\" → expired (freeze over)."), "{}", block.text);
}

#[test]
fn a_retired_line_whose_replacement_row_is_missing_still_renders() {
    // The replacement was purged from the registry: the view list no longer
    // has it. The old wording shows with a generic pointer, never as in force.
    let views = resolve(&c2_records(), 100);
    let without_replacement: Vec<DirectiveView> =
        views.iter().filter(|view| view.id != "d3").cloned().collect();
    let block = render_directive_block(&without_replacement, None, &options()).unwrap();
    assert!(block.text.contains("D-7 \"One job per slot a/b/c, cap 3 total\" \u{2192} a newer directive."), "{}", block.text);
    assert!(!block.text.contains("In force:\nD-7"), "{}", block.text);
}

#[test]
fn purging_a_retired_directive_changes_the_delivery_key_once() {
    let views = resolve(&retired_chain(3), 10_000);
    let before = directive_keys(&views, None);
    let purged: Vec<DirectiveView> = views.iter().filter(|view| view.id != "d1").cloned().collect();
    let after = directive_keys(&purged, None);
    assert_eq!(after.retired_count, before.retired_count - 1);
    assert_ne!(after.delivery_key, before.delivery_key);
    // Nothing further changes it.
    assert_eq!(directive_keys(&purged, None), after);
}

#[test]
fn an_unknown_retired_since_shows_the_most_recent_retirements() {
    let views = resolve(&retired_chain(12), 10_000);
    let block = render_directive_block(&views, None, &BlockOptions { retired_since_ms: None, ..options() }).unwrap();
    assert_eq!(block.text.matches(" \u{2192} ").count(), BLOCK_MAX_RETIRED);
    // Most recent first: the last retirement is listed, the very first is not.
    assert!(block.text.contains("\"rule number 11\""), "{}", block.text);
    assert!(!block.text.contains("\"rule number 1\""), "{}", block.text);
}

#[test]
fn a_time_expired_directive_is_listed_by_its_expiry_time() {
    let mut rule = approved(record("d1", 1, 0, DirectiveKind::Rule, "until the freeze"), 5, None);
    rule.expires_when = Some(DirectiveExpiry::At { at: 500 });
    let views = resolve(&[rule], 1_000);
    let inside = render_directive_block(&views, None, &BlockOptions { retired_since_ms: Some(400), ..options() }).unwrap();
    assert!(inside.text.contains("\"until the freeze\""), "{}", inside.text);
    let outside = render_directive_block(&views, None, &BlockOptions { retired_since_ms: Some(600), ..options() });
    assert!(outside.is_none_or(|block| !block.text.contains("\"until the freeze\"")));
}

// ---- T4: the block grouped by kind ----

const HOUR: i64 = 60 * 60 * 1000;
const T0: i64 = 1_700_000_000_000;

/// A ledger-v2 row as `proposeDirective` writes it.
fn v2(id: &str, seq: u32, kind: DirectiveKind, text: &str) -> DirectiveRecord {
    let scope = DirectiveScope::space_root();
    DirectiveRecord {
        expires_when: Some(crate::directives::default_lapse(kind, &scope, false, T0)),
        ledger_version: crate::directives::LEDGER_VERSION_2,
        overrides: (kind == DirectiveKind::Override).then(|| crate::directives::DirectiveOverrides::Instruction {
            instruction_id: "ins-1".into(),
        }),
        ..record(id, seq, T0, kind, text)
    }
}

/// Approve a v2 row the way the registry does.
fn approve_v2(mut record: DirectiveRecord, at: i64) -> DirectiveRecord {
    record.approval = Some(DirectiveApproval { by: user(), at, text: None, supersedes: None });
    record.expires_when = Some(crate::directives::default_lapse(record.kind, &record.scope, true, at));
    record
}

fn every_kind_records() -> Vec<DirectiveRecord> {
    vec![
        approve_v2(v2("f", 1, DirectiveKind::Focus, "Ship the ladder first."), T0),
        approve_v2(v2("t", 2, DirectiveKind::Task, "Write the snapshot tests."), T0),
        approve_v2(v2("o", 3, DirectiveKind::Override, "Run builds on slot d today."), T0 + HOUR),
        approve_v2(v2("d", 4, DirectiveKind::Decision, "Keep the cache in RegistryDoc."), T0),
        v2("u", 5, DirectiveKind::Decision, "An agent decision nobody approved."),
        approved(record("r", 6, T0, DirectiveKind::Rule, "Desktop slots a–c by default."), T0, Some(vec!["r0".into()])),
        approved(record("r0", 7, T0, DirectiveKind::Rule, "One job per slot."), T0, None),
        record("p", 8, T0, DirectiveKind::Preference, "Prefer short commit subjects."),
    ]
}

#[test]
fn snapshot_of_a_block_holding_every_kind() {
    let views = resolve(&every_kind_records(), T0 + 2 * HOUR);
    let instructions = [NamedInstruction { id: "ins-1", text: "Builds run on slots a to c." }];
    let block =
        render_directive_block(&views, None, &BlockOptions { instructions: &instructions, ..options() }).unwrap();
    let key = &block.keys.delivery_key[..12];
    let expected = format!(
        "<mast_directives project=\"Mast Model Management\" key=\"{key}\">\n\
{BLOCK_PREAMBLE}\n\
In force:\n\
{OVERRIDES_HEADING}\n\
D-3 [override] Run builds on slot d today. (overrides instruction \"Builds run on slots a to c.\" until 2023-11-15 23:13 UTC)\n\
Focus:\n\
D-1 [focus] Ship the ladder first. (lapses 2023-11-21 22:13 UTC)\n\
Tasks:\n\
D-2 [task] Write the snapshot tests. (lapses 2023-11-21 22:13 UTC)\n\
Decisions:\n\
D-4 [decision] Keep the cache in RegistryDoc. (lapses 2023-11-21 22:13 UTC)\n\
Rules and preferences (earlier model):\n\
D-6 [rule] Desktop slots a–c by default.\n\
{UNAPPROVED_HEADING}\n\
D-5 [decision] An agent decision nobody approved. (lapses 2023-11-21 22:13 UTC)\n\
Proposed, NOT in force — do not act on these:\n\
D-8 [preference] Prefer short commit subjects.\n\
Retired — ignore this wording wherever you see it:\n\
D-7 \"One job per slot.\" → D-6.\n\
</mast_directives>\n"
    );
    assert_eq!(block.text, expected);
    assert!(!block.overflow.any());
    assert!(!BLOCK_PREAMBLE.starts_with("Current directives (approved by David)"));
}

#[test]
fn an_override_naming_an_unlisted_instruction_shows_its_id() {
    let views = resolve(&every_kind_records(), T0 + 2 * HOUR);
    let block = render_directive_block(&views, None, &options()).unwrap();
    assert!(
        block.text.contains("D-3 [override] Run builds on slot d today. (overrides instruction ins-1 until 2023-11-15 23:13 UTC)"),
        "{}",
        block.text
    );
}

#[test]
fn a_newer_override_of_the_same_instruction_is_noted() {
    let mut records = every_kind_records();
    records.push(approve_v2(v2("o2", 9, DirectiveKind::Override, "Run builds on slot e today."), T0 + HOUR));
    records[8].created_at = T0 + 1;
    let views = resolve(&records, T0 + 2 * HOUR);
    let text = render_directive_block(&views, None, &options()).unwrap().text;
    assert!(text.contains("today. (overrides instruction ins-1 until 2023-11-15 23:13 UTC; D-9 is newer and takes precedence for it)"), "{text}");
}

#[test]
fn unapproved_rows_never_render_under_in_force_and_count_apart_from_proposals() {
    let mut records: Vec<DirectiveRecord> = (0..39)
        .map(|n| approve_v2(v2(&format!("d{n}"), n + 1, DirectiveKind::Decision, &format!("decision {n:02}")), T0))
        .collect();
    for n in 0..3 {
        records.push(v2(&format!("u{n}"), 50 + n, DirectiveKind::Decision, &format!("unapproved {n}")));
    }
    for n in 0..2 {
        records.push(record(&format!("p{n}"), 60 + n, T0, DirectiveKind::Rule, &format!("proposal {n}")));
    }
    let views = resolve(&records, T0 + HOUR);
    let block = render_directive_block(&views, None, &options()).unwrap();
    assert_eq!(block.overflow.decisions_collapsed, 0);
    assert_eq!(block.overflow.unapproved_hidden, 2, "one entry left for unapproved rows");
    assert_eq!(block.overflow.proposed_hidden, 2, "unapproved rows are not counted as proposals");
    let text = &block.text;
    assert!(text.contains("2 unapproved not shown: call directive_list."), "{text}");
    assert!(text.contains("2 proposed not shown: call directive_list."), "{text}");
    let unapproved = text.find(UNAPPROVED_HEADING).unwrap();
    assert!(!text[..unapproved].contains("unapproved "), "{text}");
}

#[test]
fn the_oldest_decisions_collapse_and_overrides_and_focus_are_never_cut() {
    let mut records: Vec<DirectiveRecord> = (0..42)
        .map(|n| {
            let mut row = approve_v2(
                v2(&format!("d{n}"), n + 1, DirectiveKind::Decision, &format!("decision {n:02}")),
                T0,
            );
            row.created_at = T0 + i64::from(n);
            row
        })
        .collect();
    records.push(approve_v2(v2("f", 100, DirectiveKind::Focus, "the focus"), T0));
    let views = resolve(&records, T0 + HOUR);
    let block = render_directive_block(&views, None, &options()).unwrap();
    assert_eq!(block.overflow.decisions_collapsed, 3);
    assert!(block.text.contains("D-100 [focus] the focus"), "{}", block.text);
    assert!(block.text.contains("3 more in force: call directive_list"), "{}", block.text);
    for n in 0..3 {
        assert!(!block.text.contains(&format!("decision {n:02} (lapses")), "decision {n} should collapse");
    }
    assert!(block.text.contains("decision 41 (lapses"));

    // Pinned kinds alone past the limits: all shown, decisions all collapse.
    let mut records: Vec<DirectiveRecord> = (0..41)
        .map(|n| approve_v2(v2(&format!("f{n}"), n + 1, DirectiveKind::Focus, &format!("focus {n:02}")), T0))
        .collect();
    records.push(approve_v2(v2("o", 90, DirectiveKind::Override, "an override"), T0));
    records.push(approve_v2(v2("d", 91, DirectiveKind::Decision, "a decision"), T0));
    let views = resolve(&records, T0 + HOUR);
    let block = render_directive_block(&views, None, &options()).unwrap();
    assert!(block.overflow.rules_over_budget);
    assert_eq!(block.overflow.decisions_collapsed, 1);
    assert!(block.text.contains("D-90 [override] an override"), "{}", block.text);
    for n in 0..41 {
        assert!(block.text.contains(&format!("focus {n:02} (lapses")), "focus {n} missing");
    }
}

#[test]
fn an_override_from_another_project_on_the_same_instruction_is_not_noted() {
    let mut records = every_kind_records();
    let mut other = v2("o-b", 9, DirectiveKind::Override, "Run builds on slot e today.");
    other.scope = DirectiveScope::work_item("w-b");
    other.project_item_id = Some("proj-b".into());
    records.push(approve_v2(other, T0 + 2 * HOUR));
    let views = resolve(&records, T0 + 3 * HOUR);

    let text = render_directive_block(&views, Some("proj-a"), &options()).unwrap().text;
    assert!(!text.contains("D-9"), "{text}");
    assert!(!text.contains("is newer and takes precedence"), "{text}");
    assert!(text.contains("today. (overrides instruction ins-1 until 2023-11-15 23:13 UTC)"), "{text}");

    // In proj-b's own block the newer override does win.
    let text = render_directive_block(&views, Some("proj-b"), &options()).unwrap().text;
    assert!(text.contains("; D-9 is newer and takes precedence for it)"), "{text}");
}

#[test]
fn renewing_an_approved_override_changes_the_delivery_key() {
    let records = every_kind_records();
    let before = directive_keys(&resolve(&records, T0 + 2 * HOUR), None);
    let mut renewed = records.clone();
    let lapse = T0 + 48 * HOUR;
    renewed[2].expires_when = Some(DirectiveExpiry::At { at: lapse });
    let after = directive_keys(&resolve(&renewed, T0 + 2 * HOUR), None);
    assert_ne!(before.delivery_key, after.delivery_key, "a Renew must refresh running chats");

    // T15: every in-force row shows its lapse, so moving a decision's lapse
    // refreshes running chats too.
    let mut moved = records;
    moved[3].expires_when = Some(DirectiveExpiry::At { at: lapse });
    assert_ne!(before.delivery_key, directive_keys(&resolve(&moved, T0 + 2 * HOUR), None).delivery_key);
}
