//! RegistryDoc unit tests. The merge cases mirror
//! `edge/src/registry-core.test.ts` — shared vectors; change both together.
//! The typed-API cases mirror `workspace.rs`'s tests so the drop-in claim is
//! tested, not asserted.

use super::*;
use mast_proto::{HarnessId, SandboxLevel, SessionStatus, StandingRoleKind};

fn ts(ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ms).unwrap_or(DateTime::UNIX_EPOCH)
}

fn hlc(ms: i64) -> String {
    encode_hlc(ms, 0, "dev-a")
}

fn hlc_by(ms: i64, device: &str) -> String {
    encode_hlc(ms, 0, device)
}

fn upsert(set: &[(&str, Value)], at: i64) -> RowOp {
    RowOp {
        kind: "chats".into(),
        id: "chat-1".into(),
        op: OpKind::Upsert,
        set: Some(
            set.iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        ),
        hlc: hlc(at),
        clocks: None,
    }
}

fn update(set: &[(&str, Value)], hlc: String) -> RowOp {
    RowOp {
        kind: "chats".into(),
        id: "chat-1".into(),
        op: OpKind::Update,
        set: Some(
            set.iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        ),
        hlc,
        clocks: None,
    }
}

fn delete(at: i64) -> RowOp {
    RowOp {
        kind: "chats".into(),
        id: "chat-1".into(),
        op: OpKind::Delete,
        set: None,
        hlc: hlc(at),
        clocks: None,
    }
}

fn applied(row: Option<&RegistryRow>, op: &RowOp) -> RegistryRow {
    let (next, changed) = apply_op(row, op);
    assert!(changed, "expected op to change the row");
    next.expect("row after change")
}

// ── merge semantics (mirror of registry-core.test.ts) ───────────────────────

#[test]
fn hlc_orders_lexicographically() {
    assert!(hlc(2) > hlc(1));
    assert!(encode_hlc(1, 2, "a") > encode_hlc(1, 1, "a"));
    assert!(encode_hlc(1, 1, "b") > encode_hlc(1, 1, "a"));
    assert!(hlc(10_000) > hlc(999));
}

#[test]
fn hlc_clock_is_monotonic_across_regressions() {
    let mut clock = HlcClock::default();
    let a = clock.next(1_000, "d");
    let b = clock.next(500, "d"); // wall clock went backwards
    let c = clock.next(1_000, "d"); // and stalled
    assert!(b > a);
    assert!(c > b);
}

#[test]
fn upsert_creates_update_never_does() {
    let row = applied(None, &upsert(&[("title", json!("hello"))], 1000));
    assert_eq!(row.fields["title"], json!("hello"));
    let (missing, changed) = apply_op(None, &update(&[("title", json!("x"))], hlc(2000)));
    assert!(!changed);
    assert!(missing.is_none());
}

#[test]
fn field_lww_newer_wins_older_and_ties_lose() {
    let row = applied(
        None,
        &upsert(
            &[("title", json!("hello")), ("archived", json!(false))],
            1000,
        ),
    );
    let (_, changed) = apply_op(Some(&row), &update(&[("title", json!("stale"))], hlc(500)));
    assert!(!changed);
    // Exact replay: strict-> compare makes re-pushes idempotent.
    let (_, changed) = apply_op(
        Some(&row),
        &upsert(
            &[("title", json!("hello")), ("archived", json!(false))],
            1000,
        ),
    );
    assert!(!changed);
    let renamed = applied(
        Some(&row),
        &update(&[("title", json!("renamed"))], hlc_by(2000, "dev-b")),
    );
    assert_eq!(renamed.fields["title"], json!("renamed"));
    assert_eq!(renamed.clocks["archived"], hlc(1000));
}

#[test]
fn same_ms_conflicts_settle_by_device_deterministically() {
    let base = applied(None, &upsert(&[("title", json!("hello"))], 1000));
    let from_a = update(&[("title", json!("A"))], hlc_by(5000, "dev-a"));
    let from_b = update(&[("title", json!("B"))], hlc_by(5000, "dev-b"));
    let ab = apply_op(apply_op(Some(&base), &from_a).0.as_ref(), &from_b)
        .0
        .unwrap();
    let ba = apply_op(apply_op(Some(&base), &from_b).0.as_ref(), &from_a)
        .0
        .unwrap();
    assert_eq!(ab.fields["title"], json!("B"));
    assert_eq!(ba.fields["title"], json!("B"));
}

#[test]
fn null_deletes_fields_with_a_clock() {
    let row = applied(
        None,
        &upsert(&[("title", json!("x")), ("name", json!("y"))], 1000),
    );
    let row = applied(Some(&row), &update(&[("name", Value::Null)], hlc(2000)));
    assert!(!row.fields.contains_key("name"));
    assert_eq!(row.clocks["name"], hlc(2000));
    let (_, changed) = apply_op(Some(&row), &update(&[("name", json!("zombie"))], hlc(1500)));
    assert!(!changed);
}

#[test]
fn delete_only_wins_when_causally_newer() {
    let row = applied(None, &upsert(&[("title", json!("hello"))], 1000));
    let (_, changed) = apply_op(Some(&row), &delete(500));
    assert!(!changed);
    let gone = applied(Some(&row), &delete(2000));
    assert!(gone.deleted);
    assert!(gone.fields.is_empty());
    // Updates never touch tombstones.
    let (_, changed) = apply_op(
        Some(&gone),
        &update(&[("title", json!("ghost"))], hlc(3000)),
    );
    assert!(!changed);
    // Older upsert can't revive; newer revives from ONLY its own fields.
    let (_, changed) = apply_op(Some(&gone), &upsert(&[("title", json!("old"))], 1500));
    assert!(!changed);
    let revived = applied(Some(&gone), &upsert(&[("title", json!("back"))], 4000));
    assert!(!revived.deleted);
    assert_eq!(revived.fields.len(), 1);
    assert_eq!(revived.fields["title"], json!("back"));
}

#[test]
fn delete_on_missing_plants_guard_tombstone() {
    let gone = applied(None, &delete(1000));
    assert!(gone.deleted);
    let (_, changed) = apply_op(Some(&gone), &upsert(&[("title", json!("late"))], 500));
    assert!(!changed);
}

#[test]
fn seed_ops_preserve_original_causality() {
    let row = applied(
        None,
        &upsert(&[("title", json!("old")), ("status", json!("idle"))], 1000),
    );
    let row = applied(
        Some(&row),
        &update(&[("status", json!("working"))], hlc(9000)),
    );
    let seeded = applied(None, &row_to_seed_op(&row));
    assert_eq!(seeded.fields, row.fields);
    assert_eq!(seeded.clocks, row.clocks);
    let (_, changed) = apply_op(
        Some(&seeded),
        &update(&[("status", json!("errored"))], hlc(5000)),
    );
    assert!(!changed);
    // Tombstones round-trip too.
    let gone = applied(None, &delete(7000));
    let reseeded = applied(None, &row_to_seed_op(&gone));
    assert!(reseeded.deleted);
    assert_eq!(reseeded.del_hlc.as_deref(), Some(hlc(7000).as_str()));
}

#[test]
fn wire_shapes_match_the_edge() {
    // The exact JSON the TS side produces/consumes (registry-core.ts).
    let op: RowOp = serde_json::from_value(json!({
        "kind": "chats", "id": "chat-1", "op": "upsert",
        "set": {"title": "hi", "gone": null},
        "hlc": "0000000001000-000000-dev-a",
        "clocks": {"title": "0000000002000-000000-dev-b"}
    }))
    .unwrap();
    assert_eq!(op.op, OpKind::Upsert);
    assert_eq!(op.clock_for("title"), "0000000002000-000000-dev-b");
    assert_eq!(op.clock_for("gone"), "0000000001000-000000-dev-a");
    let row: RegistryRow = serde_json::from_value(json!({
        "kind": "chats", "id": "chat-1", "seq": 7, "deleted": false,
        "fields": {"title": "hi"}, "clocks": {"title": "0000000001000-000000-dev-a"}
    }))
    .unwrap();
    assert_eq!(row.seq, 7);
    let back = serde_json::to_value(&row).unwrap();
    assert_eq!(back["delHlc"], Value::Null); // skipped, not "del_hlc"
    assert!(back.get("del_hlc").is_none());
    let del: RowOp = serde_json::from_value(json!({
        "kind": "chats", "id": "c", "op": "delete", "hlc": "0000000001000-000000-d"
    }))
    .unwrap();
    assert_eq!(del.op, OpKind::Delete);
}

// ── doc lifecycle ───────────────────────────────────────────────────────────

fn device(id: &str, name: &str) -> Device {
    Device {
        id: id.into(),
        name: name.into(),
        platform: "linux".into(),
        last_seen_at: Some(ts(1_000)),
        created_at: Some(ts(500)),
        version: Some("0.1.0".into()),
        cursor_sdk_version: Some("1.0.31".into()),
        capabilities: Vec::new(),
    }
}

pub(super) fn chat(id: &str, device_id: &str) -> Chat {
    Chat {
        id: id.into(),
        device_id: device_id.into(),
        title: Some("First chat".into()),
        archived: false,
        cwd: Some("/tmp/repo".into()),
        branch: Some("main".into()),
        checkout_id: None,
        source_context: None,
        config: Some(ChatConfig { approval_rules: false,
            harness: HarnessId::Mock,
            model: Some("mock-1".into()),
            reasoning: None,
            model_options: Default::default(),
            sandbox: SandboxLevel::WorkspaceWrite,
            auto_approve: false,
        }),
        last_message_preview: None,
        last_message_at: None,
        created_at: ts(2_000),
        harness_session_id: None,
        harness_session_cwd: None,
        actual_model: None,
        scheduled_task: None,
        scheduled_task_info: None,
        standing_role_successor: None,
        launch_role: None,
        hand_off_from: None,
        parent_chat_id: Some("parent-chat".into()),
        side_of: None,
        followup_of: None,
        side_absorbed_through: None,
        space_id: None,
        last_seen_at: None,
        room_gen: None,
        linked_pr_url: None,
        linked_pr_source: None,
        linked_ticket_id: None,
        linked_ticket_source: None,
    }
}

#[test]
fn scheduled_metadata_preserves_the_legacy_name() {
    let mut doc = RegistryDoc::new("dev-a");
    doc.upsert_chat(&chat("scheduled", "dev-a")).unwrap();
    let info = mast_proto::ScheduledChat {
        task_id: "task-id".into(),
        task_name: "Daily".into(),
        run_id: "run-id".into(),
        session_created_at: Some(123),
        ..Default::default()
    };
    assert!(doc.set_chat_scheduled_task_info("scheduled", &info).unwrap());
    let read = doc.chat("scheduled").unwrap().unwrap();
    assert_eq!(read.scheduled_task.as_deref(), Some("Daily"));
    assert_eq!(read.scheduled_task_info.as_ref(), Some(&info));
    doc.upsert_chat(&read).unwrap();
    assert_eq!(doc.chat("scheduled").unwrap().unwrap(), read);
    assert!(!doc.set_chat_scheduled_task_info("missing", &info).unwrap());
}

#[test]
fn launch_role_reads_onto_the_chat_and_survives_an_upsert() {
    let mut doc = RegistryDoc::new("dev-a");
    doc.upsert_chat(&chat("review", "dev-a")).unwrap();
    // A row written before roles were stored has none.
    assert_eq!(doc.chat("review").unwrap().unwrap().launch_role, None);
    assert!(doc.set_chat_launch_role_if_absent("review", "reviewer").unwrap());
    let read = doc.chat("review").unwrap().unwrap();
    assert_eq!(read.launch_role, Some(mast_proto::LaunchRole::Reviewer));
    // A full-row upsert of a copy without the role leaves the engine's marker.
    doc.upsert_chat(&chat("review", "dev-a")).unwrap();
    assert_eq!(
        doc.chat("review").unwrap().unwrap().launch_role,
        Some(mast_proto::LaunchRole::Reviewer)
    );
}

#[test]
fn side_chat_link_and_absorbed_marker_round_trip() {
    let mut doc = RegistryDoc::new("dev-a");
    let mut row = chat("side", "dev-a");
    row.parent_chat_id = None;
    row.side_of = Some("main".into());
    doc.upsert_chat(&row).unwrap();
    assert!(doc.set_chat_side_absorbed_through("side", Some("a1")).unwrap());
    assert!(!doc.set_chat_side_absorbed_through("missing", Some("a1")).unwrap());
    let read = doc.chat("side").unwrap().unwrap();
    assert_eq!(read.side_of.as_deref(), Some("main"));
    assert_eq!(read.side_absorbed_through.as_deref(), Some("a1"));
    assert!(read.is_side_chat() && read.parent_chat_id.is_none());
    assert!(doc.set_chat_side_absorbed_through("side", None).unwrap());
    assert_eq!(doc.chat("side").unwrap().unwrap().side_absorbed_through, None);
    // Rows written before side chats existed read as ordinary chats.
    let old = chat("old", "dev-a");
    doc.upsert_chat(&old).unwrap();
    assert!(!doc.chat("old").unwrap().unwrap().is_side_chat());
}

#[test]
fn hand_off_chat_children_records_provenance_and_replays() {
    let mut doc = RegistryDoc::new("dev-a");
    for id in ["source", "destination", "worker", "archived"] {
        let mut row = chat(id, "dev-a");
        row.space_id = Some("space".into());
        row.parent_chat_id = (id == "worker" || id == "archived").then(|| "source".into());
        row.archived = id == "archived";
        doc.upsert_chat(&row).unwrap();
    }
    let workers = vec![String::from("archived"), String::from("worker")];
    assert_eq!(doc.hand_off_chat_children("source", "destination", "source", 123).unwrap(), (workers.clone(), false));
    assert_eq!(doc.hand_off_chat_children("source", "destination", "source", 999).unwrap(), (workers, true));
    assert_eq!(doc.chat("worker").unwrap().unwrap().parent_chat_id.as_deref(), Some("destination"));
    let archived = doc.chat("archived").unwrap().unwrap();
    assert!(archived.archived);
    assert_eq!(archived.parent_chat_id.as_deref(), Some("destination"));
    let provenance = doc.overlay_row(KIND_CHATS, "destination").unwrap().fields["orchestratorHandOff"].clone();
    assert_eq!(provenance["at"], 123);
}

#[test]
fn undo_chat_hand_off_returns_only_the_moved_workers_and_clears_the_record() {
    let mut doc = RegistryDoc::new("dev-a");
    for (id, parent) in [("source", None), ("destination", None), ("worker", Some("source")), ("own", Some("destination"))] {
        let mut row = chat(id, "dev-a");
        row.space_id = Some("space".into());
        row.parent_chat_id = parent.map(Into::into);
        doc.upsert_chat(&row).unwrap();
    }
    let (workers, _) = doc.hand_off_chat_children("source", "destination", "source", 1).unwrap();
    assert_eq!(workers, ["worker"]);
    assert_eq!(doc.undo_chat_hand_off("source", "destination", &workers).unwrap(), ["worker"]);
    let parent = |doc: &RegistryDoc, id: &str| doc.chat(id).unwrap().unwrap().parent_chat_id;
    assert_eq!(parent(&doc, "worker").as_deref(), Some("source"));
    assert_eq!(parent(&doc, "own").as_deref(), Some("destination"), "a chat the destination held before stays");
    assert_eq!(doc.hand_off_successor("source"), None);
    assert!(!doc.hand_off_recorded("source", "destination"));
    // A fresh hand-off into the same destination is not taken for a replay.
    assert_eq!(doc.hand_off_chat_children("source", "destination", "source", 2).unwrap(), (workers, false));
}

// Two chats with no Space on one device hand off (the Mast Manager); an
// empty Space id counts as none. Another device, or one chat in a Space,
// still refuses.
#[test]
fn hand_off_chat_children_between_spaceless_chats_on_one_device() {
    let mut doc = RegistryDoc::new("dev-a");
    for (id, space, device) in [("mm", None, "dev-a"), ("mm-next", Some(""), "dev-a"), ("away", None, "dev-b"), ("spaced", Some("space"), "dev-a")] {
        let mut row = chat(id, device);
        row.space_id = space.map(str::to_owned);
        doc.upsert_chat(&row).unwrap();
    }
    assert_eq!(doc.hand_off_chat_children("mm", "mm-next", "mm", 1).unwrap(), (Vec::new(), false));
    assert_eq!(doc.hand_off_chat_children("mm-next", "away", "mm-next", 2).unwrap_err(), "chats must belong to the same Space");
    assert_eq!(doc.hand_off_chat_children("mm-next", "spaced", "mm-next", 3).unwrap_err(), "chats must belong to the same Space");
}

