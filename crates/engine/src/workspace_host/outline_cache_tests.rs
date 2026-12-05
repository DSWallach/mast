//! The shared Work Outline cache never serves a stale outline: random write
//! sequences (items, assignments, requests, roles, artifacts, Chats, session
//! rows, friction, previews, raw row edits and deletes) are applied, and
//! after each one the cached outline of every Space equals a fresh
//! materialization of that Space's inputs.

use std::collections::BTreeMap;
use std::sync::Arc;

use mast_doc::{OpKind, RegistryDoc, RowOp};
use mast_proto::work_outline::{
    ArchiveWorkItemParams, AssignChatToWorkItemParams, CreateWorkItemParams,
    DescendantArchivePolicy, UpdateWorkItemParams, WorkItemChanges, WorkItemStatus,
    WorkOutlineActor, WorkOutlineActorKind, WorkOutlineMutation, WorkOutlinePlacement,
};
use mast_sync::DocsStore;
use serde_json::{Value, json};

use super::{WorkspaceHost, WorkspaceHostConfig};

const SPACES: [&str; 2] = ["space-a", "space-b"];
const DEVICE: &str = "test-device";

/// Small deterministic generator (no extra dependency; a failing seed replays).
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<'a>(&mut self, of: &'a [String]) -> Option<&'a String> {
        (!of.is_empty()).then(|| &of[self.below(of.len())])
    }
}

fn open_host(dir: &std::path::Path) -> WorkspaceHost {
    WorkspaceHost::open(
        Arc::new(DocsStore::open(dir).unwrap()),
        WorkspaceHostConfig {
            device_id: DEVICE.into(),
            device_name: "Test device".into(),
            platform: "linux".into(),
            org_id: "test-org".into(),
            user_id: "test-user".into(),
            edge: None,
        },
    )
    .unwrap()
}

fn actor() -> WorkOutlineActor {
    WorkOutlineActor {
        kind: WorkOutlineActorKind::User,
        device_id: DEVICE.into(),
        chat_id: None,
        message_id: None,
    }
}

fn raw_set(doc: &mut RegistryDoc, kind: &str, id: &str, fields: Vec<(&str, Value)>) {
    let hlc = doc.mint_hlc();
    let set: BTreeMap<String, Value> = fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
    let _ = doc.write_ops(vec![RowOp {
        kind: kind.to_owned(),
        id: id.to_owned(),
        op: OpKind::Update,
        set: Some(set),
        hlc,
        clocks: None,
    }]);
}

fn raw_delete(doc: &mut RegistryDoc, kind: &str, id: &str) {
    let hlc = doc.mint_hlc();
    let _ = doc.write_ops(vec![RowOp {
        kind: kind.to_owned(),
        id: id.to_owned(),
        op: OpKind::Delete,
        set: None,
        hlc,
        clocks: None,
    }]);
}

fn new_chat(id: &str, space: Option<&str>, created_secs: u64) -> mast_proto::Chat {
    serde_json::from_value(json!({
        "id": id,
        "deviceId": DEVICE,
        "title": format!("chat {id}"),
        "archived": false,
        "createdAt": chrono::DateTime::from_timestamp(1_700_000_000 + created_secs as i64, 0).unwrap(),
        "spaceId": space,
    }))
    .unwrap()
}

fn friction(space: &str, chat: &str, summary: &str, time: i64) -> mast_proto::FrictionReport {
    use mast_proto::{FrictionKind, FrictionProvenance, FrictionSource, FrictionStatus};
    mast_proto::FrictionReport {
        id: String::new(),
        space_name: None,
        kind: FrictionKind::Bug,
        summary: summary.into(),
        what_happened: "Failure".into(),
        workaround: None,
        suggestion: None,
        approval: None,
        severity: None,
        links: vec![],
        provenance: FrictionProvenance {
            chat_id: chat.into(),
            harness: "codex".into(),
            model: None,
            space_id: space.into(),
            work_item_id: None,
            branch: None,
            created_at: time,
            source: FrictionSource::Agent,
            file_name: None,
        },
        fingerprint: String::new(),
        occurrences: 0,
        occurrence_history: Vec::new(),
        last_seen: 0,
        status: FrictionStatus::Open,
        promoted_item_id: None,
        promoted_at: None,
    }
}

