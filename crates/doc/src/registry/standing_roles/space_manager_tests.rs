//! The Space Manager role row: turning it on and off, replays, the chain,
//! peers racing, hand-offs and the read-only rule.

use super::*;
use crate::registry::tests::{chat, space};
use crate::registry::{apply_op, RowOp};

const SPACE: &str = "space";

/// A registry with two Spaces on `dev-a` and the given chats in `space`.
fn doc_with(chats: &[&str]) -> RegistryDoc {
    let mut doc = RegistryDoc::new("dev-a");
    doc.upsert_space(&space(SPACE, "dev-a", "/tmp/space")).unwrap();
    doc.upsert_space(&space("other-space", "dev-a", "/tmp/other")).unwrap();
    for id in chats {
        let mut row = chat(id, "dev-a");
        row.space_id = Some(SPACE.into());
        doc.upsert_chat(&row).unwrap();
    }
    doc
}

fn role_ops(doc: &mut RegistryDoc) -> Vec<RowOp> {
    let id = standing_role_id(StandingRoleKind::SpaceManager, SPACE);
    doc.take_pushable()
        .into_iter()
        .flat_map(|batch| batch.ops)
        .filter(|op| op.kind == KIND_STANDING_ROLES && op.id == id)
        .collect()
}

#[test]
fn space_manager_enable_placeholder_and_disable_keeps_chain() {
    let mut doc = doc_with(&["first", "second"]);
    let on = doc.set_space_manager_enabled(SPACE, true, "on-1").unwrap();
    assert!(on.changed);
    let role = doc.space_manager(SPACE).unwrap();
    assert_eq!(role.id, format!("spaceManager:{SPACE}"));
    assert_eq!(role.current_chat_id, None, "turning on makes a placeholder with no chat");
    assert!(role.chain.is_empty());
    assert!(doc.space_manager_enabled(SPACE));

    doc.adopt_standing_role(StandingRoleKind::SpaceManager, SPACE, "first", &[]).unwrap();
    assert_eq!(doc.space_manager_space_of_chat("first").as_deref(), Some(SPACE));

    let off = doc.set_space_manager_enabled(SPACE, false, "off-1").unwrap();
    assert_eq!(off, SpaceManagerToggle { changed: true, previous_holder: Some("first".into()) });
    let role = doc.space_manager(SPACE).unwrap();
    assert!(role.disabled_at_ms.is_some());
    assert_eq!(role.current_chat_id, None);
    assert_eq!(role.chain, vec!["first".to_owned()], "the chain survives a turn-off");
    assert!(!doc.space_manager_enabled(SPACE));
}

#[test]
fn space_manager_replayed_enable_changes_nothing() {
    // F1: an old "on" retried after a newer "off" does not undo it.
    let mut doc = doc_with(&[]);
    doc.set_space_manager_enabled(SPACE, true, "on-1").unwrap();
    doc.set_space_manager_enabled(SPACE, false, "off-1").unwrap();
    let replay = doc.set_space_manager_enabled(SPACE, true, "on-1").unwrap();
    assert!(!replay.changed);
    assert!(!doc.space_manager_enabled(SPACE));
    // A second "off" of a role already off changes nothing either.
    assert!(!doc.set_space_manager_enabled(SPACE, false, "off-2").unwrap().changed);
    assert!(doc.set_space_manager_enabled(SPACE, true, "").is_err());
    assert!(doc.set_space_manager_enabled(SPACE, true, &"x".repeat(129)).is_err());
}

#[test]
fn space_manager_reenable_continues_the_chain() {
    // F2
    let mut doc = doc_with(&["first", "second"]);
    doc.set_space_manager_enabled(SPACE, true, "on-1").unwrap();
    doc.adopt_standing_role(StandingRoleKind::SpaceManager, SPACE, "first", &[]).unwrap();
    doc.set_space_manager_enabled(SPACE, false, "off-1").unwrap();
    assert!(
        doc.adopt_standing_role(StandingRoleKind::SpaceManager, SPACE, "second", &[]).is_err(),
        "a role that is off takes no holder"
    );
    assert!(doc.set_space_manager_enabled(SPACE, true, "on-2").unwrap().changed);
    doc.adopt_standing_role(StandingRoleKind::SpaceManager, SPACE, "second", &[]).unwrap();
    let role = doc.space_manager(SPACE).unwrap();
    assert_eq!(role.chain, vec!["first".to_owned(), "second".to_owned()]);
    assert_eq!(role.current_chat_id.as_deref(), Some("second"));
}

