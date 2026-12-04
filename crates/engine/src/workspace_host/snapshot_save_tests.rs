//! Registry snapshot saves: skipping unchanged snapshots, the coalescing
//! schedule, shutdown flush, and a saves-per-minute measurement under a
//! synthetic change stream.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::time::Instant;

use super::{
    SNAPSHOT_SAVE_TIMING, SaveCoalescer, SaveTiming, WorkspaceHost, WorkspaceHostConfig,
};
use mast_sync::DocsStore;

fn config() -> WorkspaceHostConfig {
    WorkspaceHostConfig {
        device_id: "test-device".into(),
        device_name: "Test device".into(),
        platform: "linux".into(),
        org_id: "test-org".into(),
        user_id: "test-user".into(),
        edge: None,
    }
}

fn session(chat: &str, status: mast_proto::SessionStatus) -> mast_proto::Session {
    mast_proto::Session {
        chat_id: chat.into(),
        device_id: "test-device".into(),
        status,
        started_at: None,
        updated_at: chrono::Utc::now(),
        last_completed_turn: None,
        awaiting_input: None,
        last_turn_tool_failures: None,
        todo_progress: None,
        job_wait: None,
    }
}

fn written(host: &WorkspaceHost) -> u64 {
    host.inner.snapshot_stats.written.load(Ordering::Relaxed)
}

fn skipped(host: &WorkspaceHost) -> u64 {
    host.inner.snapshot_stats.skipped.load(Ordering::Relaxed)
}

// ── no-op skip ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn an_unchanged_registry_is_not_rewritten() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DocsStore::open(dir.path()).unwrap());
    let host = WorkspaceHost::open(store, config()).unwrap();
    let base = written(&host);
    assert!(base >= 1, "open persists the registry once");

    host.persist_registry_now().unwrap();
    host.flush();
    assert_eq!(written(&host), base, "nothing changed: no write");
    assert_eq!(skipped(&host), 2);

    // A bump with no registry change (a room rejoin does this) is skipped too.
    host.inner.bump_changed();
    host.persist_registry_now().unwrap();
    assert_eq!(written(&host), base);

    host.record_session(&session("chat-1", mast_proto::SessionStatus::Working));
    host.persist_registry_now().unwrap();
    assert_eq!(written(&host), base + 1, "a real change is written");
    host.persist_registry_now().unwrap();
    assert_eq!(written(&host), base + 1, "and only once");
}

// ── schedule ────────────────────────────────────────────────────────────────

const TIMING: SaveTiming = SNAPSHOT_SAVE_TIMING;

#[test]
fn an_isolated_change_saves_after_the_quiet_window() {
    let t0 = Instant::now();
    let mut schedule = SaveCoalescer::default();
    assert_eq!(schedule.due(TIMING), None, "clean: nothing due");
    schedule.changed(t0);
    assert_eq!(schedule.due(TIMING), Some(t0 + TIMING.quiet));
    schedule.saving();
    assert_eq!(schedule.due(TIMING), None);
}

#[test]
fn a_change_right_after_a_save_waits_for_the_minimum_gap() {
    let t0 = Instant::now();
    let mut schedule = SaveCoalescer::default();
    schedule.changed(t0);
    schedule.saving();
    schedule.saved(t0 + Duration::from_secs(1));
    schedule.changed(t0 + Duration::from_secs(2));
    assert_eq!(
        schedule.due(TIMING),
        Some(t0 + Duration::from_secs(1) + TIMING.min_gap)
    );
}

#[test]
fn a_steady_stream_saves_once_per_max_delay() {
    let t0 = Instant::now();
    let mut schedule = SaveCoalescer::default();
    // A change every 500 ms keeps the quiet window from ever closing.
    for step in 0..200u64 {
        schedule.changed(t0 + Duration::from_millis(500 * step));
    }
    assert_eq!(schedule.due(TIMING), Some(t0 + TIMING.max_delay));
}

#[test]
fn the_save_is_never_later_than_the_cap_after_the_first_change() {
    let t0 = Instant::now();
    let mut schedule = SaveCoalescer::default();
    schedule.changed(t0);
    schedule.saving();
    schedule.saved(t0 + Duration::from_secs(1));
    let first = t0 + Duration::from_secs(2);
    schedule.changed(first);
    schedule.changed(first + Duration::from_secs(29));
    let due = schedule.due(TIMING).unwrap();
    assert!(due <= first + TIMING.max_delay);
}

// ── synthetic stream: saves per minute, before and after ────────────────────