/// Cached == fresh for every Space; `step` names the write for the failure.
fn assert_cache_fresh(host: &WorkspaceHost, seed: u64, step: usize, what: &str) {
    for space in SPACES {
        // A background task of the host may write between the two reads;
        // compare only pairs read at one registry generation.
        for attempt in 0.. {
            let before = host.read(|doc| doc.generation());
            let cached = host.work_outline_snapshot_shared(space);
            let fresh = mast_doc::materialize_work_outline(space, &host.work_outline_inputs(space));
            if host.read(|doc| doc.generation()) != before && attempt < 10 {
                continue;
            }
            assert!(
                *cached == fresh,
                "seed {seed} step {step} ({what}): cached outline of {space} is stale"
            );
            break;
        }
    }
    // The role-holder index, and the per-chat role flags built on it, follow
    // every role write at once.
    for attempt in 0.. {
        let before = host.read(|doc| doc.generation());
        let chats = host.read_chats().unwrap_or_default();
        let indexed: Vec<_> = chats.iter().map(|chat| host.standing_role_of_chat(&chat.id)).collect();
        let fresh: Vec<_> = chats.iter().map(|chat| host.read(|doc| doc.standing_role_of_chat(&chat.id))).collect();
        let all = host.chat_role_flags();
        let flags = |flags: &mast_doc::ChatRoleFlags, id: &str| {
            (flags.held.get(id).copied(), flags.space_managers.contains(id))
        };
        let one: Vec<_> = chats.iter().map(|chat| flags(&host.chat_role_flags_of([chat.id.as_str()]), &chat.id)).collect();
        let full: Vec<_> = chats.iter().map(|chat| flags(&all, &chat.id)).collect();
        if host.read(|doc| doc.generation()) != before && attempt < 10 {
            continue;
        }
        assert!(indexed == fresh, "seed {seed} step {step} ({what}): role-holder index is stale");
        assert!(one == full, "seed {seed} step {step} ({what}): per-chat role flags differ from the full pass");
        break;
    }
}