#[test]
fn space_manager_turn_off_is_handled_once() {
    // F3 (registry half): the owner sees each turn-off once.
    let mut doc = doc_with(&["first"]);
    doc.set_space_manager_enabled(SPACE, true, "on-1").unwrap();
    doc.adopt_standing_role(StandingRoleKind::SpaceManager, SPACE, "first", &[]).unwrap();
    assert!(doc.space_manager_disables_pending("dev-a").is_empty());
    doc.set_space_manager_enabled(SPACE, false, "off-1").unwrap();
    let pending = doc.space_manager_disables_pending("dev-a");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].last_holder.as_deref(), Some("first"));
    assert!(doc.space_manager_disables_pending("dev-b").is_empty(), "only the Space's owner acts");
    doc.mark_space_manager_disable_handled(SPACE, pending[0].disabled_at_ms).unwrap();
    doc.mark_space_manager_disable_handled(SPACE, pending[0].disabled_at_ms).unwrap();
    assert!(doc.space_manager_disables_pending("dev-a").is_empty());
}

#[test]
fn space_manager_off_then_on_before_the_owners_pass_is_still_handled() {
    // The handling is keyed to the turn-off event: turning the role on
    // again, even with a new holder, does not hide it, and the old holder is
    // the one told.
    let mut doc = doc_with(&["first", "second"]);
    doc.set_space_manager_enabled(SPACE, true, "on-1").unwrap();
    doc.adopt_standing_role(StandingRoleKind::SpaceManager, SPACE, "first", &[]).unwrap();
    doc.set_space_manager_enabled(SPACE, false, "off-1").unwrap();
    doc.set_space_manager_enabled(SPACE, true, "on-2").unwrap();
    doc.adopt_standing_role(StandingRoleKind::SpaceManager, SPACE, "second", &[]).unwrap();
    let pending = doc.space_manager_disables_pending("dev-a");
    assert_eq!(pending.len(), 1, "{pending:?}");
    assert_eq!(pending[0].last_holder.as_deref(), Some("first"));
    doc.mark_space_manager_disable_handled(SPACE, pending[0].disabled_at_ms).unwrap();
    assert!(doc.space_manager_disables_pending("dev-a").is_empty());
    // A second turn-off, even in the same millisecond, is a new event.
    doc.set_space_manager_enabled(SPACE, false, "off-2").unwrap();
    let again = doc.space_manager_disables_pending("dev-a");
    assert_eq!(again.len(), 1);
    assert!(again[0].disabled_at_ms > pending[0].disabled_at_ms);
    assert_eq!(again[0].last_holder.as_deref(), Some("second"));
}

#[test]
fn space_manager_adoption_racing_a_turn_off_does_not_bring_a_holder_back() {
    // One device turns the role off while another adopts a holder. In either
    // merge order the role is off with no holder, and turning it on again
    // does not restore the adopted chat.
    let mut a = doc_with(&["first"]);
    a.set_space_manager_enabled(SPACE, true, "on-1").unwrap();
    let id = standing_role_id(StandingRoleKind::SpaceManager, SPACE);
    let base = a.row(KIND_STANDING_ROLES, &id).unwrap();
    a.take_pushable();
    let mut b = RegistryDoc::new("dev-b");
    let rows = vec![
        a.row(KIND_SPACES, SPACE).unwrap(),
        a.row(KIND_CHATS, "first").unwrap(),
        base.clone(),
    ];
    let _ = b.apply_rows(1, rows);
    a.set_space_manager_enabled(SPACE, false, "off-a").unwrap();
    b.adopt_standing_role(StandingRoleKind::SpaceManager, SPACE, "first", &[]).unwrap();
    let from_a = role_ops(&mut a);
    let from_b = role_ops(&mut b);
    for (first, second) in [(&from_a, &from_b), (&from_b, &from_a)] {
        let mut row = Some(base.clone());
        for op in first.iter().chain(second.iter()) {
            row = apply_op(row.as_ref(), op).0;
        }
        let mut merged = doc_with(&["first"]);
        let _ = merged.apply_rows(1, vec![row.unwrap()]);
        let role = merged.space_manager(SPACE).unwrap();
        assert!(role.disabled_at_ms.is_some());
        assert_eq!(role.current_chat_id, None, "the adoption does not outrank the turn-off");
        assert_eq!(merged.standing_role_of_chat("first"), None);
        assert!(!merged.chat_is_space_manager("first"));
        assert!(merged.set_space_manager_enabled(SPACE, true, "on-again").unwrap().changed);
        assert_eq!(merged.space_manager(SPACE).unwrap().current_chat_id, None);
        assert_eq!(merged.space_manager_space_of_chat("first"), None, "turning on again starts with no holder");
    }
}