/// Replays `changes` (offsets from the start, sorted) against `timing`, with
/// each save taking `save_cost` (encode + write; the background task waits for
/// it, so changes during a save are seen when it ends). Returns the number of
/// saves in `span`.
fn simulate(timing: SaveTiming, save_cost: Duration, changes: &[Duration], span: Duration) -> u64 {
    let t0 = Instant::now();
    let end = t0 + span;
    let mut schedule = SaveCoalescer::default();
    let mut saves = 0;
    let mut next = 0;
    loop {
        let due = schedule.due(timing);
        let change_at = changes.get(next).map(|offset| t0 + *offset);
        match (due, change_at) {
            (Some(due), change) if change.is_none_or(|at| due <= at) => {
                if due >= end {
                    break;
                }
                schedule.saving();
                saves += 1;
                let done = due + save_cost;
                let mut seen = false;
                while changes.get(next).is_some_and(|offset| t0 + *offset < done) {
                    next += 1;
                    seen = true;
                }
                if seen {
                    schedule.changed(done);
                }
                schedule.saved(done);
            }
            (_, Some(at)) => {
                if at >= end {
                    break;
                }
                schedule.changed(at);
                next += 1;
            }
            (Some(_), None) | (None, None) => break,
        }
    }
    saves
}

/// The laptop's stream on 2026-12-04: about a dozen active chats, each
/// touching its session row every 10 s, plus a friction or status write every
/// 7 s. A 29 MB save took about 1.9 s there (31 saves in 90 s).
fn laptop_stream(span: Duration) -> Vec<Duration> {
    let mut changes = Vec::new();
    for chat in 0..12u64 {
        let mut at = Duration::from_millis(chat * 830);
        while at < span {
            changes.push(at);
            at += Duration::from_secs(10);
        }
    }
    let mut at = Duration::from_millis(300);
    while at < span {
        changes.push(at);
        at += Duration::from_secs(7);
    }
    changes.sort();
    changes
}

/// The old schedule: save 1 s after the first unsaved change.
const LEGACY: SaveTiming = SaveTiming {
    quiet: Duration::from_secs(1),
    min_gap: Duration::ZERO,
    max_delay: Duration::from_secs(1),
};

#[test]
fn saves_per_minute_under_the_laptop_change_stream() {
    let span = Duration::from_secs(600);
    let changes = laptop_stream(span);
    let cost = Duration::from_millis(1_900);
    let minutes = span.as_secs_f64() / 60.0;
    let before = simulate(LEGACY, cost, &changes, span) as f64 / minutes;
    let after = simulate(TIMING, cost, &changes, span) as f64 / minutes;
    eprintln!(
        "registry saves/min under {} changes/min: before {before:.1}, after {after:.1}",
        changes.len() as f64 / minutes
    );
    // The laptop measured ~20.7/min (31 in 90 s); the model must agree.
    assert!((17.0..=24.0).contains(&before), "legacy model: {before}");
    assert!(after <= 2.1, "coalesced: {after}");
}

// ── within the cap, and shutdown flush, on a live host ──────────────────────

#[tokio::test(start_paused = true)]
async fn a_real_change_is_saved_within_the_cap_under_a_steady_stream() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DocsStore::open(dir.path()).unwrap());
    let host = WorkspaceHost::open(store, config()).unwrap();
    let base = written(&host);
    let start = Instant::now();
    // A session touch every 500 ms for 2 minutes: the quiet window never
    // closes, so only the cap triggers saves.
    let mut first_save_at = None;
    while start.elapsed() < Duration::from_secs(120) {
        host.record_session(&session("chat-1", mast_proto::SessionStatus::Working));
        tokio::time::sleep(Duration::from_millis(500)).await;
        if first_save_at.is_none() && written(&host) > base {
            first_save_at = Some(start.elapsed());
        }
    }
    let first = first_save_at.expect("the stream was saved");
    assert!(
        first <= TIMING.max_delay + Duration::from_secs(2),
        "first save after {first:?}"
    );
    let saves = written(&host) - base;
    assert!((3..=5).contains(&saves), "{saves} saves in 120 s");
}

#[tokio::test]
async fn shutdown_flushes_a_change_the_schedule_has_not_saved_yet() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DocsStore::open(dir.path()).unwrap());
    let host = WorkspaceHost::open(store.clone(), config()).unwrap();
    host.record_session(&session("chat-1", mast_proto::SessionStatus::Working));
    host.shutdown();
    drop(host);
    let reopened = WorkspaceHost::open(store, config()).unwrap();
    assert_eq!(
        reopened.session("chat-1").map(|row| row.status),
        Some(mast_proto::SessionStatus::Working)
    );
}

// ── final handback ledger marks across an in-flight save ───────────────────