#[test]
fn completion_reparent_moves_children_up_without_provenance_and_is_idempotent() {
    let mut doc = chain_doc(&[("mgr", None, false), ("role", Some("mgr"), false), ("w1", Some("role"), false), ("w2", Some("role"), false)]);
    let moved = doc.reparent_chat_children("role", "mgr");
    assert_eq!(moved.len(), 2);
    for id in ["w1", "w2"] {
        assert_eq!(doc.chat(id).unwrap().unwrap().parent_chat_id.as_deref(), Some("mgr"));
    }
    assert!(doc.overlay_row(KIND_CHATS, "mgr").is_none_or(|row| !row.fields.contains_key("orchestratorHandOff")));
    assert!(doc.reparent_chat_children("role", "mgr").is_empty(), "a repeat finds nothing under the role");
    assert!(doc.reparent_chat_children("mgr", "mgr").is_empty());
}

#[test]
fn completion_reparent_to_a_missing_target_moves_nothing() {
    let mut doc = chain_doc(&[("role", None, false), ("w1", Some("role"), false)]);
    assert!(doc.reparent_chat_children("role", "nobody").is_empty());
    assert_eq!(parent_of(&doc, "w1").as_deref(), Some("role"));
}

/// Chats `ids` in one Space on `dev-a`, each `(id, parent, archived)`.
fn chain_doc(chats: &[(&str, Option<&str>, bool)]) -> RegistryDoc {
    let mut doc = RegistryDoc::new("dev-a");
    for (id, parent, archived) in chats {
        let mut row = chat(id, "dev-a");
        row.space_id = Some("space".into());
        row.parent_chat_id = parent.map(str::to_owned);
        row.archived = *archived;
        doc.upsert_chat(&row).unwrap();
    }
    doc
}

fn parent_of(doc: &RegistryDoc, id: &str) -> Option<String> {
    doc.chat(id).unwrap().unwrap().parent_chat_id
}

#[test]
fn replaying_a_hand_off_moves_a_chat_made_under_the_source_since() {
    let mut doc = chain_doc(&[("a", None, false), ("b", None, false), ("early", Some("a"), false)]);
    assert_eq!(doc.hand_off_chat_children("a", "b", "a", 1).unwrap(), (vec!["early".into()], false));
    doc.set_chat_archived("a", true).unwrap();
    // A chat made under `a` after the hand-off, and one restored from the archive.
    let mut late = chat("late", "dev-a");
    late.space_id = Some("space".into());
    late.parent_chat_id = Some("a".into());
    doc.upsert_chat(&late).unwrap();
    assert_eq!(doc.hand_off_chat_children("a", "b", "a", 2).unwrap(), (vec!["early".into()], true));
    assert_eq!(parent_of(&doc, "late").as_deref(), Some("b"));
    // Nothing is redone: a second replay changes nothing and keeps the saved workers.
    assert_eq!(doc.hand_off_chat_children("a", "b", "a", 3).unwrap(), (vec!["early".into()], true));
    assert_eq!(parent_of(&doc, "early").as_deref(), Some("b"));
}

#[test]
fn live_parent_follows_recorded_hand_offs_through_archived_chats() {
    let mut doc = chain_doc(&[("a", None, false), ("b", None, false), ("c", None, false), ("w", Some("a"), false)]);
    doc.hand_off_chat_children("a", "b", "a", 1).unwrap();
    doc.set_chat_archived("a", true).unwrap();
    assert_eq!(doc.live_parent("w").as_deref(), Some("b"));
    doc.hand_off_chat_children("b", "c", "b", 2).unwrap();
    doc.set_chat_archived("b", true).unwrap();
    assert_eq!(doc.live_parent("w").as_deref(), Some("c"));
    // A parent archived without a hand-off is not guessed at.
    let doc = chain_doc(&[("gone", None, true), ("w", Some("gone"), false)]);
    assert_eq!(doc.live_parent("w").as_deref(), Some("gone"));
}

#[test]
fn a_hand_off_chain_that_loops_has_no_live_parent() {
    let mut doc = chain_doc(&[("a", None, true), ("b", None, true), ("w", Some("a"), false)]);
    for (from, to) in [("a", "b"), ("b", "a")] {
        doc.write(KIND_CHATS, to, OpKind::Update, fields([("orchestratorHandOff", json!({
            "fromChatId": from, "actorChatId": from, "at": 1, "workerChatIds": [],
        }))]));
    }
    assert_eq!(doc.live_parent("w"), None);
    assert!(doc.repair_stale_parents().is_empty());
}

#[test]
fn a_worker_left_under_an_archived_predecessor_moves_with_the_next_hand_off() {
    let mut doc = chain_doc(&[("a", None, false), ("b", None, false), ("c", None, false)]);
    doc.hand_off_chat_children("a", "b", "a", 1).unwrap();
    doc.set_chat_archived("a", true).unwrap();
    for (id, archived) in [("stale", false), ("stale-archived", true)] {
        let mut stale = chat(id, "dev-a");
        stale.space_id = Some("space".into());
        stale.parent_chat_id = Some("a".into());
        stale.archived = archived;
        doc.upsert_chat(&stale).unwrap();
    }
    assert_eq!(doc.hand_off_chat_children("b", "c", "b", 2).unwrap(), (vec!["stale".into(), "stale-archived".into()], false));
    assert_eq!(parent_of(&doc, "stale").as_deref(), Some("c"));
    assert_eq!(parent_of(&doc, "stale-archived").as_deref(), Some("c"));
}

#[test]
fn the_stale_parent_repair_is_idempotent_and_leaves_other_chats_alone() {
    let mut doc = chain_doc(&[
        ("a", None, false), ("b", None, false), ("w", Some("a"), false),
        ("gone", None, true), ("orphan", Some("gone"), false),
    ]);
    doc.hand_off_chat_children("a", "b", "a", 1).unwrap();
    doc.set_chat_archived("a", true).unwrap();
    // Made stale after the hand-off, as a restored or late-created worker is.
    doc.write(KIND_CHATS, "w", OpKind::Update, fields([("parentChatId", json!("a"))]));
    assert_eq!(doc.repair_stale_parents(), vec!["w".to_string()]);
    assert_eq!(parent_of(&doc, "w").as_deref(), Some("b"));
    assert_eq!(parent_of(&doc, "orphan").as_deref(), Some("gone"));
    assert!(doc.repair_stale_parents().is_empty());
}

#[test]
fn a_hand_off_successor_reads_back_the_chat_it_continues() {
    let mut doc = chain_doc(&[("a", None, false), ("b", None, false)]);
    assert_eq!(doc.chat("b").unwrap().unwrap().hand_off_from, None);
    doc.hand_off_chat_children("a", "b", "a", 1).unwrap();
    assert_eq!(doc.chat("b").unwrap().unwrap().hand_off_from.as_deref(), Some("a"));
    assert_eq!(doc.chat("a").unwrap().unwrap().hand_off_from, None);
    // A chat payload from before the field existed still reads.
    let old: mast_proto::Chat = serde_json::from_value({
        let mut value = serde_json::to_value(doc.chat("a").unwrap().unwrap()).unwrap();
        value.as_object_mut().unwrap().remove("handOffFrom");
        value
    }).unwrap();
    assert_eq!(old.hand_off_from, None);
}

#[test]
fn hand_off_chat_children_refuses_archived_cross_space_and_child() {
    let mut doc = RegistryDoc::new("dev-a");
    for (id, space, parent, archived) in [
        ("source", "one", None, false),
        ("other", "two", None, false),
        ("child", "one", Some("source"), false),
        ("grandchild", "one", Some("child"), false),
        ("archived", "one", None, true),
    ] {
        let mut row = chat(id, "dev-a");
        row.space_id = Some(space.into());
        row.parent_chat_id = parent.map(str::to_owned);
        row.archived = archived;
        doc.upsert_chat(&row).unwrap();
    }
    for destination in ["other", "child", "grandchild", "archived"] {
        assert!(doc.hand_off_chat_children("source", destination, "source", 1).is_err());
    }
    assert!(doc.hand_off_chat_children("archived", "source", "archived", 1).is_err());
    assert_eq!(doc.chat("child").unwrap().unwrap().parent_chat_id.as_deref(), Some("source"));
}

/// A registry with one Space on `dev-a`, a work item to scope roles to, and
/// the given chats in that Space. Returns the doc and the item id.
pub(super) fn role_doc(ids: &[&str]) -> (RegistryDoc, String) {
    use mast_proto::work_outline::{
        CreateWorkItemParams, WorkOutlineActor, WorkOutlineActorKind, WorkOutlineMutation,
        WorkOutlinePlacement,
    };
    let mut doc = RegistryDoc::new("dev-a");
    doc.upsert_space(&space("space", "dev-a", "/tmp/role")).unwrap();
    doc.upsert_space(&space("other-space", "dev-a", "/tmp/other")).unwrap();
    let actor = WorkOutlineActor {
        kind: WorkOutlineActorKind::User,
        device_id: "dev-a".into(),
        chat_id: None,
        message_id: None,
    };
    let item = doc
        .apply_work_outline_mutation(
            &WorkOutlineMutation::CreateWorkItem(CreateWorkItemParams {
                space_id: "space".into(),
                parent_work_item_id: None,
                placement: WorkOutlinePlacement::Last,
                title: "Manager".into(),
                description: None,
                status: None,
                operation_id: "role-item".into(),
            }),
            &actor,
            1_700_000_000_000,
        )
        .unwrap()
        .work_item_id
        .unwrap();
    for id in ids {
        let mut row = chat(id, "dev-a");
        row.space_id = Some("space".into());
        doc.upsert_chat(&row).unwrap();
    }
    (doc, item)
}

#[test]
fn abandoning_a_hand_off_to_a_deleted_successor_brings_its_workers_back() {
    let (mut doc, item) = role_doc(&["first", "second", "worker"]);
    let mut worker = doc.chat("worker").unwrap().unwrap();
    worker.parent_chat_id = Some("first".into());
    doc.upsert_chat(&worker).unwrap();
    doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    doc.reserve_standing_role_hand_off("first", "second", "op-second", Some("space")).unwrap();
    doc.hand_off_chat_children("first", "second", "first", 1).unwrap();
    assert_eq!(doc.chat("worker").unwrap().unwrap().parent_chat_id.as_deref(), Some("second"));
    // The successor's chat is deleted before it took the role.
    assert!(doc.delete_chat("second").unwrap());
    assert_eq!(doc.abandon_standing_role_hand_off("first", "second", "op-second").unwrap(), vec!["worker".to_owned()]);
    assert_eq!(doc.chat("worker").unwrap().unwrap().parent_chat_id.as_deref(), Some("first"));
    assert!(doc.pending_standing_hand_off(StandingRoleKind::Manager, &item).is_none());
}

#[test]
fn the_completion_marker_is_set_once_and_survives_a_holder_rotation() {
    let (mut doc, item) = role_doc(&["first", "second"]);
    doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    assert!(!doc.standing_role_completion_notified(StandingRoleKind::Manager, &item));
    doc.set_standing_role_completion_notified(StandingRoleKind::Manager, &item, true).unwrap();
    doc.set_standing_role_completion_notified(StandingRoleKind::Manager, &item, true).unwrap();
    assert!(doc.standing_role_completion_notified(StandingRoleKind::Manager, &item));
    assert!(doc.set_standing_role_completion_notified(StandingRoleKind::Lead, &item, true).is_err(), "no such role");
    doc.set_standing_role_completion_notified(StandingRoleKind::Manager, &item, false).unwrap();
    assert!(!doc.standing_role_completion_notified(StandingRoleKind::Manager, &item), "a reopened item clears it");
}

#[test]
fn adopting_a_vacated_role_clears_the_completion_marker() {
    let (mut doc, item) = role_doc(&["first"]);
    // A settings write leaves a role row with no holder.
    doc.set_manager_read_only(&item, false, "op-read-only").unwrap();
    assert_eq!(doc.standing_role_chat(StandingRoleKind::Manager, &item), None);
    doc.set_standing_role_completion_notified(StandingRoleKind::Manager, &item, true).unwrap();
    doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    assert_eq!(doc.standing_role_chat(StandingRoleKind::Manager, &item).as_deref(), Some("first"));
    assert!(!doc.standing_role_completion_notified(StandingRoleKind::Manager, &item), "the new holder is told again");
}

#[test]
fn standing_role_adoption_is_idempotent_and_refuses_a_second_holder() {
    let (mut doc, item) = role_doc(&["first", "other"]);
    let role = doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    assert_eq!(role.id, format!("manager:{item}"));
    assert_eq!(role.chain, ["first"]);
    assert_eq!(doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap(), role);
    assert!(doc.adopt_standing_role(StandingRoleKind::Manager, &item, "other", &[]).is_err());
    assert_eq!(doc.standing_role_chat(StandingRoleKind::Manager, &item).as_deref(), Some("first"));
    // Roles of different kinds are independent records, but one chat holds one role.
    assert_eq!(doc.standing_role_chat(StandingRoleKind::Assistant, &item), None);
    assert!(doc.adopt_standing_role(StandingRoleKind::Assistant, &item, "first", &[]).is_err());
    doc.adopt_standing_role(StandingRoleKind::Assistant, &item, "other", &[]).unwrap();
    assert_eq!(doc.standing_roles().len(), 2);
    assert_eq!(doc.standing_role_of_chat("other").unwrap().role, StandingRoleKind::Assistant);
}

#[test]
fn standing_role_adoption_validates_scope_owner_and_size() {
    use mast_proto::{StandingRoleModel, MAX_FALLBACK_CHAIN};
    let (mut doc, item) = role_doc(&["first", "archived", "foreign", "elsewhere"]);
    // Unknown scope item.
    assert!(doc.adopt_standing_role(StandingRoleKind::Manager, "no-such-item", "first", &[]).is_err());
    // A chat in another Space than the scope item.
    let mut elsewhere = doc.chat("elsewhere").unwrap().unwrap();
    elsewhere.space_id = Some("other-space".into());
    doc.upsert_chat(&elsewhere).unwrap();
    assert!(doc.adopt_standing_role(StandingRoleKind::Manager, &item, "elsewhere", &[]).is_err());
    // A chat hosted by a device that does not own its Space.
    let mut foreign = doc.chat("foreign").unwrap().unwrap();
    foreign.device_id = "dev-b".into();
    doc.upsert_chat(&foreign).unwrap();
    assert!(doc.adopt_standing_role(StandingRoleKind::Manager, &item, "foreign", &[]).is_err());
    // Archived chats, and fallback chains the registry op could not carry.
    doc.set_chat_archived("archived", true).unwrap();
    assert!(doc.adopt_standing_role(StandingRoleKind::Manager, &item, "archived", &[]).is_err());
    let entry = |harness: &str| StandingRoleModel { harness: harness.into(), model: None };
    let too_many: Vec<_> = (0..=MAX_FALLBACK_CHAIN).map(|n| entry(&format!("h{n}"))).collect();
    assert!(doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &too_many).is_err());
    let too_long = [entry(&"h".repeat(10_000))];
    assert!(doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &too_long).is_err());
    // Nothing was written by any refusal, and a bounded chain is accepted.
    assert!(doc.standing_roles().is_empty());
    let ok: Vec<_> = (0..MAX_FALLBACK_CHAIN).map(|n| entry(&format!("h{n}"))).collect();
    assert_eq!(doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &ok).unwrap().fallback_chain.len(), MAX_FALLBACK_CHAIN);
}