#[test]
fn turning_off_a_role_that_was_never_on_writes_nothing() {
    let mut doc = doc_with(&[]);
    doc.take_pushable();
    let off = doc.set_space_manager_enabled(SPACE, false, "off-none").unwrap();
    assert!(!off.changed);
    assert!(doc.space_manager(SPACE).is_none(), "no placeholder row");
    let missing = doc.set_space_manager_enabled("no-such-space", false, "off-missing").unwrap();
    assert!(!missing.changed);
    assert!(doc.space_manager("no-such-space").is_none());
    assert!(role_ops(&mut doc).is_empty(), "nothing to sync");
    assert!(doc.space_manager_disables_pending("dev-a").is_empty());
}

#[test]
fn space_manager_turn_off_waits_for_a_pending_hand_off() {
    // F4 and F9: a turn-off mid hand-off is refused and retryable; the
    // rotation moves the rights to the successor.
    let mut doc = doc_with(&["first", "second"]);
    doc.set_space_manager_enabled(SPACE, true, "on-1").unwrap();
    doc.adopt_standing_role(StandingRoleKind::SpaceManager, SPACE, "first", &[]).unwrap();
    doc.reserve_standing_role_hand_off("first", "second", "hand-off-1", Some(SPACE)).unwrap();
    assert!(doc.chat_is_space_manager("second"), "a reserved successor is read-only from the start");
    let refused = doc.set_space_manager_enabled(SPACE, false, "off-1").unwrap_err();
    assert!(refused.contains("handing off"), "{refused}");
    assert!(doc.space_manager_enabled(SPACE));

    doc.rotate_standing_role_for_chat("first", "second").unwrap();
    assert_eq!(doc.space_manager_space_of_chat("first"), None);
    assert_eq!(doc.space_manager_space_of_chat("second").as_deref(), Some(SPACE));
    // The retry now succeeds.
    assert!(doc.set_space_manager_enabled(SPACE, false, "off-1").unwrap().changed);
    assert_eq!(doc.space_manager_space_of_chat("second"), None, "F8: off means no rights");
}

#[test]
fn space_manager_peer_race_converges_and_keeps_both_operations() {
    // F5: one device turns it off while another sets the bulk choice; both
    // writes survive in either order, and replaying either is a no-op.
    let mut a = doc_with(&[]);
    a.set_space_manager_enabled(SPACE, true, "on-1").unwrap();
    let id = standing_role_id(StandingRoleKind::SpaceManager, SPACE);
    let base = a.row(KIND_STANDING_ROLES, &id).unwrap();
    a.take_pushable();
    let mut b = RegistryDoc::new("dev-b");
    let space_row = a.row(KIND_SPACES, SPACE).unwrap();
    let _ = b.apply_rows(1, vec![space_row, base.clone()]);
    a.set_space_manager_enabled(SPACE, false, "off-a").unwrap();
    b.set_space_manager_skip_bulk_confirmation(SPACE, true, "skip-b").unwrap();
    b.set_space_manager_enabled(SPACE, true, "on-b").unwrap();
    let from_a = role_ops(&mut a);
    let from_b = role_ops(&mut b);
    assert!(!from_a.is_empty() && !from_b.is_empty());
    let merge = |first: &[RowOp], second: &[RowOp]| {
        let mut row = Some(base.clone());
        for op in first.iter().chain(second) {
            row = apply_op(row.as_ref(), op).0;
        }
        row.unwrap()
    };
    let ab = merge(&from_a, &from_b);
    let ba = merge(&from_b, &from_a);
    assert_eq!(ab.fields, ba.fields);
    assert!(ab.fields.get("disabledAtMs").is_some_and(|value| !value.is_null()), "b's no-op \"on\" does not undo a's off");
    assert_eq!(ab.fields.get(SKIP_BULK_CONFIRMATION), Some(&json!(true)));
    for op in ["on-1", "off-a", "skip-b", "on-b"] {
        assert!(ab.fields.contains_key(&format!("{OP_FIELD_PREFIX}{op}")), "{op} is recorded");
    }
}