/// A Space with a parent chat and a worker assigned to an item under a
/// project, all on this device. Returns the assignment generation.
fn handback_fixture(host: &WorkspaceHost) -> String {
    use mast_proto::{
        AssignChatToWorkItemParams, CreateWorkItemParams, UpdateWorkItemParams, WorkItemChanges,
        WorkOutlineActor, WorkOutlineActorKind, WorkOutlineMutation, WorkOutlinePlacement,
    };
    use serde_json::json;
    let actor = WorkOutlineActor {
        kind: WorkOutlineActorKind::User,
        device_id: "test-device".into(),
        chat_id: None,
        message_id: None,
    };
    let chat = |id: &str, parent: Option<&str>| -> mast_proto::Chat {
        serde_json::from_value(json!({
            "id": id, "deviceId": "test-device", "createdAt": "2026-12-01T00:00:00Z",
            "archived": false, "spaceId": "sp", "parentChatId": parent,
        }))
        .expect("chat fixture")
    };
    let create = |doc: &mut mast_doc::RegistryDoc, op: &str, parent: Option<&str>| {
        doc.apply_work_outline_mutation(
            &WorkOutlineMutation::CreateWorkItem(CreateWorkItemParams {
                space_id: "sp".into(),
                parent_work_item_id: parent.map(str::to_owned),
                placement: WorkOutlinePlacement::Last,
                title: op.into(),
                description: None,
                status: None,
                operation_id: op.into(),
            }),
            &actor,
            1_700_000_000_000,
        )
        .unwrap()
        .work_item_id
        .unwrap()
    };
    host.mutate(|doc| {
        let space: mast_proto::Space = serde_json::from_value(json!({
            "id": "sp", "deviceId": "test-device", "path": "/tmp/sp",
            "createdAt": "2026-12-01T00:00:00Z",
        }))
        .expect("space fixture");
        doc.upsert_space(&space).unwrap();
        doc.upsert_chat(&chat("parent", None)).unwrap();
        doc.upsert_chat(&chat("worker", Some("parent"))).unwrap();
        let project = create(doc, "handback-project", None);
        doc.apply_work_outline_mutation(
            &WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
                work_item_id: project.clone(),
                changes: WorkItemChanges { is_project: Some(true), ..Default::default() },
                operation_id: "handback-mark-project".into(),
            }),
            &actor,
            1_700_000_000_000,
        )
        .unwrap();
        let item = create(doc, "handback-item", Some(&project));
        doc.apply_work_outline_mutation(
            &WorkOutlineMutation::AssignChatToWorkItem(AssignChatToWorkItemParams {
                chat_id: "worker".into(),
                work_item_id: item,
                operation_id: "handback-assign".into(),
            }),
            &actor,
            1_700_000_000_000,
        )
        .unwrap();
        doc.work_outline_snapshot("sp", true)
            .assignments
            .iter()
            .find(|a| a.chat_id == "worker")
            .and_then(|a| a.generation.clone())
            .expect("worker assignment generation")
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_final_handback_replay_during_an_in_flight_save_is_still_authenticated() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DocsStore::open(dir.path()).unwrap());
    let host = WorkspaceHost::open(store, config()).unwrap();
    let generation = handback_fixture(&host);
    // Saved now, so a background save before the first call has nothing to
    // write and skips before the gate.
    host.persist_registry_now().unwrap();

    let (reached_tx, reached) = std::sync::mpsc::sync_channel(0);
    let (release, release_rx) = std::sync::mpsc::sync_channel(0);
    *super::lock(&host.inner.snapshot_stats.write_gate) = Some((reached_tx, release_rx));

    let first_host = host.clone();
    let first_generation = generation.clone();
    let first = std::thread::spawn(move || {
        first_host.prepare_final_handback("handback-op", "worker", "sp", &first_generation, "Done", false)
    });
    // The first call's save has encoded its snapshot and copied the mark, and
    // is paused before the disk write.
    reached.recv().unwrap();
    let key = WorkspaceHost::final_handback_ledger_key(
        &host.mutate(|doc| doc.final_handback_intent("handback-op")).unwrap().unwrap(),
    );
    assert!(!host.ledger_holds(&key), "the write has not landed yet");
    // A same-operation replay checks local authentication now.
    let replayed = host
        .record_final_handback_intent("handback-op", "worker", "sp", &generation, "Done", false)
        .expect("a replay during the save is still authenticated");

    release.send(()).unwrap();
    let intent = first.join().unwrap().expect("the first call is saved");
    assert_eq!(replayed, intent);
    assert!(host.ledger_holds(&key), "the save recorded the mark");
    assert!(
        super::lock(&host.inner.pending_ledger_marks).is_empty(),
        "a saved mark leaves the pending list"
    );
    // And a replay after the save still succeeds through the full path.
    assert_eq!(
        host.prepare_final_handback("handback-op", "worker", "sp", &generation, "Done", false)
            .unwrap(),
        intent
    );
}