#[test]
fn rotating_a_standing_role_leaves_one_current_chat_and_hides_the_predecessor() {
    let (mut doc, item) = role_doc(&["first", "second", "third"]);
    doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    let (role, replayed) = doc.rotate_standing_role(StandingRoleKind::Manager, &item, "first", "second").unwrap();
    assert!(!replayed);
    assert_eq!(role.current_chat_id.as_deref(), Some("second"));
    assert_eq!(role.chain, ["first", "second"]);
    let first = doc.chat("first").unwrap().unwrap();
    assert!(first.archived && first.is_standing_role_predecessor());
    assert_eq!(first.standing_role_successor.as_deref(), Some("second"));
    let second = doc.chat("second").unwrap().unwrap();
    assert!(!second.archived && !second.is_standing_role_predecessor());

    // A retried rotation changes nothing; a stale source is refused.
    let (again, replayed) = doc.rotate_standing_role(StandingRoleKind::Manager, &item, "first", "second").unwrap();
    assert!(replayed);
    assert_eq!(again, role);
    assert!(doc.rotate_standing_role(StandingRoleKind::Manager, &item, "first", "third").is_err());

    let (role, _) = doc.rotate_standing_role(StandingRoleKind::Manager, &item, "second", "third").unwrap();
    assert_eq!(role.chain, ["first", "second", "third"]);
    assert_eq!(role.predecessors(), ["first", "second"]);
    let visible: Vec<_> = doc
        .read_chats()
        .unwrap()
        .into_iter()
        .filter(|c| !c.archived && !c.is_standing_role_predecessor())
        .map(|c| c.id)
        .collect();
    assert_eq!(visible, ["third"]);
    assert_eq!(doc.standing_role_of_chat("first"), None);
}

#[test]
fn a_rotation_reaches_other_devices_as_one_batch() {
    let (mut doc, item) = role_doc(&["first", "second"]);
    doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    doc.take_pushable();
    doc.rotate_standing_role(StandingRoleKind::Manager, &item, "first", "second").unwrap();
    let batches = doc.take_pushable();
    let rotation: Vec<_> = batches
        .iter()
        .filter(|batch| batch.ops.iter().any(|op| op.kind == KIND_STANDING_ROLES))
        .collect();
    assert_eq!(rotation.len(), 1, "the role row and the predecessor ride one batch");
    let kinds: Vec<_> = rotation[0].ops.iter().map(|op| (op.kind.as_str(), op.id.as_str())).collect();
    assert!(kinds.contains(&(KIND_CHATS, "first")));
    assert!(kinds.iter().any(|(kind, _)| *kind == KIND_STANDING_ROLES));
    let marker = rotation[0].ops.iter().find(|op| op.kind == KIND_CHATS).unwrap();
    let set = marker.set.as_ref().unwrap();
    assert_eq!(set["standingRoleSuccessor"], "second");
    assert_eq!(set["archived"], true);
}

#[test]
fn stale_chat_upserts_cannot_clear_the_predecessor_marker() {
    let (mut doc, item) = role_doc(&["first", "second"]);
    doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    let stale = doc.chat("first").unwrap().unwrap();
    doc.rotate_standing_role(StandingRoleKind::Manager, &item, "first", "second").unwrap();
    doc.upsert_chat(&stale).unwrap();
    assert_eq!(doc.chat("first").unwrap().unwrap().standing_role_successor.as_deref(), Some("second"));
}

#[test]
fn standing_role_rotation_refuses_unsafe_destinations() {
    let (mut doc, item) = role_doc(&["first", "second", "archived", "elsewhere"]);
    doc.set_chat_archived("archived", true).unwrap();
    let mut elsewhere = doc.chat("elsewhere").unwrap().unwrap();
    elsewhere.space_id = Some("other-space".into());
    doc.upsert_chat(&elsewhere).unwrap();
    doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    for destination in ["archived", "elsewhere", "missing", "first"] {
        assert!(
            doc.rotate_standing_role(StandingRoleKind::Manager, &item, "first", destination).is_err(),
            "{destination}"
        );
    }
    assert!(doc.rotate_standing_role(StandingRoleKind::Manager, &item, "second", "first").is_err());
    assert!(doc.rotate_standing_role(StandingRoleKind::Assistant, &item, "first", "second").is_err());
    assert!(!doc.chat("first").unwrap().unwrap().archived);
}

#[test]
fn standing_role_hand_off_check_rejects_stale_and_invalid_without_writing() {
    let (mut doc, item) = role_doc(&["first", "second", "third", "plain", "archived"]);
    doc.set_chat_archived("archived", true).unwrap();
    doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    // Ordinary chats are never constrained.
    assert_eq!(doc.check_standing_role_hand_off("plain", "second", None), Ok(()));
    assert_eq!(doc.rotate_standing_role_for_chat("plain", "second").unwrap(), None);
    // Invalid destinations and a missing future chat in another Space fail up front.
    assert!(doc.check_standing_role_hand_off("first", "archived", None).is_err());
    assert!(doc.check_standing_role_hand_off("first", "first", None).is_err());
    assert!(doc.check_standing_role_hand_off("first", "future", Some("other-space")).is_err());
    assert_eq!(doc.check_standing_role_hand_off("first", "future", Some("space")), Ok(()));
    assert_eq!(doc.standing_role_chat(StandingRoleKind::Manager, &item).as_deref(), Some("first"));
    assert!(!doc.chat("first").unwrap().unwrap().archived);

    doc.rotate_standing_role_for_chat("first", "second").unwrap().unwrap();
    // A replay passes; a second, different successor is an error, not an ordinary hand-off.
    assert_eq!(doc.check_standing_role_hand_off("first", "second", None), Ok(()));
    assert!(doc.check_standing_role_hand_off("first", "third", None).is_err());
    assert!(doc.rotate_standing_role_for_chat("first", "third").is_err());
    assert_eq!(doc.standing_role_chat(StandingRoleKind::Manager, &item).as_deref(), Some("second"));
    // The replay of an older hand-off after the role moved on is harmless.
    doc.rotate_standing_role_for_chat("second", "third").unwrap().unwrap();
    assert_eq!(doc.rotate_standing_role_for_chat("first", "second").unwrap(), None);
    assert_eq!(doc.check_standing_role_hand_off("first", "second", None), Ok(()));
}

#[test]
fn an_agent_hand_off_moves_the_managers_pin_to_the_successor() {
    let (mut doc, item) = role_doc(&["first", "second", "other"]);
    doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    for id in ["first", "other"] {
        doc.change_sidebar_pin(&mast_proto::SidebarPinChange::Pin {
            session_id: id.into(),
            after: None,
            before: None,
        })
        .unwrap();
    }
    let before = doc.sidebar_preferences().unwrap().pinned_session_ids;
    doc.hand_off_chat_children("first", "second", "first", 1).unwrap();
    doc.rotate_standing_role_for_chat("first", "second").unwrap().unwrap();
    let pins = doc.sidebar_preferences().unwrap().pinned_session_ids;
    let at = before.iter().position(|id| id == "first").unwrap();
    assert_eq!(pins.len(), before.len());
    assert_eq!(pins[at], "second", "the successor takes the predecessor's place");
    assert!(!pins.iter().any(|id| id == "first"), "no stale pin on the predecessor");
    assert!(pins.iter().any(|id| id == "other"));

    // A replay leaves the pins alone.
    doc.rotate_standing_role_for_chat("first", "second").unwrap().unwrap();
    assert_eq!(doc.sidebar_preferences().unwrap().pinned_session_ids, pins);
    // So does a user edit made after the hand-off, even when it is replayed.
    doc.change_sidebar_pin(&mast_proto::SidebarPinChange::Unpin { session_id: "second".into() }).unwrap();
    doc.change_sidebar_pin(&mast_proto::SidebarPinChange::Pin {
        session_id: "first".into(),
        after: None,
        before: None,
    })
    .unwrap();
    let edited = doc.sidebar_preferences().unwrap().pinned_session_ids;
    doc.rotate_standing_role_for_chat("first", "second").unwrap().unwrap();
    assert_eq!(doc.sidebar_preferences().unwrap().pinned_session_ids, edited);

    let done = doc.completed_sidebar_handoffs();
    assert!(done.iter().any(|d| d.successor == "second" && d.automatic));
}

#[test]
fn completed_sidebar_handoffs_follow_the_chain_instead_of_successor_ids() {
    let (mut doc, item) = role_doc(&["first", "z-middle", "a-last"]);
    doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    doc.change_sidebar_pin(&mast_proto::SidebarPinChange::Pin {
        session_id: "first".into(),
        after: None,
        before: None,
    })
    .unwrap();
    for (from, to) in [("first", "z-middle"), ("z-middle", "a-last")] {
        doc.hand_off_chat_children(from, to, from, 1).unwrap();
        doc.rotate_standing_role_for_chat(from, to).unwrap().unwrap();
    }
    let completions = doc.completed_sidebar_handoffs();
    let edges: Vec<_> = completions
        .iter()
        .map(|handoff| (handoff.source.as_str(), handoff.successor.as_str()))
        .collect();
    assert_eq!(edges, [("first", "z-middle"), ("z-middle", "a-last")]);
    assert_eq!(doc.sidebar_preferences().unwrap().pinned_session_ids, ["a-last"]);
}

#[test]
fn an_agent_hand_off_removes_the_old_pin_when_the_successor_is_already_pinned() {
    let (mut doc, item) = role_doc(&["first", "second", "other"]);
    doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    for id in ["first", "other", "second"] {
        doc.change_sidebar_pin(&mast_proto::SidebarPinChange::Pin {
            session_id: id.into(),
            after: None,
            before: None,
        })
        .unwrap();
    }
    let expected: Vec<_> = doc.sidebar_preferences().unwrap().pinned_session_ids
        .into_iter().filter(|id| id != "first").collect();
    doc.hand_off_chat_children("first", "second", "first", 1).unwrap();
    doc.rotate_standing_role_for_chat("first", "second").unwrap().unwrap();
    assert_eq!(doc.sidebar_preferences().unwrap().pinned_session_ids, expected);
}

#[test]
fn an_unpinned_manager_hand_off_pins_nothing() {
    let (mut doc, item) = role_doc(&["first", "second"]);
    doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    doc.rotate_standing_role_for_chat("first", "second").unwrap().unwrap();
    assert!(doc.sidebar_preferences().is_none_or(|p| p.pinned_session_ids.is_empty()));
}

#[test]
fn a_chain_edit_made_during_a_hand_off_survives_the_role_rotation() {
    use mast_proto::StandingRoleModel;
    let model = |harness: &str| StandingRoleModel { harness: harness.into(), model: None };
    let (mut doc, item) = role_doc(&["first", "second"]);
    doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[model("codex")]).unwrap();
    // Reserved but not rotated: the user edits the chain, then the rotation writes the role row.
    doc.reserve_standing_role_hand_off("first", "second", "op-second", Some("space")).unwrap();
    doc.set_manager_fallback_chain(&item, &[model("cursor"), model("codex")], "edit-1").unwrap();
    doc.rotate_standing_role_for_chat("first", "second").unwrap().unwrap();
    let role = doc.standing_role(StandingRoleKind::Manager, &item).unwrap();
    assert_eq!(role.fallback_chain, vec![model("cursor"), model("codex")], "the edit is kept");
    assert_eq!(role.current_chat_id.as_deref(), Some("second"));
    // A retried edit applies once, even after a later one.
    doc.set_manager_fallback_chain(&item, &[], "edit-2").unwrap();
    doc.set_manager_fallback_chain(&item, &[model("cursor")], "edit-1").unwrap();
    assert!(doc.standing_role(StandingRoleKind::Manager, &item).unwrap().fallback_chain.is_empty());
}

/// The fields every pushed write to the role row carries, across batches.
fn role_row_fields(doc: &mut RegistryDoc) -> Vec<String> {
    doc.take_pushable()
        .iter()
        .flat_map(|batch| batch.ops.iter())
        .filter(|op| op.kind == KIND_STANDING_ROLES)
        .flat_map(|op| op.set.iter().flat_map(|set| set.keys().cloned()))
        .collect()
}

const ROLE_SETTING_FIELDS: [&str; 4] = ["readOnly", "readOnlyOps", "workerModel", "fallbackChain"];

#[test]
fn a_setting_chosen_before_any_manager_survives_adoption_and_a_retried_toggle_still_applies_once() {
    let (mut doc, item) = role_doc(&["first", "second"]);
    // The upgrade path: the user turned it off while the project had no Manager.
    doc.set_manager_read_only(&item, false, "off-1").unwrap();
    doc.take_pushable();
    let role = doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    assert_eq!(role.read_only, Some(false), "the adopted role keeps the choice");
    assert!(!doc.manager_runs_read_only("first"));
    // Adoption writes who holds the role and nothing of its settings, so a
    // setting changed on another device and not yet synced cannot be undone by it.
    let written = role_row_fields(&mut doc);
    assert!(written.iter().any(|field| field == "currentChatId"), "{written:?}");
    for setting in ROLE_SETTING_FIELDS {
        assert!(!written.iter().any(|field| field == setting), "adoption wrote {setting}: {written:?}");
    }
    // The operation ids seen before adoption are still seen.
    doc.set_manager_read_only(&item, true, "on-1").unwrap();
    assert!(doc.manager_runs_read_only("first"));
    doc.set_manager_read_only(&item, false, "off-1").unwrap();
    assert!(doc.manager_runs_read_only("first"), "a retry of the pre-adoption operation applies nothing");
    // A replayed adoption is a no-op, and a restart keeps all of it.
    doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    let mut restarted = RegistryDoc::from_bytes(&doc.to_bytes().unwrap(), "dev-a").unwrap();
    restarted.set_manager_read_only(&item, false, "on-1").unwrap();
    restarted.set_manager_read_only(&item, false, "off-1").unwrap();
    assert!(restarted.manager_runs_read_only("first"), "retries after a restart apply nothing");
    restarted.set_manager_read_only(&item, false, "off-2").unwrap();
    assert!(!restarted.manager_runs_read_only("first"));
}

#[test]
fn a_setting_chosen_on_one_device_survives_an_adoption_made_from_a_view_that_never_saw_it() {
    let model = |harness: &str| mast_proto::StandingRoleModel { harness: harness.into(), model: None };
    let (mut a, item) = role_doc(&["first"]);
    let mut b = RegistryDoc::from_bytes(&a.to_bytes().unwrap(), "dev-b").unwrap();
    let role_id = mast_proto::standing_role_id(StandingRoleKind::Manager, &item);
    // Device A turns the setting off while the project has no Manager; device
    // B has not synced and adopts the chat later by the clock.
    a.set_manager_read_only(&item, false, "off-1").unwrap();
    a.set_manager_fallback_chain(&item, &[model("cursor")], "chain-1").unwrap();
    b.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    let from_a = a.row(KIND_STANDING_ROLES, &role_id).unwrap();
    let from_b = b.row(KIND_STANDING_ROLES, &role_id).unwrap();
    let _ = a.apply_rows(1, vec![from_b]);
    let _ = b.apply_rows(1, vec![from_a]);
    for (name, doc) in [("a", &a), ("b", &b)] {
        let role = doc.standing_role(StandingRoleKind::Manager, &item).unwrap();
        assert_eq!(role.read_only, Some(false), "{name} kept the choice");
        assert_eq!(role.fallback_chain, vec![model("cursor")], "{name} kept the fallback chain");
        assert_eq!(role.current_chat_id.as_deref(), Some("first"), "{name} sees the holder");
    }
    // The other way round: B adopts first, then A's placeholder arrives later by the clock.
    let (mut a, item) = role_doc(&["first"]);
    let mut b = RegistryDoc::from_bytes(&a.to_bytes().unwrap(), "dev-b").unwrap();
    let role_id = mast_proto::standing_role_id(StandingRoleKind::Manager, &item);
    b.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    a.set_manager_read_only(&item, false, "off-1").unwrap();
    let from_a = a.row(KIND_STANDING_ROLES, &role_id).unwrap();
    let from_b = b.row(KIND_STANDING_ROLES, &role_id).unwrap();
    let _ = a.apply_rows(1, vec![from_b]);
    let _ = b.apply_rows(1, vec![from_a]);
    for (name, doc) in [("a", &a), ("b", &b)] {
        let role = doc.standing_role(StandingRoleKind::Manager, &item).unwrap();
        assert_eq!(role.read_only, Some(false), "{name} kept the choice");
        assert_eq!(role.current_chat_id.as_deref(), Some("first"), "a placeholder never unseats a holder ({name})");
    }
}