#[test]
fn space_manager_keeps_only_the_newest_operation_markers() {
    let mut doc = doc_with(&[]);
    doc.set_space_manager_enabled(SPACE, true, "on-0").unwrap();
    for n in 0..(KEEP_OPS + 8) {
        doc.set_space_manager_skip_bulk_confirmation(SPACE, n % 2 == 0, &format!("op-{n}")).unwrap();
    }
    let markers = doc
        .space_manager_row_fields(SPACE)
        .unwrap()
        .into_iter()
        .filter(|(key, value)| key.starts_with(OP_FIELD_PREFIX) && !value.is_null())
        .count();
    assert!(markers <= KEEP_OPS, "{markers} markers kept");
}

#[test]
fn space_manager_authority_is_space_scoped_and_read_only() {
    // REQ-44, F10, F12
    let mut doc = doc_with(&["first", "second"]);
    let mut foreign = chat("foreign", "dev-a");
    foreign.space_id = Some("other-space".into());
    doc.upsert_chat(&foreign).unwrap();
    doc.set_space_manager_enabled(SPACE, true, "on-1").unwrap();
    assert!(
        doc.adopt_standing_role(StandingRoleKind::SpaceManager, SPACE, "foreign", &[]).is_err(),
        "a chat of another Space cannot hold it"
    );
    doc.adopt_standing_role(StandingRoleKind::SpaceManager, SPACE, "first", &[]).unwrap();
    assert_eq!(doc.space_manager_space_of_chat("first").as_deref(), Some(SPACE));
    assert_eq!(doc.space_manager_space_of_chat("foreign"), None);
    assert!(doc.manager_runs_read_only("first"));
    assert!(!doc.manager_runs_read_only("foreign"));

    doc.rotate_standing_role_for_chat("first", "second").unwrap();
    assert!(doc.manager_runs_read_only("first"), "a former holder never gains write access");
    assert!(doc.manager_runs_read_only("second"));
    doc.set_space_manager_enabled(SPACE, false, "off-1").unwrap();
    assert!(doc.manager_runs_read_only("second"), "turning it off keeps its last chat read-only");
    assert!(doc.chat_was_space_manager("second"));
}

#[test]
fn the_bulk_choice_needs_the_role_and_defaults_off() {
    // F11 (registry half)
    let mut doc = doc_with(&[]);
    assert!(doc.set_space_manager_skip_bulk_confirmation(SPACE, true, "skip-1").is_err());
    doc.set_space_manager_enabled(SPACE, true, "on-1").unwrap();
    assert!(!doc.space_manager_skips_bulk_confirmation(SPACE));
    doc.set_space_manager_skip_bulk_confirmation(SPACE, true, "skip-1").unwrap();
    assert!(doc.space_manager_skips_bulk_confirmation(SPACE));
    // The retry of an old choice does not undo a newer one.
    doc.set_space_manager_skip_bulk_confirmation(SPACE, false, "skip-2").unwrap();
    doc.set_space_manager_skip_bulk_confirmation(SPACE, true, "skip-1").unwrap();
    assert!(!doc.space_manager_skips_bulk_confirmation(SPACE));
}

#[test]
fn a_missing_space_makes_the_role_inert() {
    // F16
    let mut doc = doc_with(&["first"]);
    assert!(doc.set_space_manager_enabled("no-such-space", true, "on-x").is_err());
    doc.set_space_manager_enabled(SPACE, true, "on-1").unwrap();
    doc.adopt_standing_role(StandingRoleKind::SpaceManager, SPACE, "first", &[]).unwrap();
    doc.delete_space(SPACE).unwrap();
    assert!(!doc.space_manager_enabled(SPACE));
    assert_eq!(doc.space_manager_space_of_chat("first"), None);
}