/// One random write. Returns its name for the failure message. Writes that
/// the registry refuses (a closed item, a role conflict) are fine: the
/// check only needs the cache to follow whatever state results.
fn random_write(
    host: &WorkspaceHost,
    rng: &mut Lcg,
    items: &mut Vec<String>,
    chats: &mut Vec<String>,
    step: usize,
) -> &'static str {
    let now = 1_700_000_000_000 + step as i64 * 1_000;
    let op = format!("op-{step}");
    match rng.below(20) {
        0 | 1 => {
            let space = SPACES[rng.below(2)];
            let parent = if rng.below(3) == 0 { rng.pick(items).cloned() } else { None };
            let created = host.mutate(|doc| {
                doc.apply_work_outline_mutation(
                    &WorkOutlineMutation::CreateWorkItem(CreateWorkItemParams {
                        space_id: space.into(),
                        parent_work_item_id: parent,
                        placement: WorkOutlinePlacement::Last,
                        title: format!("item {step}"),
                        description: None,
                        status: None,
                        operation_id: op.clone(),
                    }),
                    &actor(),
                    now,
                )
            });
            if let Ok(result) = created
                && let Some(id) = result.work_item_id
            {
                items.push(id);
            }
            "create item"
        }
        2 => {
            let Some(item) = rng.pick(items).cloned() else { return "update item (none)" };
            let status = [
                None,
                Some(WorkItemStatus::Completed),
                Some(WorkItemStatus::Active),
            ][rng.below(3)];
            let _ = host.mutate(|doc| {
                doc.apply_work_outline_mutation(
                    &WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
                        work_item_id: item,
                        changes: WorkItemChanges {
                            title: Some(format!("renamed {step}")),
                            status,
                            ..Default::default()
                        },
                        operation_id: op.clone(),
                    }),
                    &actor(),
                    now,
                )
            });
            "update item"
        }
        3 | 4 => {
            let (Some(item), Some(chat)) = (rng.pick(items).cloned(), rng.pick(chats).cloned()) else {
                return "assign chat (none)";
            };
            let _ = host.mutate(|doc| {
                doc.apply_work_outline_mutation(
                    &WorkOutlineMutation::AssignChatToWorkItem(AssignChatToWorkItemParams {
                        chat_id: chat,
                        work_item_id: item,
                        operation_id: op.clone(),
                    }),
                    &actor(),
                    now,
                )
            });
            "assign chat"
        }
        5 => {
            let Some(item) = rng.pick(items).cloned() else { return "archive item (none)" };
            let _ = host.mutate(|doc| {
                doc.apply_work_outline_mutation(
                    &WorkOutlineMutation::ArchiveWorkItem(ArchiveWorkItemParams {
                        work_item_id: item,
                        descendant_archive_policy: DescendantArchivePolicy::ArchiveDescendants,
                        operation_id: op.clone(),
                    }),
                    &actor(),
                    now,
                )
            });
            "archive item"
        }
        6 => {
            let (Some(item), Some(chat)) = (rng.pick(items).cloned(), rng.pick(chats).cloned()) else {
                return "request (none)";
            };
            let mutation: WorkOutlineMutation = serde_json::from_value(json!({
                "op": "createUserActionRequest",
                "workItemId": item,
                "origin": { "chatId": chat },
                "text": format!("decide {step}"),
                "operationId": op,
            }))
            .unwrap();
            let _ = host.mutate(|doc| doc.apply_work_outline_mutation(&mutation, &actor(), now));
            "user action request"
        }
        7 => {
            let (Some(item), Some(chat)) = (rng.pick(items).cloned(), rng.pick(chats).cloned()) else {
                return "role (none)";
            };
            let kind = [
                mast_proto::StandingRoleKind::Lead,
                mast_proto::StandingRoleKind::Reviewer,
                mast_proto::StandingRoleKind::Manager,
            ][rng.below(3)];
            if rng.below(3) == 0 {
                // Hand the chat's role on to another chat.
                let Some(to) = rng.pick(chats).cloned() else { return "rotate role (none)" };
                let _ = host.rotate_standing_role_for_chat(&chat, &to);
                return "rotate role";
            }
            let _ = host.mutate(|doc| doc.adopt_standing_role(kind, &item, &chat, &[]));
            "adopt role"
        }
        8 => {
            let view = mast_proto::ArtifactView {
                id: format!("artifact-{}", rng.below(4)),
                space_id: SPACES[rng.below(2)].into(),
                title: format!("plan {step}"),
                ..Default::default()
            };
            let _ = host.mutate(|doc| doc.put_artifact(&view));
            "artifact"
        }
        9 => {
            let id = format!("chat-{step}");
            let space = [Some(SPACES[0]), Some(SPACES[1]), None][rng.below(3)];
            let chat = new_chat(&id, space, rng.below(50) as u64);
            if host.mutate(|doc| doc.upsert_chat(&chat)).is_ok() {
                chats.push(id);
            }
            "new chat"
        }
        10 => {
            let Some(chat) = rng.pick(chats).cloned() else { return "archive chat (none)" };
            let archived = rng.below(2) == 0;
            let _ = host.mutate(|doc| doc.set_chat_archived(&chat, archived));
            "archive chat"
        }
        11 => {
            let Some(chat) = rng.pick(chats).cloned() else { return "move chat (none)" };
            let space = SPACES[rng.below(2)];
            let _ = host.mutate(|doc| doc.set_chat_space(&chat, space));
            "move chat"
        }
        12 => {
            let Some(chat) = rng.pick(chats).cloned() else { return "successor (none)" };
            let successor = if rng.below(2) == 0 { json!(null) } else { json!(format!("next-{step}")) };
            host.mutate(|doc| {
                raw_set(doc, mast_doc::KIND_CHATS, &chat, vec![("standingRoleSuccessor", successor)])
            });
            "successor marker"
        }
        13 => {
            let Some(chat) = rng.pick(chats).cloned() else { return "scheduled (none)" };
            let output = ["interactive", "background"][rng.below(2)];
            let info = if rng.below(4) == 0 {
                json!(null)
            } else {
                json!({
                    "taskId": format!("task-{}", rng.below(2)),
                    "taskName": "nightly",
                    "runId": format!("run-{step}"),
                    "sessionCreatedAt": 1_700_000_000_000_i64 + rng.below(100) as i64,
                    "retired": rng.below(4) == 0,
                    "output": output,
                })
            };
            host.mutate(|doc| raw_set(doc, mast_doc::KIND_CHATS, &chat, vec![("scheduledTaskInfo", info)]));
            "scheduled run info"
        }
        14 => {
            let Some(chat) = rng.pick(chats).cloned() else { return "preview (none)" };
            let at = 1_700_000_000_000_i64 + step as i64 * 1_000;
            // Now and then a value this build cannot decode (a newer
            // peer's), which drops the Chat from the outline until a later
            // write repairs it.
            let seen = if rng.below(8) == 0 { json!("not millis") } else { json!(at) };
            host.mutate(|doc| {
                raw_set(
                    doc,
                    mast_doc::KIND_CHATS,
                    &chat,
                    vec![
                        ("lastMessagePreview", json!(format!("preview {step}"))),
                        ("lastMessageAt", json!(at)),
                        ("lastSeenAt", seen),
                    ],
                )
            });
            let _ = host.mutate(|doc| doc.rename_chat(&chat, &format!("title {step}")));
            "preview + title"
        }
        15 => {
            let Some(chat) = rng.pick(chats).cloned() else { return "heartbeat (none)" };
            let session = mast_proto::Session {
                chat_id: chat,
                device_id: DEVICE.into(),
                status: [mast_proto::SessionStatus::Working, mast_proto::SessionStatus::Idle][rng.below(2)],
                started_at: None,
                updated_at: chrono::DateTime::from_timestamp(1_700_000_000 + step as i64, 0).unwrap(),
                last_completed_turn: None,
                awaiting_input: None,
                last_turn_tool_failures: None,
                todo_progress: None,
                job_wait: None,
            };
            let _ = host.mutate(|doc| doc.upsert_session(&session));
            "session heartbeat"
        }
        16 => {
            let Some(chat) = rng.pick(chats).cloned() else { return "execution session (none)" };
            let report = mast_proto::ExecutionSessionReport {
                id: format!("exec-{}", rng.below(3)),
                native_resume_id: None,
                harness: mast_proto::HarnessId::Mock,
                execution_root: format!("/tmp/root-{}", rng.below(2)),
                revision_id: None,
                revision_hash: None,
            };
            let _ = host.mutate(|doc| doc.report_execution_session(&chat, &report, now));
            "execution session report"
        }
        17 => {
            let space = SPACES[rng.below(2)];
            let chat = rng.pick(chats).cloned().unwrap_or_default();
            let report = friction(space, &chat, &format!("friction {}", rng.below(3)), now);
            let _ = host.mutate(|doc| doc.record_friction(report));
            "friction"
        }
        18 => {
            let Some(item) = rng.pick(items).cloned() else { return "raw item edit (none)" };
            let fields = match rng.below(3) {
                0 => vec![("title", json!(format!("raw {step}")))],
                1 => vec![("spaceId", json!(SPACES[rng.below(2)]))],
                _ => vec![("status", json!("blocked"))],
            };
            host.mutate(|doc| raw_set(doc, mast_doc::KIND_WORK_ITEMS, &item, fields));
            "raw item edit"
        }
        _ => {
            if rng.below(2) == 0 {
                let Some(item) = rng.pick(items).cloned() else { return "raw delete (none)" };
                host.mutate(|doc| raw_delete(doc, mast_doc::KIND_WORK_ITEMS, &item));
                "raw item delete"
            } else {
                let Some(chat) = rng.pick(chats).cloned() else { return "raw delete (none)" };
                host.mutate(|doc| raw_delete(doc, mast_doc::KIND_CHATS, &chat));
                "raw chat delete"
            }
        }
    }
}