#[test]
fn the_activated_first_start_follows_a_setting_chosen_before_it_and_keeps_it() {
    let (mut doc, item) = role_doc(&["first"]);
    doc.set_manager_read_only(&item, false, "off-1").unwrap();
    let mut row = doc.chat("first").unwrap().unwrap();
    row.standing_role_successor = Some(mast_proto::standing_role_provisional_marker(StandingRoleKind::Manager, &item, "op-first"));
    doc.upsert_chat(&row).unwrap();
    assert!(doc.chat_is_manager("first"), "restricted before anything adopted it");
    assert!(!doc.manager_runs_read_only("first"), "and the project's choice already applies");
    assert_eq!(doc.manager_scope_item_of_chat("first").as_deref(), Some(item.as_str()));
    doc.take_pushable();
    doc.activate_standing_role_chat(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    assert!(!doc.manager_runs_read_only("first"));
    let written = role_row_fields(&mut doc);
    for setting in ROLE_SETTING_FIELDS {
        assert!(!written.iter().any(|field| field == setting), "activation wrote {setting}: {written:?}");
    }
    doc.set_manager_read_only(&item, false, "off-1").unwrap();
    doc.set_manager_read_only(&item, true, "on-1").unwrap();
    doc.set_manager_read_only(&item, false, "off-1").unwrap();
    assert!(doc.manager_runs_read_only("first"));
}

#[test]
fn a_setting_changed_during_a_hand_off_is_kept_and_the_successor_follows_it() {
    let (mut doc, item) = role_doc(&["first", "second"]);
    doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    assert!(doc.manager_runs_read_only("first"), "on by default");
    assert!(!doc.manager_runs_read_only("second"), "no Manager yet");
    doc.reserve_standing_role_hand_off("first", "second", "op-second", Some("space")).unwrap();
    assert!(doc.manager_runs_read_only("second"), "the reserved successor is restricted at once");
    // The user edits between the reservation and the rotation.
    doc.set_manager_read_only(&item, false, "off-1").unwrap();
    assert!(!doc.manager_runs_read_only("second"), "the reserved successor follows the choice");
    doc.take_pushable();
    doc.rotate_standing_role_for_chat("first", "second").unwrap().unwrap();
    let role = doc.standing_role(StandingRoleKind::Manager, &item).unwrap();
    assert_eq!(role.read_only, Some(false), "the edit is kept");
    assert_eq!(role.current_chat_id.as_deref(), Some("second"));
    assert!(!doc.manager_runs_read_only("second"));
    assert!(!doc.manager_runs_read_only("first"), "a superseded chat is no Manager and never read-only");
    let written = role_row_fields(&mut doc);
    for setting in ROLE_SETTING_FIELDS {
        assert!(!written.iter().any(|field| field == setting), "rotation wrote {setting}: {written:?}");
    }
    // The retried operations still apply once.
    doc.set_manager_read_only(&item, true, "on-1").unwrap();
    doc.set_manager_read_only(&item, false, "off-1").unwrap();
    assert!(doc.manager_runs_read_only("second"));
}

#[test]
fn a_chat_is_the_manager_of_a_project_while_it_holds_will_hold_or_is_starting_its_role() {
    let (mut doc, item) = role_doc(&["first", "second", "plain", "starting"]);
    assert_eq!(doc.manager_scope_item_of_chat("first"), None);
    // A first start counts before the project has any role record.
    let mut starting = doc.chat("starting").unwrap().unwrap();
    starting.standing_role_successor =
        Some(mast_proto::standing_role_provisional_marker(StandingRoleKind::Manager, &item, "op-starting"));
    doc.upsert_chat(&starting).unwrap();
    assert_eq!(doc.manager_scope_item_of_chat("starting").as_deref(), Some(item.as_str()));
    doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    assert_eq!(doc.manager_scope_item_of_chat("first").as_deref(), Some(item.as_str()));
    assert_eq!(doc.manager_scope_item_of_chat("second"), None);
    doc.reserve_standing_role_hand_off("first", "second", "op-second", Some("space")).unwrap();
    assert_eq!(doc.manager_scope_item_of_chat("second").as_deref(), Some(item.as_str()), "the reserved successor");
    assert_eq!(doc.manager_scope_item_of_chat("plain"), None);
    doc.rotate_standing_role_for_chat("first", "second").unwrap().unwrap();
    assert_eq!(doc.manager_scope_item_of_chat("first"), None, "a predecessor manages nothing");
    assert_eq!(doc.manager_scope_item_of_chat("second").as_deref(), Some(item.as_str()));
}

#[test]
fn a_part_done_hand_off_blocks_other_successors_and_survives_restart() {
    let (mut doc, item) = role_doc(&["first", "second", "third", "fourth"]);
    doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    // Reserved, nothing moved yet: another successor may replace it.
    doc.reserve_standing_role_hand_off("first", "second", "op-second", Some("space")).unwrap();
    doc.reserve_standing_role_hand_off("first", "second", "op-second", Some("space")).unwrap();
    let pending = doc.pending_standing_hand_off(StandingRoleKind::Manager, &item).unwrap();
    assert_eq!((pending.from_chat_id.as_str(), pending.to_chat_id.as_str()), ("first", "second"));
    assert_eq!(doc.standing_role(StandingRoleKind::Manager, &item).unwrap().state, mast_proto::StandingRoleState::HandingOff);
    doc.reserve_standing_role_hand_off("first", "third", "op-third", Some("space")).unwrap();
    assert_eq!(doc.pending_standing_hand_off(StandingRoleKind::Manager, &item).unwrap().to_chat_id, "third");

    // Workers moved to `fourth`: now only that hand-off may finish, across a restart too.
    doc.reserve_standing_role_hand_off("first", "fourth", "op-fourth", Some("space")).unwrap();
    doc.hand_off_chat_children("first", "fourth", "first", 1).unwrap();
    let bytes = doc.to_bytes().unwrap();
    let mut restarted = RegistryDoc::from_bytes(&bytes, "dev-a").unwrap();
    assert!(restarted.reserve_standing_role_hand_off("first", "third", "op-third", Some("space")).is_err());
    assert!(restarted.check_standing_role_hand_off("first", "third", None).is_err());
    assert!(restarted.rotate_standing_role_for_chat("first", "third").is_err());
    assert_eq!(restarted.standing_role_chat(StandingRoleKind::Manager, &item).as_deref(), Some("first"));
    assert_eq!(restarted.part_done_hand_off_from("first").unwrap().operation_id, "op-fourth");
    // The same operation finishes it, and the reservation is cleared.
    restarted.reserve_standing_role_hand_off("first", "fourth", "op-fourth", Some("space")).unwrap();
    restarted.rotate_standing_role_for_chat("first", "fourth").unwrap().unwrap();
    assert_eq!(restarted.pending_standing_hand_off(StandingRoleKind::Manager, &item), None);
    let role = restarted.standing_role(StandingRoleKind::Manager, &item).unwrap();
    assert_eq!(role.state, mast_proto::StandingRoleState::Idle);
    assert_eq!(role.current_chat_id.as_deref(), Some("fourth"));
}

#[test]
fn replacing_a_reservation_hides_its_provisional_successor() {
    let (mut doc, item) = role_doc(&["first", "second", "third"]);
    doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    // `second` exists (the launch created it) but never got workers or a turn.
    doc.reserve_standing_role_hand_off("first", "second", "op-second", Some("space")).unwrap();
    assert_eq!(doc.part_done_hand_off_from("first"), None, "nothing moved yet");
    doc.reserve_standing_role_hand_off("first", "third", "op-third", Some("space")).unwrap();
    assert!(doc.chat("second").unwrap().unwrap().archived, "the abandoned successor is hidden");
    assert!(!doc.chat("third").unwrap().unwrap().archived);
    assert_eq!(doc.pending_standing_hand_off(StandingRoleKind::Manager, &item).unwrap().to_chat_id, "third");
}

#[test]
fn a_rotation_beats_newer_synced_clocks_on_both_rows() {
    use mast_proto::StandingRoleKind;
    let (mut doc, item) = role_doc(&["first", "second"]);
    let role = doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    doc.take_pushable();
    // A peer's clocks (or a restored snapshot) run far ahead of this device's.
    let ahead = encode_hlc(chrono::Utc::now().timestamp_millis() + 10 * 365 * 24 * 3_600_000, 0, "dev-z");
    let mut rows = Vec::new();
    for (kind, id) in [(KIND_STANDING_ROLES, role.id.as_str()), (KIND_CHATS, "first")] {
        let mut row = doc.row(kind, id).unwrap();
        for clock in row.clocks.values_mut() {
            *clock = ahead.clone();
        }
        rows.push(row);
    }
    let _ = doc.apply_rows(1, rows);
    assert!(
        doc.row(KIND_CHATS, "first").unwrap().clocks.values().all(|c| *c == ahead),
        "the peer's clocks are in force before the rotation"
    );
    doc.rotate_standing_role(StandingRoleKind::Manager, &item, "first", "second").unwrap();
    // Both halves of the batch win, not just the one on the row with the older clock.
    assert_eq!(doc.standing_role_chat(StandingRoleKind::Manager, &item).as_deref(), Some("second"));
    let first = doc.chat("first").unwrap().unwrap();
    assert!(first.archived);
    assert_eq!(first.standing_role_successor.as_deref(), Some("second"));
}

#[test]
fn rotation_enforces_the_holder_invariants_adoption_does() {
    use mast_proto::StandingRoleKind;
    let (mut doc, item) = role_doc(&["first", "holder", "foreign", "ok"]);
    doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    doc.adopt_standing_role(StandingRoleKind::Assistant, &item, "holder", &[]).unwrap();
    let mut foreign = doc.chat("foreign").unwrap().unwrap();
    foreign.device_id = "dev-b".into();
    doc.upsert_chat(&foreign).unwrap();
    assert!(doc.rotate_standing_role(StandingRoleKind::Manager, &item, "first", "holder").is_err());
    assert!(doc.rotate_standing_role(StandingRoleKind::Manager, &item, "first", "foreign").is_err());
    assert!(doc.check_standing_role_hand_off("first", "holder", None).is_err());
    assert!(doc.check_standing_role_hand_off("first", "foreign", None).is_err());
    assert_eq!(doc.standing_role_chat(StandingRoleKind::Manager, &item).as_deref(), Some("first"));
    doc.rotate_standing_role(StandingRoleKind::Manager, &item, "first", "ok").unwrap();
    assert_eq!(doc.standing_role_chat(StandingRoleKind::Manager, &item).as_deref(), Some("ok"));
}

#[test]
fn a_recorded_hand_off_replays_before_live_checks() {
    let (mut doc, _item) = role_doc(&["a", "b", "c", "worker"]);
    let mut worker = doc.chat("worker").unwrap().unwrap();
    worker.parent_chat_id = Some("a".into());
    doc.upsert_chat(&worker).unwrap();
    assert_eq!(doc.hand_off_chat_children("a", "b", "a", 1).unwrap(), (vec!["worker".to_owned()], false));
    doc.set_chat_archived("a", true).unwrap();
    assert_eq!(doc.hand_off_chat_children("b", "c", "b", 2).unwrap(), (vec!["worker".to_owned()], false));
    doc.set_chat_archived("b", true).unwrap();
    // A to B again, with A and B both archived and the workers now under C.
    assert_eq!(doc.hand_off_chat_children("a", "b", "a", 3).unwrap(), (vec!["worker".to_owned()], true));
    assert_eq!(doc.chat("worker").unwrap().unwrap().parent_chat_id.as_deref(), Some("c"));
    // A different pairing onto B is still refused.
    assert!(doc.hand_off_chat_children("c", "b", "c", 4).is_err());
}

#[test]
fn hand_off_replay_survives_the_source_being_archived() {
    let (mut doc, _item) = role_doc(&["source", "destination"]);
    doc.hand_off_chat_children("source", "destination", "source", 1).unwrap();
    doc.set_chat_archived("source", true).unwrap();
    assert_eq!(doc.hand_off_chat_children("source", "destination", "source", 2).unwrap(), (Vec::new(), true));
    // An archived source with no recorded hand-off is still refused.
    let (mut fresh, _item) = role_doc(&["a", "b"]);
    fresh.set_chat_archived("a", true).unwrap();
    assert!(fresh.hand_off_chat_children("a", "b", "a", 1).is_err());
}

#[test]
fn standing_role_rows_tolerate_newer_peers() {
    let (mut doc, item) = role_doc(&["first"]);
    doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
    // A newer peer adds a field and a role kind this build does not know.
    doc.write(KIND_STANDING_ROLES, &format!("manager:{item}"), OpKind::Update, fields([("futureField", json!(1))]));
    doc.write(
        KIND_STANDING_ROLES,
        "auditor:project",
        OpKind::Upsert,
        fields([("id", json!("auditor:project")), ("role", json!("auditor")), ("scopeItemId", json!("project"))]),
    );
    let roles = doc.standing_roles();
    assert_eq!(roles.len(), 1);
    assert_eq!(roles[0].current_chat_id.as_deref(), Some("first"));
}

pub(super) fn space(id: &str, device_id: &str, path: &str) -> Space {
    Space {
        id: id.into(),
        device_id: device_id.into(),
        path: path.into(),
        name: None,
        git_detected: false,
        git_checked_at: None,
        checkout_id: None,
        created_at: ts(1_500),
    }
}

fn session(chat_id: &str, device_id: &str, status: SessionStatus) -> Session {
    Session {
        last_completed_turn: None,
        awaiting_input: None,
        last_turn_tool_failures: None, todo_progress: None, job_wait: None,
        chat_id: chat_id.into(),
        device_id: device_id.into(),
        status,
        started_at: Some(ts(3_000)),
        updated_at: ts(3_500),
    }
}

/// Stand-in for the server: applies every pushable batch from `docs` to a row
/// table with the SAME merge fn, acks, and broadcasts merged rows to all.
pub(super) fn server_round(
    server: &mut HashMap<(String, String), RegistryRow>,
    seq: &mut u64,
    docs: &mut [&mut RegistryDoc],
) {
    // Collect each doc's pushable batches first (server applies in order).
    let mut acks: Vec<(usize, String)> = Vec::new();
    let mut touched_all: Vec<RegistryRow> = Vec::new();
    let mut batches: Vec<(usize, PendingBatch)> = Vec::new();
    for (i, doc) in docs.iter_mut().enumerate() {
        for batch in doc.take_pushable() {
            batches.push((i, batch));
        }
    }
    for (i, batch) in batches {
        *seq += 1;
        let mut touched: Vec<RegistryRow> = Vec::new();
        for op in &batch.ops {
            let key = (op.kind.clone(), op.id.clone());
            let (next, changed) = apply_op(server.get(&key), op);
            if let Some(mut next) = next
                && changed
            {
                next.seq = *seq;
                server.insert(key, next.clone());
                touched.retain(|r| !(r.kind == next.kind && r.id == next.id));
                touched.push(next);
            }
        }
        acks.push((i, batch.batch));
        touched_all.extend(touched);
    }
    for doc in docs.iter_mut() {
        let _ = doc.apply_rows(*seq, touched_all.clone());
    }
    for (i, batch) in acks {
        docs[i].ack_batch(&batch, *seq);
    }
}

#[test]
fn rows_round_trip_and_upsert_refreshes() {
    let mut doc = RegistryDoc::new("dev-a");
    let mut device = device("dev-a", "laptop");
    device.capabilities = vec![mast_proto::capabilities::MESSAGE_QUEUE_V1.into()];
    doc.upsert_device(&device).unwrap();
    doc.upsert_chat(&chat("chat-1", "dev-a")).unwrap();
    doc.upsert_session(&session("chat-1", "dev-a", SessionStatus::Working))
        .unwrap();

    let state = doc.read_all().unwrap();
    assert_eq!(state.devices, vec![device]);
    assert_eq!(state.chats, vec![chat("chat-1", "dev-a")]);
    assert_eq!(
        state.sessions,
        vec![session("chat-1", "dev-a", SessionStatus::Working)]
    );

    let mut updated = chat("chat-1", "dev-a");
    updated.title = None;
    updated.last_message_preview = Some("hello".into());
    updated.last_message_at = Some(ts(9_000));
    doc.upsert_chat(&updated).unwrap();
    let chats = doc.read_chats().unwrap();
    assert_eq!(chats.len(), 1);
    assert_eq!(chats[0].title, None);
    assert_eq!(chats[0].last_message_preview.as_deref(), Some("hello"));
}

#[test]
fn own_push_ack_never_advances_the_cursor() {
    // Field incident: on the HTTPS transport, push ran before pull in one
    // cycle — the ack jumped the cursor to OUR batch's seq, and the pull
    // then fetched "since" that jumped cursor, permanently skipping every
    // batch other devices wrote in between (new sessions never appeared in
    // a laptop's sidebar while updates to known rows kept flowing).
    let mut ws = RegistryDoc::new("dev-a");
    ws.apply_state(10, true, 0, Vec::new());
    assert_eq!(ws.cursor(), 10);
    ws.upsert_chat(&chat("chat-1", "dev-a")).unwrap();
    let batch = ws.take_pushable().pop().expect("pending batch");
    // The server assigns our batch seq 15 — batches 11..=14 belong to peers
    // and have not reached us yet.
    assert!(ws.ack_batch(&batch.batch, 15));
    assert_eq!(
        ws.cursor(),
        10,
        "the next pull must still fetch the peers' batches 11..=14"
    );
    assert_eq!(ws.pending_len(), 0, "the ack still retires the batch");
}

#[test]
fn broadcast_seq_gap_applies_rows_but_holds_the_cursor() {
    let mut ws = RegistryDoc::new("dev-a");
    ws.apply_state(10, true, 0, Vec::new());
    let row = |id: &str, seq: u64| RegistryRow {
        kind: "chats".into(),
        id: id.into(),
        seq,
        deleted: false,
        del_hlc: None,
        fields: [
            ("id".to_owned(), json!(id)),
            ("deviceId".to_owned(), json!("dev-b")),
            ("createdAt".to_owned(), json!(1_000)),
        ]
        .into_iter()
        .collect(),
        clocks: Default::default(),
    };
    // Contiguous broadcast advances.
    assert!(ws.apply_rows(11, vec![row("chat-a", 11)]));
    assert_eq!(ws.cursor(), 11);
    // A GAPPED broadcast (12..=14 were missed) applies its rows but must
    // not advance — the caller resyncs and the reconnect hello backfills.
    assert!(!ws.apply_rows(15, vec![row("chat-b", 15)]));
    assert_eq!(ws.cursor(), 11, "cursor holds across the gap");
    assert_eq!(ws.read_chats().unwrap().len(), 2, "fresh rows still apply");
    // Idempotent replay of an already-seen batch is not a gap.
    assert!(ws.apply_rows(11, vec![row("chat-a", 11)]));
}

#[test]
fn pre_epoch_snapshots_resync_in_full_once() {
    let mut ws = RegistryDoc::new("dev-a");
    ws.apply_state(42, true, 0, Vec::new());
    ws.upsert_chat(&chat("chat-1", "dev-a")).unwrap();
    let bytes = ws.to_bytes().unwrap();

    // A current-epoch snapshot keeps its cursor.
    let restored = RegistryDoc::from_bytes(&bytes, "dev-a").unwrap();
    assert_eq!(restored.cursor(), 42);
    assert_eq!(restored.read_chats().unwrap().len(), 1);

    // A snapshot from BEFORE the cursor-integrity fixes (no epoch field)
    // may hide a jumped cursor: it zeroes on load so the next hello/pull is
    // a full state, healing any invisible-row window. Rows are kept.
    let mut v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    v.as_object_mut().unwrap().remove("resyncEpoch");
    let old = serde_json::to_vec(&v).unwrap();
    let healed = RegistryDoc::from_bytes(&old, "dev-a").unwrap();
    assert_eq!(
        healed.cursor(),
        0,
        "pre-epoch snapshot forces a full resync"
    );
    assert_eq!(
        healed.read_chats().unwrap().len(),
        1,
        "rows survive the reset"
    );
}

#[test]
fn future_harness_chat_rows_stay_visible_without_their_config() {
    // Field incident: a pre-v0.2.10 client received rows whose
    // config.harness said "opencode" — a variant it didn't have — and
    // dropped the WHOLE row ("skipping malformed registry row"), so new
    // sessions silently never appeared in that device's sidebar. Unknown
    // config values must cost the config, not the row.
    let mut ws = RegistryDoc::new("dev-a");
    ws.upsert_chat(&chat("chat-1", "dev-a")).unwrap();
    let fields: std::collections::BTreeMap<String, serde_json::Value> = [
        ("id".to_owned(), json!("chat-2")),
        ("deviceId".to_owned(), json!("dev-b")),
        ("createdAt".to_owned(), json!(1_000)),
        (
            "config".to_owned(),
            json!({
                "harness": "harness-from-the-future",
                "model": "novel/model",
                "sandbox": "workspace-write",
            }),
        ),
    ]
    .into_iter()
    .collect();
    let _ = ws.apply_rows(
        7,
        vec![RegistryRow {
            kind: "chats".into(),
            id: "chat-2".into(),
            seq: 7,
            deleted: false,
            del_hlc: None,
            fields,
            clocks: Default::default(),
        }],
    );

    let chats = ws.read_chats().unwrap();
    assert_eq!(chats.len(), 2, "the future-harness row must not vanish");
    let newcomer = chats.iter().find(|c| c.id == "chat-2").expect("visible");
    assert_eq!(
        newcomer.config, None,
        "unknown config degrades, row survives"
    );
    // The well-formed sibling keeps its config untouched.
    assert!(chats.iter().any(|c| c.id == "chat-1" && c.config.is_some()));
}

#[test]
fn field_mutators_round_trip() {
    let mut ws = RegistryDoc::new("dev-a");
    ws.upsert_device(&device("dev-a", "laptop")).unwrap();
    ws.upsert_chat(&chat("chat-1", "dev-a")).unwrap();

    assert!(ws.rename_chat("chat-1", "Renamed").unwrap());
    assert!(ws.set_chat_archived("chat-1", true).unwrap());
    assert!(
        ws.set_chat_last_message("chat-1", "preview text", ts(5_000))
            .unwrap()
    );
    assert!(ws.rename_device("dev-a", "workstation").unwrap());
    assert!(ws.set_device_last_seen("dev-a", ts(6_000)).unwrap());
    assert!(!ws.rename_chat("nope", "x").unwrap());
    assert!(!ws.set_chat_archived("nope", true).unwrap());
    assert!(!ws.rename_device("nope", "x").unwrap());

    let chat = ws.chat("chat-1").unwrap().unwrap();
    assert_eq!(chat.title.as_deref(), Some("Renamed"));
    assert!(chat.archived);
    assert_eq!(chat.last_message_preview.as_deref(), Some("preview text"));
    assert_eq!(chat.last_message_at, Some(ts(5_000)));
    let dev = &ws.read_devices().unwrap()[0];
    assert_eq!(dev.cursor_sdk_version.as_deref(), Some("1.0.31"));
    assert_eq!(dev.name, "workstation");
    assert_eq!(dev.last_seen_at, Some(ts(6_000)));
}

#[test]
fn delete_chat_tombstones_row_and_session() {
    let mut ws = RegistryDoc::new("dev-a");
    ws.upsert_chat(&chat("chat-1", "dev-a")).unwrap();
    ws.upsert_session(&session("chat-1", "dev-a", SessionStatus::Idle))
        .unwrap();
    assert!(ws.delete_chat("chat-1").unwrap());
    assert!(ws.read_chats().unwrap().is_empty());
    assert!(ws.read_sessions().unwrap().is_empty());
    assert!(!ws.delete_chat("chat-1").unwrap());
}

#[test]
fn pr_links_are_independent_rows_and_delete_with_the_chat() {
    let mut ws = RegistryDoc::new("dev-a");
    ws.upsert_chat(&chat("chat-1", "dev-a")).unwrap();
    for (url, source) in [
        (
            "https://github.com/acme/widgets/pull/1",
            mast_proto::ChatLinkSource::Manual,
        ),
        (
            "https://github.com/acme/widgets/pull/2",
            mast_proto::ChatLinkSource::CreatedInChat,
        ),
    ] {
        assert!(
            ws.upsert_chat_pr_link(
                "chat-1",
                &ChatPrLink {
                    url: url.into(),
                    source
                }
            )
            .unwrap()
        );
    }
    assert_eq!(ws.chat_pr_links("chat-1").len(), 2);
    assert!(ws.remove_chat_pr_link("chat-1", "https://github.com/acme/widgets/pull/1"));
    assert_eq!(
        ws.chat_pr_links("chat-1")
            .into_iter()
            .map(|link| link.url)
            .collect::<Vec<_>>(),
        ["https://github.com/acme/widgets/pull/2"]
    );
    assert!(ws.delete_chat("chat-1").unwrap());
    assert!(ws.chat_pr_links("chat-1").is_empty());
}

#[test]
fn concurrent_pr_link_rows_converge_without_losing_either_url() {
    let mut a = RegistryDoc::new("dev-a");
    a.upsert_chat(&chat("chat-1", "dev-a")).unwrap();
    let mut b = RegistryDoc::new("dev-b");
    let mut server = HashMap::new();
    let mut seq = 0u64;
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);

    a.upsert_chat_pr_link(
        "chat-1",
        &ChatPrLink {
            url: "https://github.com/acme/widgets/pull/1".into(),
            source: mast_proto::ChatLinkSource::Mentioned,
        },
    )
    .unwrap();
    b.upsert_chat_pr_link(
        "chat-1",
        &ChatPrLink {
            url: "https://github.com/acme/widgets/pull/2".into(),
            source: mast_proto::ChatLinkSource::Manual,
        },
    )
    .unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);

    assert_eq!(a.chat_pr_links("chat-1"), b.chat_pr_links("chat-1"));
    assert_eq!(a.chat_pr_links("chat-1").len(), 2);
}