#[test]
fn older_peer_skips_space_manager_kind() {
    // REQ-46, F6: the row's kind is a new wire value, which a build that
    // predates it drops like any unknown kind (the mechanism this build
    // applies to kinds newer than itself).
    assert_eq!(serde_json::to_value(StandingRoleKind::SpaceManager).unwrap(), json!("spaceManager"));
    let mut doc = doc_with(&[]);
    doc.set_space_manager_enabled(SPACE, true, "on-1").unwrap();
    doc.write(
        KIND_STANDING_ROLES,
        "futureRole:space",
        OpKind::Upsert,
        fields([("id", json!("futureRole:space")), ("role", json!("futureRole")), ("scopeItemId", json!(SPACE))]),
    );
    let roles = doc.standing_roles();
    assert_eq!(roles.len(), 1, "the unknown kind is skipped, the known row stays");
    assert_eq!(roles[0].role, StandingRoleKind::SpaceManager);
}

#[test]
fn a_former_holder_stays_read_only_after_the_chain_trims_it() {
    // T9 follow-up: the chain keeps the newest 64 holders; the mark on the
    // chat's own row keeps the first one read-only after 70 hand-offs.
    let names: Vec<String> = (0..=70).map(|n| format!("c{n}")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut doc = doc_with(&refs);
    doc.set_space_manager_enabled(SPACE, true, "on-1").unwrap();
    doc.adopt_standing_role(StandingRoleKind::SpaceManager, SPACE, "c0", &[]).unwrap();
    for pair in refs.windows(2) {
        doc.rotate_standing_role_for_chat(pair[0], pair[1]).unwrap();
    }
    let role = doc.space_manager(SPACE).unwrap();
    assert_eq!(role.chain.len(), 64);
    assert!(!role.chain.iter().any(|id| id == "c0"), "c0 is trimmed off the chain");
    for name in &refs {
        assert!(doc.chat_was_space_manager(name), "{name}");
        assert!(doc.manager_runs_read_only(name), "{name}");
    }
    let row = doc.overlay_row(KIND_CHATS, "c0").unwrap();
    assert_eq!(row.fields.get(FORMER_SPACE_MANAGER), Some(&json!(SPACE)));
    // Turned off, its last holder keeps it too.
    doc.set_space_manager_enabled(SPACE, false, "off-1").unwrap();
    assert!(doc.chat_was_space_manager("c70"));
    // A chat that never held it is not marked.
    let mut other = chat("never", "dev-a");
    other.space_id = Some(SPACE.into());
    doc.upsert_chat(&other).unwrap();
    assert!(!doc.chat_was_space_manager("never"));
}

#[test]
fn the_holder_mark_survives_a_later_chat_upsert_and_a_peer_without_it() {
    let mut doc = doc_with(&["first", "second"]);
    doc.set_space_manager_enabled(SPACE, true, "on-1").unwrap();
    doc.adopt_standing_role(StandingRoleKind::SpaceManager, SPACE, "first", &[]).unwrap();
    assert_eq!(
        doc.overlay_row(KIND_CHATS, "first").unwrap().fields.get(FORMER_SPACE_MANAGER),
        Some(&json!(SPACE)),
        "adoption marks the new holder"
    );
    // A later full write of the chat (an older peer's rename) keeps the mark.
    let mut renamed = chat("first", "dev-a");
    renamed.space_id = Some(SPACE.into());
    renamed.title = Some("Renamed".into());
    doc.upsert_chat(&renamed).unwrap();
    assert!(doc.overlay_row(KIND_CHATS, "first").unwrap().fields.contains_key(FORMER_SPACE_MANAGER));
    // Another role's adoption writes no mark.
    doc.adopt_standing_role(StandingRoleKind::Assistant, SPACE, "second", &[]).ok();
    assert!(!doc.overlay_row(KIND_CHATS, "second").unwrap().fields.contains_key(FORMER_SPACE_MANAGER));
}

#[test]
fn the_snapshot_carries_the_space_manager_and_its_bulk_choice() {
    // T11: the Roles switch reads the choice back from the Work Outline.
    let mut doc = doc_with(&[]);
    doc.set_space_manager_enabled(SPACE, true, "on-1").unwrap();
    let id = standing_role_id(StandingRoleKind::SpaceManager, SPACE);
    let snapshot = doc.work_outline_snapshot(SPACE, true);
    assert!(snapshot.standing_roles.iter().any(|role| role.id == id), "the Space-scoped role is kept");
    assert!(!snapshot.skips_bulk_confirmation(&id), "off by default");
    assert!(snapshot.skip_bulk_confirmation.is_empty(), "only `true` entries are sent");

    doc.set_space_manager_skip_bulk_confirmation(SPACE, true, "skip-1").unwrap();
    assert!(doc.work_outline_snapshot(SPACE, true).skips_bulk_confirmation(&id));

    doc.set_space_manager_skip_bulk_confirmation(SPACE, false, "skip-2").unwrap();
    assert!(!doc.work_outline_snapshot(SPACE, true).skips_bulk_confirmation(&id));
}

/// `chat_role_flags` reads every chat's role at once for chat ingest; it
/// must agree with the per-chat reads it replaces for every kind of chat.
#[test]
fn chat_role_flags_match_the_per_chat_reads() {
    let ids = [
        "sm-first", "sm-holder", "sm-next", "lead", "reviewer", "verifier", "plain", "other-old",
        "other-new", "provisional", "replaced",
    ];
    let (mut doc, item) = crate::registry::tests::role_doc(&ids[..7]);
    for id in ["other-old", "other-new"] {
        let mut row = chat(id, "dev-a");
        row.space_id = Some("other-space".into());
        doc.upsert_chat(&row).unwrap();
    }
    let mut provisional = chat("provisional", "dev-a");
    provisional.space_id = Some(SPACE.into());
    provisional.standing_role_successor =
        Some(mast_proto::standing_role_provisional_tag(StandingRoleKind::SpaceManager, SPACE));
    doc.upsert_chat(&provisional).unwrap();
    // An ordinary successor marker is not a provisional start.
    let mut replaced = chat("replaced", "dev-a");
    replaced.space_id = Some(SPACE.into());
    replaced.standing_role_successor = Some("plain".into());
    doc.upsert_chat(&replaced).unwrap();

    // On, handed on once (so `sm-first` is a former holder), with a reserved
    // successor.
    doc.set_space_manager_enabled(SPACE, true, "on-1").unwrap();
    doc.adopt_standing_role(StandingRoleKind::SpaceManager, SPACE, "sm-first", &[]).unwrap();
    doc.rotate_standing_role_for_chat("sm-first", "sm-holder").unwrap();
    doc.reserve_standing_role_hand_off("sm-holder", "sm-next", "hand-off-1", Some(SPACE)).unwrap();
    // Off, with a chain.
    doc.set_space_manager_enabled("other-space", true, "on-2").unwrap();
    doc.adopt_standing_role(StandingRoleKind::SpaceManager, "other-space", "other-old", &[]).unwrap();
    doc.rotate_standing_role_for_chat("other-old", "other-new").unwrap();
    doc.set_space_manager_enabled("other-space", false, "off-2").unwrap();
    // Item roles.
    doc.adopt_standing_role(StandingRoleKind::Lead, &item, "lead", &[]).unwrap();
    doc.adopt_standing_role(StandingRoleKind::Reviewer, &item, "reviewer", &[]).unwrap();
    doc.adopt_standing_role(StandingRoleKind::Verifier, &item, "verifier", &[]).unwrap();

    let check = |doc: &RegistryDoc| {
        let flags = doc.chat_role_flags();
        let holders = doc.standing_roles_by_holder();
        assert_eq!(
            holders.len(),
            ids.iter().filter(|id| doc.standing_role_of_chat(id).is_some()).count()
        );
        for id in ids {
            assert_eq!(holders.get(id).cloned(), doc.standing_role_of_chat(id), "{id}");
            assert_eq!(flags.held.get(id).copied(), doc.standing_role_of_chat(id).map(|role| role.role), "{id}");
            assert_eq!(
                flags.space_managers.contains(id),
                doc.chat_is_space_manager(id) || doc.chat_was_space_manager(id),
                "{id}"
            );
        }
        flags
    };
    let flags = check(&doc);
    // The fixture reaches every case.
    assert_eq!(flags.held.get("sm-holder"), Some(&StandingRoleKind::SpaceManager));
    assert_eq!(flags.held.get("lead"), Some(&StandingRoleKind::Lead));
    for id in ["sm-first", "sm-holder", "sm-next", "other-old", "other-new", "provisional"] {
        assert!(flags.space_managers.contains(id), "{id}");
    }
    for id in ["lead", "reviewer", "verifier", "plain", "replaced"] {
        assert!(!flags.space_managers.contains(id), "{id}");
    }
}