#[tokio::test]
async fn the_shared_outline_matches_a_fresh_materialization_after_every_write() {
    for seed in [1_u64, 7, 42, 2026, 0xC0FFEE] {
        let dir = tempfile::tempdir().unwrap();
        let host = open_host(dir.path());
        for (n, space) in SPACES.iter().enumerate() {
            let row: mast_proto::Space = serde_json::from_value(json!({
                "id": space,
                "deviceId": DEVICE,
                "path": format!("/tmp/outline-cache-{n}"),
                "gitDetected": false,
                "createdAt": chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            }))
            .unwrap();
            host.mutate(|doc| doc.upsert_space(&row)).unwrap();
        }
        let mut rng = Lcg(seed);
        let mut items = Vec::new();
        let mut chats = Vec::new();
        assert_cache_fresh(&host, seed, 0, "empty");
        for step in 1..=250 {
            let what = random_write(&host, &mut rng, &mut items, &mut chats, step);
            // Sometimes let writes pile up between reads, as on an idle
            // engine where several writes land between two outline polls.
            if rng.below(4) != 0 {
                assert_cache_fresh(&host, seed, step, what);
            }
        }
        assert_cache_fresh(&host, seed, 251, "final");
    }
}

#[tokio::test]
async fn writes_the_outline_cannot_see_reuse_the_cached_outline() {
    let dir = tempfile::tempdir().unwrap();
    let host = open_host(dir.path());
    let space: mast_proto::Space = serde_json::from_value(json!({
        "id": SPACES[0],
        "deviceId": DEVICE,
        "path": "/tmp/outline-cache-reuse",
        "gitDetected": false,
        "createdAt": chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
    }))
    .unwrap();
    host.mutate(|doc| doc.upsert_space(&space)).unwrap();
    let chat = new_chat("watched", Some(SPACES[0]), 1);
    host.mutate(|doc| doc.upsert_chat(&chat)).unwrap();
    let first = host.work_outline_snapshot_shared(SPACES[0]);

    // A preview, a title and a heartbeat: same outline, same allocation.
    host.mutate(|doc| raw_set(doc, mast_doc::KIND_CHATS, "watched", vec![("lastMessagePreview", json!("hi"))]));
    host.mutate(|doc| doc.rename_chat("watched", "renamed")).unwrap();
    let session = mast_proto::Session {
        chat_id: "watched".into(),
        device_id: DEVICE.into(),
        status: mast_proto::SessionStatus::Working,
        started_at: None,
        updated_at: chrono::Utc::now(),
        last_completed_turn: None,
        awaiting_input: None,
        last_turn_tool_failures: None,
        todo_progress: None,
        job_wait: None,
    };
    host.mutate(|doc| doc.upsert_session(&session)).unwrap();
    let second = host.work_outline_snapshot_shared(SPACES[0]);
    assert!(Arc::ptr_eq(&first, &second), "an invisible write must not rematerialize");

    // Archiving the Chat is visible: a new outline.
    host.mutate(|doc| doc.set_chat_archived("watched", true)).unwrap();
    let third = host.work_outline_snapshot_shared(SPACES[0]);
    assert!(!Arc::ptr_eq(&second, &third));
    assert!(*third == mast_doc::materialize_work_outline(SPACES[0], &host.work_outline_inputs(SPACES[0])));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mutate_that_writes_nothing_wakes_no_watcher() {
    let dir = tempfile::tempdir().unwrap();
    let host = open_host(dir.path());
    let mut changes = host.watch_changes();
    changes.mark_unchanged();
    host.mutate(|doc| doc.generation());
    let _ = host.mutate(|doc| doc.rename_chat("no-such-chat", "title"));
    assert!(!changes.has_changed().unwrap(), "a no-op mutate must not wake watchers");
    host.mutate(|doc| doc.upsert_chat(&new_chat("woken", Some("space-a"), 1))).unwrap();
    assert!(changes.has_changed().unwrap(), "a real write wakes watchers");
}