#[test]
fn spaces_round_trip_and_mutate() {
    let mut ws = RegistryDoc::new("dev-a");
    ws.upsert_space(&space("sp-1", "dev-a", "/home/u/project"))
        .unwrap();
    let row = ws.space("sp-1").unwrap().expect("row exists");
    assert_eq!(row.display_name(), "project");
    assert!(!row.git_detected);

    assert!(ws.rename_space("sp-1", Some("My Project")).unwrap());
    assert_eq!(
        ws.space("sp-1").unwrap().unwrap().display_name(),
        "My Project"
    );
    assert!(ws.rename_space("sp-1", None).unwrap());
    assert_eq!(ws.space("sp-1").unwrap().unwrap().display_name(), "project");

    assert!(
        ws.set_space_git("sp-1", true, Some("checkout-abc"), ts(4_000))
            .unwrap()
    );
    let row = ws.space("sp-1").unwrap().unwrap();
    assert!(row.git_detected);
    assert_eq!(row.checkout_id.as_deref(), Some("checkout-abc"));
    assert_eq!(row.git_checked_at, Some(ts(4_000)));

    assert!(!ws.rename_space("nope", Some("x")).unwrap());
    assert!(!ws.set_space_git("nope", true, None, ts(1)).unwrap());
}

#[test]
fn chat_retarget_clears_stale_checkout_and_reconcile_checks_cwd() {
    let mut ws = RegistryDoc::new("dev-a");
    let mut row = chat("chat-1", "dev-a");
    row.cwd = Some("/old".into());
    row.checkout_id = Some("old-id".into());
    ws.upsert_chat(&row).unwrap();

    assert!(
        ws.set_chat_target("chat-1", "/new/subdir", Some("new-id"))
            .unwrap()
    );
    assert!(
        !ws.set_chat_checkout_for_cwd("chat-1", "/old", "old-id")
            .unwrap()
    );
    let row = ws.chat("chat-1").unwrap().unwrap();
    assert_eq!(row.cwd.as_deref(), Some("/new/subdir"));
    assert_eq!(row.checkout_id.as_deref(), Some("new-id"));

    assert!(ws.set_chat_cwd("chat-1", "/imported/missing").unwrap());
    let row = ws.chat("chat-1").unwrap().unwrap();
    assert_eq!(row.cwd.as_deref(), Some("/imported/missing"));
    assert_eq!(row.checkout_id, None);
}

#[test]
fn chat_seen_is_monotonic() {
    let mut ws = RegistryDoc::new("dev-a");
    ws.upsert_chat(&chat("chat-1", "dev-a")).unwrap();
    assert!(ws.set_chat_seen("chat-1", ts(5_000)).unwrap());
    assert_eq!(
        ws.chat("chat-1").unwrap().unwrap().last_seen_at,
        Some(ts(5_000))
    );
    // Older stamps are ignored without a write.
    let before = ws.pending_len();
    assert!(ws.set_chat_seen("chat-1", ts(4_000)).unwrap());
    assert_eq!(ws.pending_len(), before);
    assert_eq!(
        ws.chat("chat-1").unwrap().unwrap().last_seen_at,
        Some(ts(5_000))
    );
    assert!(!ws.set_chat_seen("nope", ts(1)).unwrap());
}

#[test]
fn two_docs_converge_through_a_server() {
    let mut a = RegistryDoc::new("dev-a");
    let mut b = RegistryDoc::new("dev-b");
    a.upsert_device(&device("dev-a", "laptop")).unwrap();
    a.upsert_chat(&chat("chat-a", "dev-a")).unwrap();
    a.upsert_session(&session("chat-a", "dev-a", SessionStatus::Working))
        .unwrap();
    b.upsert_device(&device("dev-b", "vps")).unwrap();
    b.upsert_chat(&chat("chat-b", "dev-b")).unwrap();

    let mut server = HashMap::new();
    let mut seq = 0u64;
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);

    let sa = a.read_all().unwrap();
    let sb = b.read_all().unwrap();
    assert_eq!(sa, sb);
    assert_eq!(
        sa.devices.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(),
        vec!["dev-a", "dev-b"]
    );
    assert_eq!(
        sa.chats.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
        vec!["chat-a", "chat-b"]
    );
    assert_eq!(sa.sessions.len(), 1);
    assert_eq!(a.pending_len(), 0);
    assert_eq!(b.pending_len(), 0);

    // Concurrent same-field rename settles identically on both.
    a.rename_chat("chat-a", "from a").unwrap();
    b.rename_chat("chat-a", "from b").unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    let title_a = a.chat("chat-a").unwrap().unwrap().title;
    let title_b = b.chat("chat-a").unwrap().unwrap().title;
    assert_eq!(title_a, title_b);
    assert!(matches!(
        title_a.as_deref(),
        Some("from a") | Some("from b")
    ));
}

/// The command plane outruns the registry channel: the host's
/// claim-on-first-command lands with NEWER clocks than the viewer's earlier
/// `createChat`. The claim writes only the fields it knows, so the viewer's
/// `config`/`title` must still land on merge (a full-row claim's `Null`
/// writes deleted them — the missing-harness-icon clobber).
#[test]
fn late_create_chat_config_survives_a_prior_claim() {
    let mut viewer = RegistryDoc::new("dev-viewer");
    let mut host = RegistryDoc::new("dev-a");

    // Viewer writes the real row first (older clocks)…
    viewer.upsert_chat(&chat("chat-race", "dev-a")).unwrap();
    // …then the host claims the same chat before that row reaches it. (Real
    // claims trail by whole seconds; the sleep keeps the HLCs out of the
    // same-millisecond device-id tiebreak.)
    std::thread::sleep(std::time::Duration::from_millis(2));
    host.claim_chat("chat-race", Some("/tmp/repo"), Some("space-1"), ts(9_000));

    let mut server = HashMap::new();
    let mut seq = 0u64;
    server_round(&mut server, &mut seq, &mut [&mut viewer, &mut host]);

    for doc in [&viewer, &host] {
        let merged = doc.chat("chat-race").unwrap().expect("merged row");
        // Claimed fields (newer clocks) stand…
        assert_eq!(merged.device_id, "dev-a");
        assert_eq!(merged.space_id.as_deref(), Some("space-1"));
        // …and the fields the claim never wrote come from the createChat.
        assert_eq!(merged.config, chat("chat-race", "dev-a").config);
        assert_eq!(merged.title.as_deref(), Some("First chat"));
    }
}

#[test]
fn delete_space_cascades_and_converges() {
    let mut a = RegistryDoc::new("dev-a");
    a.upsert_space(&space("sp-1", "dev-a", "/tmp/one")).unwrap();
    a.upsert_space(&space("sp-2", "dev-a", "/tmp/two")).unwrap();
    let mut in_space = chat("chat-1", "dev-a");
    in_space.space_id = Some("sp-1".into());
    let mut other = chat("chat-2", "dev-a");
    other.space_id = Some("sp-2".into());
    a.upsert_chat(&in_space).unwrap();
    a.upsert_chat(&other).unwrap();
    a.upsert_chat_pr_link(
        "chat-1",
        &ChatPrLink {
            url: "https://github.com/acme/widgets/pull/1".into(),
            source: mast_proto::ChatLinkSource::Manual,
        },
    )
    .unwrap();
    a.upsert_session(&session("chat-1", "dev-a", SessionStatus::Working))
        .unwrap();
    let mut b = RegistryDoc::new("dev-b");
    let mut server = HashMap::new();
    let mut seq = 0u64;
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    assert_eq!(a.read_all().unwrap(), b.read_all().unwrap());

    let deleted = a.delete_space("sp-1").unwrap();
    assert!(deleted.existed);
    assert_eq!(deleted.chat_ids, vec!["chat-1".to_string()]);
    // Overlay hides the cascade locally before the server even sees it.
    assert_eq!(a.read_spaces().unwrap().len(), 1);
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);

    for ws in [&a, &b] {
        let state = ws.read_all().unwrap();
        assert_eq!(
            state
                .spaces
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            vec!["sp-2"]
        );
        assert_eq!(
            state
                .chats
                .iter()
                .map(|c| c.id.as_str())
                .collect::<Vec<_>>(),
            vec!["chat-2"]
        );
        assert!(state.sessions.is_empty());
        assert!(ws.chat_pr_links("chat-1").is_empty());
    }
    let again = b.delete_space("sp-1").unwrap();
    assert!(!again.existed);
    assert!(again.chat_ids.is_empty());
}

#[test]
fn persistence_round_trips_rows_pending_and_cursor() {
    let mut doc = RegistryDoc::new("dev-a");
    doc.upsert_chat(&chat("chat-1", "dev-a")).unwrap();
    // Half-sync: authoritative row + one unacked rename.
    let mut server = HashMap::new();
    let mut seq = 0u64;
    server_round(&mut server, &mut seq, &mut [&mut doc]);
    doc.rename_chat("chat-1", "unacked").unwrap();
    assert_eq!(doc.pending_len(), 1);

    let bytes = doc.to_bytes().unwrap();
    let restored = RegistryDoc::from_bytes(&bytes, "dev-a").unwrap();
    assert_eq!(restored.cursor(), doc.cursor());
    assert_eq!(restored.pending_len(), 1);
    assert_eq!(restored.read_all().unwrap(), doc.read_all().unwrap());
    assert_eq!(
        restored.chat("chat-1").unwrap().unwrap().title.as_deref(),
        Some("unacked")
    );
}

#[test]
fn state_frames_delta_replace_and_reseed() {
    let mut doc = RegistryDoc::new("dev-a");
    doc.upsert_chat(&chat("chat-1", "dev-a")).unwrap();
    let mut server = HashMap::new();
    let mut seq = 0u64;
    server_round(&mut server, &mut seq, &mut [&mut doc]);
    assert_eq!(doc.cursor(), seq);

    // Delta: a row someone else pushed.
    let remote = applied(
        None,
        &RowOp {
            kind: "chats".into(),
            id: "chat-9".into(),
            op: OpKind::Upsert,
            set: Some(
                [
                    ("id".to_string(), json!("chat-9")),
                    ("deviceId".to_string(), json!("dev-b")),
                    ("createdAt".to_string(), json!(1)),
                ]
                .into(),
            ),
            hlc: hlc_by(50, "dev-b"),
            clocks: None,
        },
    );
    let outcome = doc.apply_state(seq + 1, false, 0, vec![remote.clone()]);
    assert_eq!(outcome, StateOutcome::Delta);
    assert_eq!(doc.read_chats().unwrap().len(), 2);
    assert_eq!(doc.cursor(), seq + 1);

    // Full replace at a newer seq drops rows the server no longer has…
    // …except it re-seeds rows the server never saw. Here the server returns
    // only chat-9, so chat-1 (authoritative locally) re-seeds.
    let outcome = doc.apply_state(seq + 2, true, 0, vec![remote]);
    assert_eq!(outcome, StateOutcome::Reseeded);
    assert!(doc.pending_len() > 0);
    let seeded = doc
        .chat("chat-1")
        .unwrap()
        .expect("kept via reseed overlay");
    assert_eq!(seeded.device_id, "dev-a");

    // Server behind us (wiped): local rows kept, reseed enqueued.
    let mut fresh = RegistryDoc::new("dev-a");
    fresh.upsert_chat(&chat("chat-1", "dev-a")).unwrap();
    let mut server2 = HashMap::new();
    let mut seq2 = 0u64;
    server_round(&mut server2, &mut seq2, &mut [&mut fresh]);
    assert_eq!(fresh.pending_len(), 0);
    let outcome = fresh.apply_state(0, true, 0, vec![]);
    assert_eq!(outcome, StateOutcome::Reseeded);
    assert!(fresh.pending_len() > 0);
    assert_eq!(fresh.read_chats().unwrap().len(), 1);
}

#[test]
fn reconnect_replay_is_idempotent() {
    let mut doc = RegistryDoc::new("dev-a");
    doc.upsert_chat(&chat("chat-1", "dev-a")).unwrap();
    let mut server = HashMap::new();
    let mut seq = 0u64;
    // Push once, but the ack is "lost": simulate by applying to the server
    // without acking the doc.
    let batches = doc.take_pushable();
    for batch in &batches {
        seq += 1;
        for op in &batch.ops {
            let key = (op.kind.clone(), op.id.clone());
            let (next, changed) = apply_op(server.get(&key), op);
            if let Some(mut next) = next
                && changed
            {
                next.seq = seq;
                server.insert(key, next);
            }
        }
    }
    // Reconnect: batches become pushable again and re-apply as no-ops.
    doc.mark_disconnected();
    let replay = doc.take_pushable();
    assert_eq!(replay.len(), batches.len());
    for batch in &replay {
        for op in &batch.ops {
            let key = (op.kind.clone(), op.id.clone());
            let (_, changed) = apply_op(server.get(&key), op);
            assert!(!changed, "replayed op must be a no-op");
        }
    }
}

fn pin_sessions(doc: &mut RegistryDoc, ids: &[&str]) {
    for id in ids {
        if doc.chat(id).unwrap().is_none() {
            doc.upsert_chat(&chat(id, "desktop")).unwrap();
        }
        doc.change_sidebar_pin(&mast_proto::SidebarPinChange::Pin {
            session_id: (*id).into(),
            after: None,
            before: None,
        })
        .unwrap();
    }
}

#[test]
fn sidebar_preferences_preserve_unknown_empty_and_ordered_states() {
    let mut doc = RegistryDoc::new("dev-a");
    assert_eq!(doc.sidebar_preferences(), None);
    assert!(!doc.reconcile_sidebar_pins(false).unwrap());
    assert!(doc.reconcile_sidebar_pins(true).unwrap());
    assert!(
        doc.sidebar_preferences()
            .unwrap()
            .pinned_session_ids
            .is_empty()
    );
    pin_sessions(&mut doc, &["chat-b", "chat-a"]);
    assert_eq!(
        doc.sidebar_preferences().unwrap().pinned_session_ids,
        ["chat-b", "chat-a"]
    );
}

#[test]
fn sidebar_cleanup_waits_for_authority_and_keeps_archived_pins() {
    let mut doc = RegistryDoc::new("desktop");
    pin_sessions(&mut doc, &["live", "archived", "deleted"]);
    let mut archived = chat("archived", "desktop");
    archived.archived = true;
    doc.upsert_chat(&archived).unwrap();
    doc.delete_chat("deleted").unwrap();
    assert!(!doc.reconcile_sidebar_pins(false).unwrap());
    assert_eq!(
        doc.sidebar_preferences().unwrap().pinned_session_ids.len(),
        3
    );
    assert!(doc.reconcile_sidebar_pins(true).unwrap());
    assert_eq!(
        doc.sidebar_preferences().unwrap().pinned_session_ids,
        ["live", "archived"]
    );
    assert!(!doc.reconcile_sidebar_pins(true).unwrap());
}

#[test]
fn sidebar_ignores_old_whole_list_preferences() {
    let mut doc = RegistryDoc::new("desktop");
    doc.upsert_chat(&chat("old", "desktop")).unwrap();
    doc.write(
        KIND_PREFERENCES,
        "sidebar-v1",
        OpKind::Upsert,
        fields([("pinnedSessionIds", json!(["old"]))]),
    );
    assert!(doc.sidebar_preferences().is_none());
    doc.reconcile_sidebar_pins(true).unwrap();
    assert!(
        doc.sidebar_preferences()
            .unwrap()
            .pinned_session_ids
            .is_empty()
    );
    pin_sessions(&mut doc, &["new"]);
    assert_eq!(
        doc.sidebar_preferences().unwrap().pinned_session_ids,
        ["new"]
    );
}

#[test]
fn sidebar_rejects_invalid_or_missing_sessions_before_writing() {
    use mast_proto::SidebarPinChange;
    let mut doc = RegistryDoc::new("dev-a");
    for id in ["", "invalid id", "missing"] {
        assert!(
            doc.change_sidebar_pin(&SidebarPinChange::Pin {
                session_id: id.into(),
                after: None,
                before: None
            })
            .is_err()
        );
        assert!(doc.sidebar_preferences().is_none());
    }
}

#[test]
fn sidebar_independent_moves_merge_and_only_write_the_moved_pin() {
    use mast_proto::SidebarPinChange;
    let mut desktop = RegistryDoc::new("desktop");
    let mut phone = RegistryDoc::new("phone");
    let mut server = HashMap::new();
    let mut seq = 0;
    for id in ["a", "b", "c", "d"] {
        desktop.upsert_chat(&chat(id, "desktop")).unwrap();
    }
    pin_sessions(&mut desktop, &["a", "b", "c", "d"]);
    server_round(&mut server, &mut seq, &mut [&mut desktop, &mut phone]);
    desktop
        .change_sidebar_pin(&SidebarPinChange::Move {
            session_id: "d".into(),
            after: None,
            before: Some("a".into()),
        })
        .unwrap();
    phone
        .change_sidebar_pin(&SidebarPinChange::Move {
            session_id: "b".into(),
            after: Some("d".into()),
            before: None,
        })
        .unwrap();
    for doc in [&desktop, &phone] {
        assert_eq!(doc.pending.len(), 1);
        let ops = &doc.pending[0].ops;
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].kind, KIND_SIDEBAR_PINS);
        assert_eq!(
            ops[0].set.as_ref().unwrap().keys().collect::<Vec<_>>(),
            vec!["orderKey"]
        );
    }
    server_round(&mut server, &mut seq, &mut [&mut desktop, &mut phone]);
    assert_eq!(desktop.sidebar_preferences(), phone.sidebar_preferences());
    assert_eq!(
        desktop.sidebar_preferences().unwrap().pinned_session_ids,
        ["d", "a", "c", "b"]
    );
}

#[test]
fn sidebar_unpin_survives_concurrent_move_and_replayed_pin() {
    use mast_proto::SidebarPinChange;
    for reverse in [false, true] {
        let mut a = RegistryDoc::new("a");
        let mut b = RegistryDoc::new("b");
        let mut server = HashMap::new();
        let mut seq = 0;
        a.upsert_chat(&chat("pin", "a")).unwrap();
        pin_sessions(&mut a, &["pin"]);
        let seed = a.pending.last().unwrap().clone();
        server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
        a.change_sidebar_pin(&SidebarPinChange::Unpin {
            session_id: "pin".into(),
        })
        .unwrap();
        b.change_sidebar_pin(&SidebarPinChange::Move {
            session_id: "pin".into(),
            after: None,
            before: None,
        })
        .unwrap();
        if reverse {
            server_round(&mut server, &mut seq, &mut [&mut b, &mut a]);
        } else {
            server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
        }
        b.enqueue_ops(seed.ops);
        server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
        assert_eq!(a.sidebar_preferences(), b.sidebar_preferences());
        assert!(
            a.sidebar_preferences()
                .unwrap()
                .pinned_session_ids
                .is_empty()
        );
    }
}

#[test]
fn sidebar_concurrent_additions_keep_overflow_and_allow_removal_and_moves() {
    use mast_proto::SidebarPinChange;
    let mut a = RegistryDoc::new("a");
    let mut b = RegistryDoc::new("b");
    let mut server = HashMap::new();
    let mut seq = 0;
    let ids: Vec<_> = (0..199).map(|i| format!("pin-{i}")).collect();
    for id in ids
        .iter()
        .map(String::as_str)
        .chain(["extra-a", "extra-b", "extra-c"])
    {
        a.upsert_chat(&chat(id, "a")).unwrap();
    }
    pin_sessions(&mut a, &ids.iter().map(String::as_str).collect::<Vec<_>>());
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    for (doc, id) in [(&mut a, "extra-a"), (&mut b, "extra-b")] {
        doc.change_sidebar_pin(&SidebarPinChange::Pin {
            session_id: id.into(),
            after: None,
            before: None,
        })
        .unwrap();
    }
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    assert_eq!(
        a.sidebar_preferences().unwrap().pinned_session_ids.len(),
        201
    );
    assert!(!a.reconcile_sidebar_pins(true).unwrap());
    assert!(
        a.change_sidebar_pin(&SidebarPinChange::Pin {
            session_id: "extra-c".into(),
            after: None,
            before: None
        })
        .is_err()
    );
    a.change_sidebar_pin(&SidebarPinChange::Move {
        session_id: "extra-a".into(),
        after: None,
        before: Some("pin-0".into()),
    })
    .unwrap();
    a.change_sidebar_pin(&SidebarPinChange::Unpin {
        session_id: "extra-b".into(),
    })
    .unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    assert_eq!(
        a.sidebar_preferences().unwrap().pinned_session_ids.len(),
        200
    );
    assert_eq!(a.sidebar_preferences(), b.sidebar_preferences());
}

#[test]
fn sidebar_keys_and_pending_membership_survive_restart() {
    use mast_proto::SidebarPinChange;
    let mut a = RegistryDoc::new("a");
    a.upsert_chat(&chat("pin", "a")).unwrap();
    a.change_sidebar_pin(&SidebarPinChange::Pin {
        session_id: "pin".into(),
        after: None,
        before: None,
    })
    .unwrap();
    let reopened = RegistryDoc::from_bytes(&a.to_bytes().unwrap(), "a").unwrap();
    assert_eq!(a.sidebar_preferences(), reopened.sidebar_preferences());
    assert_eq!(a.ordered_sidebar_pins(), reopened.ordered_sidebar_pins());
}

#[test]
fn sidebar_local_edits_follow_an_observed_future_clock() {
    use mast_proto::SidebarPinChange;
    let mut doc = RegistryDoc::new("local");
    pin_sessions(&mut doc, &["pin"]);
    let remote = RowOp {
        kind: KIND_SIDEBAR_PINS.into(),
        id: "pin".into(),
        op: OpKind::Upsert,
        set: Some(fields([("pinned", json!(true)), ("orderKey", json!("8"))])),
        hlc: "9999999999999-000001-remote".into(),
        clocks: None,
    };
    let mut row = apply_op(None, &remote).0.unwrap();
    row.seq = 1;
    let _ = doc.apply_rows(1, vec![row]);
    doc.change_sidebar_pin(&SidebarPinChange::Unpin {
        session_id: "pin".into(),
    })
    .unwrap();
    assert!(
        doc.sidebar_preferences()
            .unwrap()
            .pinned_session_ids
            .is_empty()
    );
    doc.change_sidebar_pin(&SidebarPinChange::Pin {
        session_id: "pin".into(),
        after: None,
        before: None,
    })
    .unwrap();
    assert_eq!(
        doc.sidebar_preferences().unwrap().pinned_session_ids,
        ["pin"]
    );
    assert!(doc.pending.last().unwrap().ops[0].hlc > remote.hlc);
}

#[test]
fn sidebar_concurrent_moves_of_one_pin_converge_by_clock_in_either_order() {
    use mast_proto::SidebarPinChange;
    for reverse in [false, true] {
        let mut a = RegistryDoc::new("a");
        let mut b = RegistryDoc::new("b");
        let mut server = HashMap::new();
        let mut seq = 0;
        pin_sessions(&mut a, &["first", "moved", "last"]);
        server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
        a.change_sidebar_pin(&SidebarPinChange::Move {
            session_id: "moved".into(),
            after: None,
            before: Some("first".into()),
        })
        .unwrap();
        b.change_sidebar_pin(&SidebarPinChange::Move {
            session_id: "moved".into(),
            after: Some("last".into()),
            before: None,
        })
        .unwrap();
        let a_wins = a.pending[0].ops[0].hlc > b.pending[0].ops[0].hlc;
        let expected = if a_wins {
            ["moved", "first", "last"]
        } else {
            ["first", "last", "moved"]
        };
        if reverse {
            server_round(&mut server, &mut seq, &mut [&mut b, &mut a]);
        } else {
            server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
        }
        assert_eq!(a.sidebar_preferences(), b.sidebar_preferences());
        assert_eq!(
            a.sidebar_preferences().unwrap().pinned_session_ids,
            expected
        );
    }
}

#[test]
fn migration_seeds_pending_upserts_that_lose_to_live_writes() {
    // Build a legacy loro workspace doc, materialize, seed.
    let legacy = crate::workspace::WorkspaceDoc::new();
    legacy.upsert_device(&device("dev-a", "laptop")).unwrap();
    legacy
        .upsert_space(&space("sp-1", "dev-a", "/tmp/one"))
        .unwrap();
    let mut legacy_chat = chat("chat-1", "dev-a");
    legacy_chat.space_id = Some("sp-1".into());
    legacy_chat.title = Some("migrated title".into());
    legacy_chat.last_message_at = Some(ts(400_000));
    legacy.upsert_chat(&legacy_chat).unwrap();
    legacy
        .upsert_session(&session("chat-1", "dev-a", SessionStatus::Idle))
        .unwrap();

    let mut doc = RegistryDoc::new("dev-a");
    let seeded = doc
        .seed_from_workspace(&legacy.read_all().unwrap())
        .unwrap();
    assert_eq!(seeded, 4);
    // Instant: the overlay serves the full state before any server contact.
    let state = doc.read_all().unwrap();
    assert_eq!(state, legacy.read_all().unwrap());

    // Two devices seeding the same converged doc = identical result.
    let mut other = RegistryDoc::new("dev-b");
    other
        .seed_from_workspace(&legacy.read_all().unwrap())
        .unwrap();
    let mut server = HashMap::new();
    let mut seq = 0u64;
    server_round(&mut server, &mut seq, &mut [&mut doc, &mut other]);
    assert_eq!(doc.read_all().unwrap(), other.read_all().unwrap());
    assert_eq!(doc.read_all().unwrap(), legacy.read_all().unwrap());

    // A live rename (now-clock) beats the migrated title everywhere.
    other.rename_chat("chat-1", "live rename").unwrap();
    server_round(&mut server, &mut seq, &mut [&mut doc, &mut other]);
    assert_eq!(
        doc.chat("chat-1").unwrap().unwrap().title.as_deref(),
        Some("live rename")
    );
}

#[test]
fn completion_marker_replicates_and_survives_next_turn() {
    let mut source = RegistryDoc::new("dev-a");
    let mut viewer = RegistryDoc::new("dev-b");
    let mut server = HashMap::new();
    let mut seq = 0;
    let mut row = session("chat-1", "dev-a", SessionStatus::Idle);
    row.last_completed_turn = Some("turn-one".into());
    row.awaiting_input = Some(mast_proto::AwaitingInput { request_id: "r1".into(), questions: vec![mast_proto::UserInputQuestion { permission: None, command_approval: None, approval_scope: None, allow_custom: false, id: "q1".into(), header: "Approval".into(), question: "Run build?".into(), options: vec![], multi_select: false }] });
    row.last_turn_tool_failures = Some(mast_proto::ToolFailures { count: 2, tools: vec!["bind_chat_worktree".into()] });
    row.todo_progress = Some(mast_proto::TodoProgress { done: 3, total: 7 });
    source.upsert_session(&row).unwrap();
    assert_eq!(source.session("chat-1").unwrap().todo_progress, row.todo_progress);
    server_round(&mut server, &mut seq, &mut [&mut source, &mut viewer]);
    assert_eq!(viewer.read_sessions().unwrap(), vec![row.clone()]);
    row.status = SessionStatus::Working;
    source.upsert_session(&row).unwrap();
    server_round(&mut server, &mut seq, &mut [&mut source, &mut viewer]);
    assert_eq!(viewer.read_sessions().unwrap(), vec![row]);
}

fn section_change(doc: &mut RegistryDoc, change: mast_proto::SidebarSectionChange) {
    doc.change_sidebar_pin(&mast_proto::SidebarPinChange::Section { change })
        .unwrap();
}

#[test]
fn sidebar_sections_sync_metadata_membership_and_delete_without_deleting_sessions() {
    use mast_proto::SidebarSectionChange::*;
    let mut a = RegistryDoc::new("a");
    let mut b = RegistryDoc::new("b");
    let mut server = HashMap::new();
    let mut seq = 0;
    pin_sessions(&mut a, &["session"]);
    section_change(
        &mut a,
        Create {
            id: "focus".into(),
            name: "Focus".into(),
        },
    );
    section_change(
        &mut a,
        Assign {
            session_id: "session".into(),
            section_id: Some("focus".into()),
        },
    );
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    let prefs = b.sidebar_preferences().unwrap();
    assert!(prefs.pinned_session_ids.is_empty());
    assert_eq!(prefs.sections[0].session_ids, ["session"]);
    section_change(
        &mut b,
        Rename {
            id: "focus".into(),
            name: "Today".into(),
        },
    );
    section_change(
        &mut a,
        Collapse {
            id: "focus".into(),
            collapsed: true,
        },
    );
    server_round(&mut server, &mut seq, &mut [&mut b, &mut a]);
    let prefs = a.sidebar_preferences().unwrap();
    assert_eq!(prefs, b.sidebar_preferences().unwrap());
    assert_eq!(prefs.sections[0].name, "Today");
    assert!(prefs.sections[0].collapsed);
    let mut archived = a.chat("session").unwrap().unwrap();
    archived.archived = true;
    a.upsert_chat(&archived).unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    assert_eq!(
        b.sidebar_preferences().unwrap().sections[0].session_ids,
        ["session"]
    );
    section_change(&mut b, Delete { id: "focus".into() });
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    assert!(a.sidebar_preferences().unwrap().sections.is_empty());
    assert!(a.chat("session").unwrap().is_some());
}

#[test]
fn sidebar_sections_concurrent_pin_and_section_moves_converge() {
    use mast_proto::{SidebarPinChange, SidebarSectionChange::*};
    for reverse in [false, true] {
        let mut a = RegistryDoc::new("a");
        let mut b = RegistryDoc::new("b");
        let mut server = HashMap::new();
        let mut seq = 0;
        pin_sessions(&mut a, &["session"]);
        for id in ["focus", "later"] {
            section_change(
                &mut a,
                Create {
                    id: id.into(),
                    name: id.into(),
                },
            );
        }
        server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
        section_change(
            &mut a,
            Assign {
                session_id: "session".into(),
                section_id: Some("focus".into()),
            },
        );
        section_change(
            &mut b,
            Assign {
                session_id: "session".into(),
                section_id: Some("later".into()),
            },
        );
        if reverse {
            server_round(&mut server, &mut seq, &mut [&mut b, &mut a]);
        } else {
            server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
        }
        let prefs = a.sidebar_preferences().unwrap();
        assert_eq!(prefs, b.sidebar_preferences().unwrap());
        assert_eq!(
            prefs
                .sections
                .iter()
                .map(|s| s.session_ids.len())
                .sum::<usize>(),
            1
        );
        a.change_sidebar_pin(&SidebarPinChange::Pin {
            session_id: "session".into(),
            after: None,
            before: None,
        })
        .unwrap();
        section_change(
            &mut b,
            Assign {
                session_id: "session".into(),
                section_id: Some("focus".into()),
            },
        );
        if reverse {
            server_round(&mut server, &mut seq, &mut [&mut b, &mut a]);
        } else {
            server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
        }
        let prefs = a.sidebar_preferences().unwrap();
        assert_eq!(prefs, b.sidebar_preferences().unwrap());
        assert_eq!(
            prefs.pinned_session_ids.len()
                + prefs
                    .sections
                    .iter()
                    .map(|s| s.session_ids.len())
                    .sum::<usize>(),
            1
        );
    }
}

fn scheduled_order(doc: &RegistryDoc) -> Vec<String> {
    doc.sidebar_preferences().unwrap().scheduled_task_order
}

fn move_scheduled(doc: &mut RegistryDoc, task: &str, order: &[&str]) {
    section_change(
        doc,
        mast_proto::SidebarSectionChange::MoveScheduled {
            task_id: task.into(),
            order: order.iter().map(|s| (*s).to_owned()).collect(),
        },
    );
}

#[test]
fn scheduled_task_order_keys_unplaced_tasks_syncs_and_starts_empty() {
    let mut a = RegistryDoc::new("a");
    let mut b = RegistryDoc::new("b");
    let mut server = HashMap::new();
    let mut seq = 0;
    // Existing data has no placed tasks, so every task keeps its default order.
    pin_sessions(&mut a, &["session"]);
    assert!(scheduled_order(&a).is_empty());
    // The first drag places every visible task, so the result reads back as shown.
    move_scheduled(&mut a, "b", &["b", "a", "c"]);
    assert_eq!(scheduled_order(&a), ["b", "a", "c"]);
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    assert_eq!(scheduled_order(&b), ["b", "a", "c"]);
    // A later move on the other device keeps the tasks it did not touch in place.
    move_scheduled(&mut b, "c", &["c", "b", "a"]);
    server_round(&mut server, &mut seq, &mut [&mut b, &mut a]);
    assert_eq!(scheduled_order(&a), ["c", "b", "a"]);
    assert_eq!(a.sidebar_preferences(), b.sidebar_preferences());
}

#[test]
fn scheduled_task_order_concurrent_moves_converge_and_invalid_moves_are_rejected() {
    for reverse in [false, true] {
        let mut a = RegistryDoc::new("a");
        let mut b = RegistryDoc::new("b");
        let mut server = HashMap::new();
        let mut seq = 0;
        move_scheduled(&mut a, "x", &["x", "y", "z"]);
        server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
        move_scheduled(&mut a, "z", &["z", "x", "y"]);
        move_scheduled(&mut b, "y", &["y", "x", "z"]);
        if reverse {
            server_round(&mut server, &mut seq, &mut [&mut b, &mut a]);
        } else {
            server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
        }
        let merged = scheduled_order(&a);
        assert_eq!(merged, scheduled_order(&b));
        let mut sorted = merged.clone();
        sorted.sort();
        assert_eq!(sorted, ["x", "y", "z"]);
    }
    let mut doc = RegistryDoc::new("a");
    for (task, order) in [("t", vec!["a"]), ("", vec![""]), ("t", vec!["t", "bad id"])] {
        let change = mast_proto::SidebarSectionChange::MoveScheduled {
            task_id: task.into(),
            order: order.into_iter().map(str::to_owned).collect(),
        };
        assert!(
            doc.change_sidebar_pin(&mast_proto::SidebarPinChange::Section { change })
                .is_err()
        );
    }
}

fn scheduled_pins(doc: &RegistryDoc) -> Vec<String> {
    doc.sidebar_preferences().unwrap().scheduled_pinned_task_ids
}

fn pin_scheduled(doc: &mut RegistryDoc, task: &str, pinned: bool) {
    section_change(
        doc,
        mast_proto::SidebarSectionChange::PinScheduled {
            task_id: task.into(),
            pinned,
        },
    );
}

#[test]
fn scheduled_pins_default_to_none_sync_survive_restart_and_replay() {
    let mut a = RegistryDoc::new("a");
    let mut b = RegistryDoc::new("b");
    let mut server = HashMap::new();
    let mut seq = 0;
    // No stored pin means unpinned, which is also what existing data reads as.
    pin_sessions(&mut a, &["session"]);
    assert!(scheduled_pins(&a).is_empty());
    // Unpinning a task that was never pinned writes nothing.
    pin_scheduled(&mut a, "x", false);
    assert!(scheduled_pins(&a).is_empty());
    pin_scheduled(&mut a, "x", true);
    // A replayed intent changes nothing.
    pin_scheduled(&mut a, "x", true);
    assert_eq!(scheduled_pins(&a), ["x"]);
    // Pinning is independent of the drag order.
    assert!(scheduled_order(&a).is_empty());
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    assert_eq!(scheduled_pins(&b), ["x"]);
    // A fresh client built from the persisted bytes still has the pin.
    let restarted = RegistryDoc::from_bytes(&b.to_bytes().unwrap(), "b").unwrap();
    assert_eq!(scheduled_pins(&restarted), ["x"]);
    // Unpin on the other device syncs back.
    pin_scheduled(&mut b, "x", false);
    server_round(&mut server, &mut seq, &mut [&mut b, &mut a]);
    assert!(scheduled_pins(&a).is_empty());
    assert_eq!(a.sidebar_preferences(), b.sidebar_preferences());
}

#[test]
fn scheduled_pin_and_unpin_race_converges_and_other_tasks_are_untouched() {
    for reverse in [false, true] {
        let mut a = RegistryDoc::new("a");
        let mut b = RegistryDoc::new("b");
        let mut server = HashMap::new();
        let mut seq = 0;
        pin_scheduled(&mut a, "x", true);
        pin_scheduled(&mut a, "keep", true);
        server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
        pin_scheduled(&mut a, "x", false);
        pin_scheduled(&mut b, "x", true);
        pin_scheduled(&mut b, "other", true);
        if reverse {
            server_round(&mut server, &mut seq, &mut [&mut b, &mut a]);
        } else {
            server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
        }
        assert_eq!(scheduled_pins(&a), scheduled_pins(&b));
        assert!(scheduled_pins(&a).contains(&"keep".to_owned()));
        assert!(scheduled_pins(&a).contains(&"other".to_owned()));
    }
    let mut doc = RegistryDoc::new("a");
    for task in ["", "bad id"] {
        let change = mast_proto::SidebarSectionChange::PinScheduled {
            task_id: task.into(),
            pinned: true,
        };
        assert!(
            doc.change_sidebar_pin(&mast_proto::SidebarPinChange::Section { change })
                .is_err()
        );
    }
}

#[test]
fn sidebar_sections_migration_is_replay_safe_and_preserves_newer_remote_intent() {
    use mast_proto::SidebarSectionChange::*;
    let mut a = RegistryDoc::new("a");
    let mut b = RegistryDoc::new("b");
    let mut server = HashMap::new();
    let mut seq = 0;
    a.upsert_chat(&chat("session", "a")).unwrap();
    let import = Import {
        sections: vec![mast_proto::SidebarSection {
            id: "focus".into(),
            name: "Focus".into(),
            collapsed: true,
            session_ids: vec!["session".into()],
        }],
    };
    section_change(&mut a, import.clone());
    // Offline outbox survives restart before it reaches the other device.
    let mut a = RegistryDoc::from_bytes(&a.to_bytes().unwrap(), "a").unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    assert!(b.sidebar_preferences().unwrap().sections[0].collapsed);
    section_change(
        &mut b,
        Assign {
            session_id: "session".into(),
            section_id: None,
        },
    );
    section_change(
        &mut b,
        Rename {
            id: "focus".into(),
            name: "Renamed".into(),
        },
    );
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    section_change(&mut a, import.clone());
    assert_eq!(a.sidebar_preferences().unwrap().sections[0].name, "Renamed");
    assert!(
        a.sidebar_preferences().unwrap().sections[0]
            .session_ids
            .is_empty()
    );
    section_change(&mut b, Delete { id: "focus".into() });
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    section_change(&mut a, import);
    assert!(a.sidebar_preferences().unwrap().sections.is_empty());
    assert!(a.chat("session").unwrap().is_some());
}

#[test]
fn sidebar_sections_honor_pin_toggles_from_older_clients() {
    use mast_proto::SidebarSectionChange::*;
    let mut doc = RegistryDoc::new("a");
    pin_sessions(&mut doc, &["session"]);
    section_change(
        &mut doc,
        Create {
            id: "focus".into(),
            name: "Focus".into(),
        },
    );
    section_change(
        &mut doc,
        Assign {
            session_id: "session".into(),
            section_id: Some("focus".into()),
        },
    );
    assert!(
        doc.sidebar_preferences()
            .unwrap()
            .pinned_session_ids
            .is_empty()
    );
    // An older client still only writes the existing per-pin fields.
    doc.write(
        KIND_SIDEBAR_PINS,
        "session",
        OpKind::Upsert,
        fields([("pinned", json!(true))]),
    );
    let prefs = doc.sidebar_preferences().unwrap();
    assert_eq!(prefs.pinned_session_ids, ["session"]);
    assert!(prefs.sections[0].session_ids.is_empty());
    doc.write(
        KIND_SIDEBAR_PINS,
        "session",
        OpKind::Upsert,
        fields([("pinned", json!(false))]),
    );
    let prefs = doc.sidebar_preferences().unwrap();
    assert!(prefs.pinned_session_ids.is_empty());
    assert!(prefs.sections[0].session_ids.is_empty());
    section_change(
        &mut doc,
        Assign {
            session_id: "session".into(),
            section_id: Some("focus".into()),
        },
    );
    assert_eq!(
        doc.sidebar_preferences().unwrap().sections[0].session_ids,
        ["session"]
    );
}

#[test]
fn kind_generations_track_exactly_the_kinds_that_changed() {
    let mut a = RegistryDoc::new("dev-a");
    let mut b = RegistryDoc::new("dev-b");
    let (mut server, mut seq) = (HashMap::new(), 0u64);
    let outline = |doc: &RegistryDoc| doc.work_outline_inputs_generation();

    let start = outline(&a);
    // A device row is not a Work Outline input.
    a.upsert_device(&device("dev-a", "Laptop")).unwrap();
    assert_eq!(outline(&a), start, "devices never move the outline marker");
    assert!(a.kinds_generation(&[KIND_DEVICES]) > start);
    // A local Chat write is.
    a.upsert_chat(&chat("chat-1", "dev-a")).unwrap();
    let after_chat = outline(&a);
    assert!(after_chat > start);

    // Applied frames: b sees a's device-only batch without an outline move,
    // then its Chat batch with one.
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    let b_mark = outline(&b);
    assert!(b_mark > 0, "applied chat rows move the marker");
    let a_mark = outline(&a);
    a.rename_device("dev-a", "Laptop 2").unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    assert_eq!(outline(&b), b_mark, "a renamed device moves nothing");
    // Retiring a's device batch (ack) and its echo touched only devices.
    assert_eq!(outline(&a), a_mark);

    // A hello `state` frame counts for every kind.
    let rows: Vec<RegistryRow> = server.values().cloned().collect();
    let _ = b.apply_state(seq, true, 0, rows);
    assert!(outline(&b) > b_mark);
}

#[test]
fn outline_fingerprint_ignores_chat_and_session_writes_the_outline_cannot_see() {
    let mut doc = RegistryDoc::new("dev-a");
    doc.upsert_space(&space("space-1", "dev-a", "/tmp/repo")).unwrap();
    let mut c = chat("chat-1", "dev-a");
    c.space_id = Some("space-1".into());
    doc.upsert_chat(&c).unwrap();
    let mark = |doc: &RegistryDoc| {
        (
            doc.work_outline_structure_generation(),
            doc.work_outline_chat_session_fingerprint(),
        )
    };
    let start = mark(&doc);
    // Heartbeats and renames bump the chat/session generations only.
    let before = doc.work_outline_inputs_generation();
    doc.upsert_session(&session("chat-1", "dev-a", SessionStatus::Working)).unwrap();
    doc.rename_chat("chat-1", "Renamed").unwrap();
    assert!(doc.work_outline_inputs_generation() > before);
    assert_eq!(mark(&doc), start, "invisible writes keep the marker");
    // Archiving a chat is visible.
    doc.set_chat_archived("chat-1", true).unwrap();
    assert_ne!(mark(&doc), start);
    // A chat in another Space moves it too: an assignment here may name it.
    let after = mark(&doc);
    let mut other = chat("chat-2", "dev-a");
    other.space_id = Some("space-2".into());
    doc.upsert_chat(&other).unwrap();
    assert_ne!(mark(&doc), after);
    // Becoming a standing role's predecessor hides a chat: visible.
    let after = mark(&doc);
    let mut replaced = other.clone();
    replaced.standing_role_successor = Some("chat-1".into());
    doc.upsert_chat(&replaced).unwrap();
    assert_ne!(mark(&doc), after);
    // A message preview is not.
    let after = mark(&doc);
    let mut previewed = replaced.clone();
    previewed.last_message_preview = Some("hello".into());
    doc.upsert_chat(&previewed).unwrap();
    assert_eq!(mark(&doc), after);
}

#[test]
fn coordinator_judgement_generation_ignores_session_writes() {
    let mut doc = RegistryDoc::new("dev-a");
    doc.upsert_space(&space("space-1", "dev-a", "/tmp/repo")).unwrap();
    let mut c = chat("chat-1", "dev-a");
    c.space_id = Some("space-1".into());
    doc.upsert_chat(&c).unwrap();
    let start = doc.coordinator_judgement_generation();
    // Heartbeats and turn bookkeeping are session rows: the memo of role-less
    // verdicts survives them.
    doc.upsert_session(&session("chat-1", "dev-a", SessionStatus::Working)).unwrap();
    doc.upsert_session(&session("chat-1", "dev-a", SessionStatus::Idle)).unwrap();
    assert_eq!(doc.coordinator_judgement_generation(), start);
    // A worker started under the chat, or the chat archived, is a Chat write.
    let mut worker = chat("chat-2", "dev-a");
    worker.space_id = Some("space-1".into());
    worker.parent_chat_id = Some("chat-1".into());
    doc.upsert_chat(&worker).unwrap();
    let with_worker = doc.coordinator_judgement_generation();
    assert!(with_worker > start);
    doc.set_chat_archived("chat-2", true).unwrap();
    assert!(doc.coordinator_judgement_generation() > with_worker);
}

/// A local profile's queued writes settle into the table: every overlay
/// read (live rows, tombstones, per-field clocks) is unchanged, the queue
/// is empty, and the settled state survives a persist round trip.
#[test]
fn settling_pending_locally_keeps_the_overlay_view() {
    let mut doc = RegistryDoc::new("dev-a");
    doc.upsert_space(&space("space-1", "dev-a", "/tmp/repo"))
        .unwrap();
    for i in 0..3 {
        doc.upsert_chat(&chat(&format!("chat-{i}"), "dev-a"))
            .unwrap();
    }
    for status in [SessionStatus::Working, SessionStatus::Idle] {
        doc.upsert_session(&session("chat-0", "dev-a", status))
            .unwrap();
    }
    assert!(doc.rename_chat("chat-1", "Renamed").unwrap());
    assert!(doc.delete_chat("chat-2").unwrap());
    let rows = |doc: &RegistryDoc| {
        let mut rows: Vec<String> = [KIND_SPACES, KIND_CHATS, KIND_SESSIONS]
            .iter()
            .flat_map(|kind| {
                ["space-1", "chat-0", "chat-1", "chat-2"]
                    .map(|id| format!("{:?}", doc.row(kind, id)))
            })
            .collect();
        rows.sort();
        rows
    };
    let before = rows(&doc);
    let chats = doc.read_chats().unwrap();
    assert!(doc.pending_len() > 0);

    assert!(doc.settle_pending_locally());
    assert_eq!(doc.pending_len(), 0);
    assert_eq!(rows(&doc), before, "same rows, tombstones and clocks");
    assert_eq!(doc.read_chats().unwrap(), chats);
    assert_eq!(doc.row_state(KIND_CHATS, "chat-2"), RowState::Tombstoned);
    assert!(!doc.settle_pending_locally(), "nothing left to settle");

    let reloaded = RegistryDoc::from_bytes(&doc.to_bytes().unwrap(), "dev-a").unwrap();
    assert_eq!(reloaded.pending_len(), 0);
    assert_eq!(rows(&reloaded), before);
}

/// Settling is memory-only and persists as one snapshot: a crash after the
/// settle but before the save reloads the previous snapshot with its queue
/// intact (nothing lost), and the next save stores rows and empty queue
/// together.
#[test]
fn a_crash_before_the_settled_save_loses_nothing() {
    let mut doc = RegistryDoc::new("dev-a");
    doc.upsert_space(&space("space-1", "dev-a", "/tmp/repo"))
        .unwrap();
    doc.upsert_chat(&chat("chat-0", "dev-a")).unwrap();
    assert!(doc.rename_chat("chat-0", "Renamed").unwrap());
    let on_disk = doc.to_bytes().unwrap();
    let view = |doc: &RegistryDoc| {
        (
            format!("{:?}", doc.row(KIND_SPACES, "space-1")),
            format!("{:?}", doc.row(KIND_CHATS, "chat-0")),
        )
    };
    let before = view(&doc);

    assert!(doc.settle_pending_locally());
    // Crash here: the settled state never reached disk.
    let recovered = RegistryDoc::from_bytes(&on_disk, "dev-a").unwrap();
    assert!(recovered.pending_len() > 0, "the queue is still on disk");
    assert_eq!(view(&recovered), before);

    let saved = RegistryDoc::from_bytes(&doc.to_bytes().unwrap(), "dev-a").unwrap();
    assert_eq!(saved.pending_len(), 0);
    assert_eq!(view(&saved), before);
}

/// A replica that has applied server state never settles (its writes still
/// owe that server a push), and a settled replica that meets a server
/// re-queues every row with its original clocks.
#[test]
fn settling_stops_at_a_server_and_rows_requeue_for_one() {
    let mut synced = RegistryDoc::new("dev-a");
    assert!(synced.apply_rows(1, Vec::new()));
    synced.upsert_chat(&chat("chat-0", "dev-a")).unwrap();
    assert!(!synced.settle_pending_locally());
    assert_eq!(synced.pending_len(), 1);

    let mut local = RegistryDoc::new("dev-a");
    local.upsert_chat(&chat("chat-0", "dev-a")).unwrap();
    assert!(local.rename_chat("chat-0", "Renamed").unwrap());
    let row = local.row(KIND_CHATS, "chat-0").unwrap();
    assert!(local.settle_pending_locally());
    let written = local.batches_written();
    local.queue_rows_for_server();
    assert!(local.batches_written() > written);
    let pushed = local.take_pushable();
    let seed = pushed
        .iter()
        .flat_map(|batch| &batch.ops)
        .find(|op| op.kind == KIND_CHATS && op.id == "chat-0")
        .expect("the settled row goes out");
    assert_eq!(seed.clocks.as_ref(), Some(&row.clocks), "original clocks");
    assert_eq!(local.row(KIND_CHATS, "chat-0"), Some(row));
}

/// The in-place read (nothing pending for the kind) must parse exactly what
/// the overlay path parses, with tombstones skipped.
#[test]
fn read_kind_in_place_matches_the_overlay_path() {
    let mut doc = RegistryDoc::new("dev-a");
    for i in 0..5 {
        doc.upsert_chat(&chat(&format!("c{i}"), "dev-a")).unwrap();
    }
    assert!(doc.rename_chat("c2", "Renamed").unwrap());
    assert!(doc.delete_chat("c3").unwrap());
    // Queued writes force the overlay path; once settled the in-place one.
    assert!(!doc.pending.is_empty());
    let mut overlay = doc.read_chats().unwrap();
    assert!(doc.settle_pending_locally());
    assert!(doc.pending.is_empty());
    let mut in_place = doc.read_chats().unwrap();
    overlay.sort_by(|a, b| a.id.cmp(&b.id));
    in_place.sort_by(|a, b| a.id.cmp(&b.id));
    assert_eq!(overlay, in_place);
    assert_eq!(in_place.len(), 4, "the deleted chat is skipped");
    assert_eq!(
        in_place
            .iter()
            .find(|c| c.id == "c2")
            .unwrap()
            .title
            .as_deref(),
        Some("Renamed")
    );
}

/// Frozen synthetic registry1 bytes in the v0.2.82 format. The names mirror
/// test_support/upgrade_fixture.rs. Keep this independent of the current encoder.
const NATIVE_0282_REGISTRY: &[u8] = include_bytes!("fixtures/v0.2.82-native.json");

#[test]
fn native_0282_registry_decodes_and_reserializes_cleanly() {
    let device = "upgrade-fixture-device";
    let doc = RegistryDoc::from_bytes(NATIVE_0282_REGISTRY, device).unwrap();
    assert_eq!(doc.cursor(), 4);
    assert_eq!(doc.pending_len(), 1);
    let chat = doc.chat("upgrade-fixture-chat").unwrap().unwrap();
    assert_eq!(chat.title.as_deref(), Some("Fixture chat with a pending title"));
    assert!(doc.standing_roles().is_empty());

    let saved = doc.to_bytes().unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&saved).unwrap(),
        serde_json::from_slice::<Value>(NATIVE_0282_REGISTRY).unwrap(),
    );
    let reopened = RegistryDoc::from_bytes(&saved, device).unwrap();
    assert_eq!(reopened.chat(&chat.id).unwrap(), Some(chat));
}

#[test]
fn registry_snapshot_preserves_unrecognized_roles_beside_lead() {
    let (mut doc, item) = role_doc(&["first"]);
    let lead = doc.adopt_standing_role(StandingRoleKind::Lead, &item, "first", &[]).unwrap();
    doc.write(
        KIND_STANDING_ROLES,
        "future:project",
        OpKind::Upsert,
        fields([
            ("id", json!("future:project")),
            ("role", json!("future")),
            ("scopeItemId", json!("project")),
        ]),
    );

    let saved = doc.to_bytes().unwrap();
    let reopened = RegistryDoc::from_bytes(&saved, doc.device_id()).unwrap();
    assert_eq!(reopened.standing_roles(), vec![lead]);
    assert_eq!(
        reopened.row(KIND_STANDING_ROLES, "future:project").unwrap().fields["role"],
        json!("future"),
    );
}

#[test]
fn set_chat_parent_moves_detaches_and_refuses_cycles() {
    let mut doc = RegistryDoc::new("dev-a");
    for (id, parent) in [("a", None), ("b", Some("a")), ("c", Some("b")), ("x", None)] {
        let mut row = chat(id, "dev-a");
        row.space_id = Some("space".into());
        row.parent_chat_id = parent.map(Into::into);
        doc.upsert_chat(&row).unwrap();
    }
    let parent_of = |doc: &RegistryDoc, id: &str| doc.chat(id).unwrap().unwrap().parent_chat_id;
    assert_eq!(doc.set_chat_parent("c", Some("x"), "u", 1), Ok(true));
    assert_eq!(parent_of(&doc, "c").as_deref(), Some("x"));
    assert_eq!(doc.set_chat_parent("c", Some("x"), "u", 2), Ok(false));
    assert!(doc.set_chat_parent("a", Some("a"), "u", 3).is_err());
    assert!(doc.set_chat_parent("a", Some("b"), "u", 3).unwrap_err().contains("cycle"));
    assert_eq!(doc.set_chat_parent("c", None, "u", 4), Ok(true));
    assert_eq!(parent_of(&doc, "c"), None);
    let mut other = chat("o", "dev-a");
    other.space_id = Some("other".into());
    doc.upsert_chat(&other).unwrap();
    assert!(doc.set_chat_parent("o", Some("a"), "u", 5).unwrap_err().contains("Spaces"));
}

// ── snapshot encoding and persist marks ─────────────────────────────────────

/// The by-reference encoder writes the same bytes the owned `PersistedState`
/// did, so snapshots from either build load in the other.
#[test]
fn to_bytes_matches_the_owned_persisted_state_layout() {
    let mut doc = RegistryDoc::new("dev-a");
    doc.upsert_chat(&chat("chat-1", "dev-a")).unwrap();
    doc.upsert_session(&session("chat-1", "dev-a", SessionStatus::Working)).unwrap();
    assert!(doc.apply_rows(1, Vec::new()));
    let bytes = doc.to_bytes().unwrap();
    let owned = PersistedState {
        v: 1,
        resync_epoch: CURRENT_RESYNC_EPOCH,
        device_id: doc.device_id.clone(),
        server_seq: doc.server_seq,
        gc_floor: doc.gc_floor,
        clock: doc.clock.clone(),
        rows: doc.authoritative.values().flat_map(|m| m.values().cloned()).collect(),
        pending: doc.pending.clone(),
    };
    assert_eq!(bytes, serde_json::to_vec(&owned).unwrap());
    let reloaded = RegistryDoc::from_bytes(&bytes, "dev-a").unwrap();
    assert_eq!(reloaded.to_bytes().unwrap(), bytes);
}

/// Reads leave the persist mark alone; every kind of persisted change moves it.
#[test]
fn persist_mark_moves_only_when_persisted_state_changes() {
    let mut doc = RegistryDoc::new("dev-a");
    let start = doc.persist_mark();
    let _ = doc.read_sessions().unwrap();
    let _ = doc.take_pushable();
    doc.mark_disconnected();
    assert_eq!(doc.persist_mark(), start, "reads and in-flight flags are not persisted");

    doc.upsert_session(&session("chat-1", "dev-a", SessionStatus::Working)).unwrap();
    let written = doc.persist_mark();
    assert_ne!(written, start, "a row write");

    let _ = doc.mint_hlc();
    let minted = doc.persist_mark();
    assert_ne!(minted, written, "a minted clock is persisted");

    assert!(doc.settle_pending_locally());
    assert_ne!(doc.persist_mark(), minted, "settling empties the queue");
    let settled = doc.persist_mark();
    assert!(!doc.settle_pending_locally());
    assert_eq!(doc.persist_mark(), settled, "a settle with nothing queued");
}
