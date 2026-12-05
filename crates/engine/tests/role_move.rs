//! `move_standing_role`: a Manager, Lead or Coordinator gives its role, item
//! and workers to a chat that already exists (C42), instead of starting a
//! successor. The target must be a live chat of the same Space and project.

#![allow(clippy::disallowed_methods)] // spawn sites here are tests

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use mast_engine::agent_tools::AgentTokenLease;
use mast_engine::{EngineCore, HarnessRegistry};
use mast_harness::{Harness, HarnessError, RunControls};
use mast_proto::{AgentEvent, DoneStatus, HarnessId, Model, ReasoningLevel, RunRequest, StandingRoleKind, derive_id, roles};
use mast_rpc::{RpcClient, methods};
use serde_json::{Value, json};

const DEVICE: &str = "dev-a";
const SPACE: &str = "space-1";
const ITEM_OP: &str = "item-p";

type Runs = Arc<Mutex<Vec<String>>>;

struct Scripted {
    runs: Runs,
}

#[async_trait]
impl Harness for Scripted {
    fn id(&self) -> HarnessId { HarnessId::ClaudeCode }
    fn display_name(&self) -> &str { "Scripted" }
    fn reasoning_levels(&self) -> &[ReasoningLevel] { &[ReasoningLevel::Medium] }
    fn deterministic_turn_end(&self) -> bool { true }
    async fn models(&self) -> Result<Vec<Model>, HarnessError> { Ok(Vec::new()) }
    fn instruction_support(&self) -> mast_harness::InstructionSupport {
        mast_harness::InstructionSupport::Supported {
            channel: mast_harness::InstructionChannel::Test,
            replace_strategy: mast_harness::InstructionReplaceStrategy::RespawnResume,
            max_bytes: 64 * 1024,
        }
    }
    async fn run(
        &self, request: RunRequest, _controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        self.runs.lock().unwrap().push(request.prompt.clone());
        Ok(futures::stream::iter([
            Ok(AgentEvent::TextDelta { text: "ok".into() }),
            Ok(AgentEvent::Done { status: DoneStatus::Completed, result: None, error: None, session_id: None }),
        ])
        .boxed())
    }
}

fn init_repo(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    let git = |args: &[&str]| {
        let output = mast_harness::git_command()
            .args(["-c", "user.name=Zeron Test", "-c", "user.email=test@zeron.invalid",
                "-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main"])
            .args(args)
            .current_dir(path)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git runs");
        assert!(output.status.success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    std::fs::write(path.join("README"), "README\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "README"]);
}

struct Rig {
    core: EngineCore,
    client: RpcClient,
    runs: Runs,
    root: std::path::PathBuf,
    item: String,
    /// The Manager's run lease: a token is only valid while it is held.
    manager_token: AgentTokenLease,
}

/// A host with a project `p`, a Manager chat holding its Manager role, and a
/// worker of the Manager.
async fn host() -> (Rig, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let (repo, data) = (root.join("repo"), root.join("data"));
    let runs: Runs = Arc::default();
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(Scripted { runs: runs.clone() }));
    init_repo(&repo);
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("device-id"), DEVICE).unwrap();
    let core = EngineCore::assemble(&data, Arc::new(registry), HarnessId::ClaudeCode, None).unwrap();
    core.test_disable_quota_gate();
    let client = mast_rpc::memory_client(core.rpc_service());
    let item = derive_id(ITEM_OP, roles::ITEM);
    client.call(methods::MUTATE, json!({"op":"createSpace","spaceId":SPACE,"deviceId":DEVICE,"path":repo})).await.unwrap();
    client.call(methods::WORK_OUTLINE_MUTATE,
        json!({"op":"createWorkItem","spaceId":SPACE,"title":"p","operationId":ITEM_OP})).await.unwrap();
    mark_project(&client, &item, "mark-p").await;
    core.workspace.create_chat("manager", Some(SPACE), Some(&core.device_id), None, None).unwrap();
    // A Manager works on its item, as every adoption path requires.
    client.call(methods::WORK_OUTLINE_MUTATE,
        json!({"op":"assignChatToWorkItem","chatId":"manager","workItemId":item,"operationId":"assign-manager"}))
        .await
        .unwrap();
    core.workspace.adopt_standing_role(StandingRoleKind::Manager, &item, "manager", &[]).unwrap();
    core.workspace
        .create_chat_with_parent("worker-1", Some(SPACE), Some(&core.device_id), None, None, Some("manager".into()))
        .unwrap();
    let manager_token = core.sessions.agent_tokens().mint("manager", "run-manager", SPACE, &core.device_id);
    let origin = client
        .call(mast_proto::agent_tools::AUTHENTICATE_METHOD, json!({"token": manager_token.token()}))
        .await
        .expect("the Manager's run token authenticates");
    assert_eq!(origin["chatId"], "manager");
    (Rig { core, client, runs, root, item, manager_token }, tmp)
}

async fn mark_project(client: &RpcClient, item: &str, op: &str) {
    client.call(methods::WORK_OUTLINE_MUTATE,
        json!({"op":"updateWorkItem","workItemId":item,"changes":{"isProject":true},"operationId":op})).await.unwrap();
}

fn chat(rig: &Rig, id: &str) {
    rig.core.workspace.create_chat(id, Some(SPACE), Some(&rig.core.device_id), None, None).unwrap();
}

async fn move_role(rig: &Rig, arguments: Value) -> Result<Value, String> {
    rig.client
        .call(mast_proto::agent_tools::TOOL_CALL_METHOD,
            json!({"token": rig.manager_token.token(), "tool": "move_standing_role", "arguments": arguments}))
        .await
        .map_err(|error| error.to_string())
}

async fn until(what: &str, mut ready: impl FnMut() -> bool) {
    for _ in 0..300 {
        if ready() { return; }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

fn parent_of(rig: &Rig, id: &str) -> Option<String> {
    rig.core.workspace.chat(id).unwrap().unwrap().parent_chat_id
}

/// Nothing changed: the Manager still holds the role and keeps its worker.
fn untouched(rig: &Rig) {
    let role = rig.core.workspace.standing_role_of_chat("manager").expect("the Manager keeps its role");
    assert_eq!(role.role, StandingRoleKind::Manager);
    assert_eq!(rig.core.workspace.superseded_by("manager"), None);
    assert_eq!(parent_of(rig, "worker-1").as_deref(), Some("manager"));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_role_item_and_workers_move_to_an_existing_chat_once() {
    let (rig, _tmp) = host().await;
    chat(&rig, "target");
    let args = json!({"targetChat":"target","summary":"Wave 3 is in review.","idempotencyKey":"move-1"});

    let reply = move_role(&rig, args.clone()).await.expect("the move succeeds");
    assert_eq!(reply["chatId"], "target");
    assert_eq!(reply["movedFrom"], "manager");
    assert_eq!(reply["replayed"], false);
    assert_eq!(reply["workItemId"], rig.item.as_str());
    assert_eq!(reply["workers"], json!(["worker-1"]));
    assert!(reply["detail"].as_str().unwrap().contains("Chat target now holds the role"), "{reply}");

    let role = rig.core.workspace.standing_role_of_chat("target").expect("the target holds the role");
    assert_eq!(role.role, StandingRoleKind::Manager);
    assert_eq!(role.scope_item_id, rig.item);
    assert_eq!(rig.core.workspace.standing_role_of_chat("manager"), None);
    assert_eq!(rig.core.workspace.superseded_by("manager").as_deref(), Some("target"));
    assert_eq!(rig.core.workspace.chat_assigned_work_item("target", SPACE).as_deref(), Some(rig.item.as_str()));
    assert_eq!(parent_of(&rig, "worker-1").as_deref(), Some("target"));
    let source = rig.core.workspace.chat("manager").unwrap().unwrap();
    assert!(source.archived && source.is_standing_role_predecessor(), "the source is archived as handed off");

    // The target is told, with the summary, on its next turn.
    until("the move notice runs on the target", || {
        rig.runs.lock().unwrap().iter().any(|prompt| prompt.contains("moved its") && prompt.contains("Wave 3 is in review."))
    }).await;

    // A retry with the same key replays the result and moves nothing again.
    let again = move_role(&rig, args).await.expect("the retry replays");
    assert_eq!(again["chatId"], "target");
    assert_eq!(again["replayed"], true);
    assert_eq!(parent_of(&rig, "worker-1").as_deref(), Some("target"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_of_the_source_can_take_the_role_over() {
    let (rig, _tmp) = host().await;
    let reply = move_role(&rig, json!({"targetChat":"worker-1","idempotencyKey":"move-to-worker"})).await
        .expect("a worker of the source can take the role");
    assert_eq!(reply["chatId"], "worker-1");
    assert_eq!(rig.core.workspace.standing_role_of_chat("worker-1").map(|role| role.role), Some(StandingRoleKind::Manager));
    assert_eq!(parent_of(&rig, "worker-1"), None, "it is no longer its own parent's worker");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_target_under_another_chat_takes_the_sources_place() {
    let (rig, _tmp) = host().await;
    chat(&rig, "lead");
    rig.core.workspace
        .create_chat_with_parent("lead-worker", Some(SPACE), Some(&rig.core.device_id), None, None, Some("lead".into()))
        .unwrap();
    move_role(&rig, json!({"targetChat":"lead-worker","idempotencyKey":"move-to-lead-worker"})).await
        .expect("another chat's worker can take the role");
    assert_eq!(parent_of(&rig, "lead-worker"), parent_of(&rig, "manager"),
        "the new Manager reports where the old one did, not to its former parent");
    assert_eq!(parent_of(&rig, "lead-worker"), None);
    assert_eq!(parent_of(&rig, "worker-1").as_deref(), Some("lead-worker"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_whose_rotation_fails_changes_nothing() {
    let (rig, _tmp) = host().await;
    chat(&rig, "lead");
    rig.core.workspace
        .create_chat_with_parent("target", Some(SPACE), Some(&rig.core.device_id), None, None, Some("lead".into()))
        .unwrap();
    rig.core.workspace
        .create_chat_with_parent("own-worker", Some(SPACE), Some(&rig.core.device_id), None, None, Some("target".into()))
        .unwrap();
    rig.core.workspace.set_fail_role_rotation(true);
    let error = move_role(&rig, json!({"targetChat":"target","idempotencyKey":"move-fails"})).await.unwrap_err();
    assert!(error.contains("injected role rotation failure"), "{error}");
    rig.core.workspace.set_fail_role_rotation(false);

    untouched(&rig);
    assert_eq!(parent_of(&rig, "target").as_deref(), Some("lead"), "the target keeps its parent");
    assert_eq!(parent_of(&rig, "own-worker").as_deref(), Some("target"), "the target keeps the chats it held before");
    assert_eq!(rig.core.workspace.chat_assigned_work_item("target", SPACE), None, "the target gets no item");
    assert_eq!(rig.core.workspace.handed_off_to("manager"), None, "no hand-off stays recorded");

    // Nothing left behind blocks a later move into the same target.
    move_role(&rig, json!({"targetChat":"target","idempotencyKey":"move-again"})).await.expect("a new move succeeds");
    assert_eq!(rig.core.workspace.standing_role_of_chat("target").map(|role| role.role), Some(StandingRoleKind::Manager));
    assert_eq!(parent_of(&rig, "worker-1").as_deref(), Some("target"));
    assert_eq!(parent_of(&rig, "own-worker").as_deref(), Some("target"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_whose_save_fails_after_rotation_still_tells_the_target_and_a_retry_finishes() {
    let (rig, _tmp) = host().await;
    chat(&rig, "target");
    let args = json!({"targetChat":"target","summary":"Save failed midway.","idempotencyKey":"move-save"});
    rig.core.workspace.set_fail_registry_save(true);
    let error = move_role(&rig, args.clone()).await.unwrap_err();
    rig.core.workspace.set_fail_registry_save(false);
    assert!(error.contains("injected registry save failure"), "{error}");

    // The rotation stood, and the target still got its notice and its wakes.
    assert_eq!(rig.core.workspace.standing_role_of_chat("target").map(|role| role.role), Some(StandingRoleKind::Manager));
    assert_eq!(parent_of(&rig, "worker-1").as_deref(), Some("target"));
    until("the move notice runs on the target despite the failed save", || {
        rig.runs.lock().unwrap().iter().any(|prompt| prompt.contains("moved its") && prompt.contains("Save failed midway."))
    }).await;

    // A retry with the same key saves, replays and sends no second notice.
    let again = move_role(&rig, args).await.expect("the retry finishes the move");
    assert_eq!(again["chatId"], "target");
    assert_eq!(again["replayed"], true);
    assert_eq!(again["workers"], json!(["worker-1"]));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let notices = rig.runs.lock().unwrap().iter().filter(|prompt| prompt.contains("Save failed midway.")).count();
    assert_eq!(notices, 1, "the notice is delivered once");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_whose_notice_is_not_saved_fails_and_a_retry_sends_the_saved_summary() {
    let (rig, _tmp) = host().await;
    chat(&rig, "target");
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(|event: &str, chat: &str| {
        event == "chat_persist_failure" && chat == "target"
    })));
    let error = move_role(&rig, json!({"targetChat":"target","summary":"Notice not saved.","idempotencyKey":"move-notice"}))
        .await
        .unwrap_err();
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(None);
    assert!(error.contains("notice could not be queued or saved") && error.contains("same idempotencyKey"), "{error}");
    // The role moved; the intent, with the summary, stays for the retry.
    assert_eq!(rig.core.workspace.standing_role_of_chat("target").map(|role| role.role), Some(StandingRoleKind::Manager));
    let intent = rig.core.workspace.role_move_intent("manager").expect("the intent stays until the notice is saved");
    assert_eq!(intent.summary.as_deref(), Some("Notice not saved."));

    // A retry with the same key and no summary sends the saved one, once.
    let again = move_role(&rig, json!({"targetChat":"target","idempotencyKey":"move-notice"})).await.expect("the retry finishes");
    assert_eq!(again["replayed"], true);
    assert_eq!(rig.core.workspace.role_move_intent("manager"), None, "the saved notice dropped the intent");
    until("the target gets its notice with the saved summary", || {
        rig.runs.lock().unwrap().iter().any(|prompt| prompt.contains("moved its") && prompt.contains("Notice not saved."))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let notices = rig.runs.lock().unwrap().iter().filter(|prompt| prompt.contains("Notice not saved.")).count();
    assert_eq!(notices, 1, "the notice is delivered once");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_a_restart_stopped_before_its_rotation_is_finished_at_startup() {
    let (rig, _tmp) = host().await;
    chat(&rig, "lead");
    rig.core.workspace
        .create_chat_with_parent("target", Some(SPACE), Some(&rig.core.device_id), None, None, Some("lead".into()))
        .unwrap();
    rig.core.workspace.set_halt_role_move_before_rotation(true);
    let error = move_role(&rig, json!({"targetChat":"target","summary":"Restarted midway.","idempotencyKey":"move-restart"}))
        .await
        .unwrap_err();
    assert!(error.contains("stopped before its rotation"), "{error}");
    // The process stops here: the target is re-parented and assigned and the
    // worker moved, all saved, but the role was never rotated.
    assert_eq!(parent_of(&rig, "target"), None);
    assert_eq!(parent_of(&rig, "worker-1").as_deref(), Some("target"));
    assert_eq!(rig.core.workspace.chat_assigned_work_item("target", SPACE).as_deref(), Some(rig.item.as_str()));
    assert!(rig.core.workspace.standing_role_of_chat("manager").is_some(), "the role did not rotate");
    rig.core.workspace.persist_registry_now().unwrap();
    let (data, item) = (rig.root.join("data"), rig.item.clone());
    rig.core.shutdown().await;
    assert!(!rig.runs.lock().unwrap().iter().any(|prompt| prompt.contains("Restarted midway.")), "no notice before the restart");
    drop(rig);

    let runs: Runs = Arc::default();
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(Scripted { runs: runs.clone() }));
    let core = EngineCore::assemble(&data, Arc::new(registry), HarnessId::ClaudeCode, None).unwrap();
    core.test_disable_quota_gate();
    until("the interrupted move finishes at startup", || core.workspace.standing_role_of_chat("target").is_some()).await;
    let role = core.workspace.standing_role_of_chat("target").unwrap();
    assert_eq!((role.role, role.scope_item_id.as_str()), (StandingRoleKind::Manager, item.as_str()));
    assert_eq!(core.workspace.standing_role_of_chat("manager"), None);
    assert_eq!(core.workspace.superseded_by("manager").as_deref(), Some("target"));
    assert_eq!(core.workspace.chat("worker-1").unwrap().unwrap().parent_chat_id.as_deref(), Some("target"));
    assert_eq!(core.workspace.chat("target").unwrap().unwrap().parent_chat_id, None);
    assert_eq!(core.workspace.chat_assigned_work_item("target", SPACE).as_deref(), Some(item.as_str()));
    until("the target gets its notice with the summary", || {
        runs.lock().unwrap().iter().any(|prompt| prompt.contains("moved its") && prompt.contains("Restarted midway."))
    })
    .await;
    assert_eq!(core.workspace.role_move_intent("manager"), None, "the saved notice dropped the intent");
    core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_a_restart_stopped_after_its_rotation_still_sends_the_summary() {
    let (rig, _tmp) = host().await;
    chat(&rig, "target");
    rig.core.workspace.set_halt_role_move_after_rotation(true);
    let error = move_role(&rig, json!({"targetChat":"target","summary":"Rotated, then died.","idempotencyKey":"move-after"}))
        .await
        .unwrap_err();
    assert!(error.contains("stopped after its rotation"), "{error}");
    // The process stops here: the rotation is saved, the notice is not queued,
    // and the intent with the summary is still on disk.
    assert_eq!(rig.core.workspace.standing_role_of_chat("target").map(|role| role.role), Some(StandingRoleKind::Manager));
    assert_eq!(rig.core.workspace.superseded_by("manager").as_deref(), Some("target"));
    let intent = rig.core.workspace.role_move_intent("manager").expect("the intent outlives the rotation");
    assert_eq!(intent.summary.as_deref(), Some("Rotated, then died."));
    let (data, item) = (rig.root.join("data"), rig.item.clone());
    rig.core.shutdown().await;
    assert!(!rig.runs.lock().unwrap().iter().any(|prompt| prompt.contains("Rotated, then died.")), "no notice before the restart");
    drop(rig);

    let runs: Runs = Arc::default();
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(Scripted { runs: runs.clone() }));
    let core = EngineCore::assemble(&data, Arc::new(registry), HarnessId::ClaudeCode, None).unwrap();
    core.test_disable_quota_gate();
    until("the target gets its notice with the summary after the restart", || {
        runs.lock().unwrap().iter().any(|prompt| prompt.contains("moved its") && prompt.contains("Rotated, then died."))
    })
    .await;
    let role = core.workspace.standing_role_of_chat("target").unwrap();
    assert_eq!((role.role, role.scope_item_id.as_str()), (StandingRoleKind::Manager, item.as_str()));
    assert_eq!(core.workspace.chat("worker-1").unwrap().unwrap().parent_chat_id.as_deref(), Some("target"));
    assert_eq!(core.workspace.role_move_intent("manager"), None, "the saved notice dropped the intent");
    let source = core.workspace.chat("manager").unwrap().unwrap();
    assert!(source.archived && source.is_standing_role_predecessor(), "the move stands; nothing was undone");
    core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_with_another_key_replays_nothing_and_sends_no_second_notice() {
    let (rig, _tmp) = host().await;
    chat(&rig, "target");
    rig.core.workspace.set_fail_registry_save(true);
    move_role(&rig, json!({"targetChat":"target","summary":"First call.","idempotencyKey":"move-first"})).await.unwrap_err();
    rig.core.workspace.set_fail_registry_save(false);
    until("the move notice runs on the target", || {
        rig.runs.lock().unwrap().iter().any(|prompt| prompt.contains("moved its") && prompt.contains("First call."))
    }).await;

    // The source is superseded, so only the call that moved the role may
    // replay it: another key (with another summary) is refused.
    let error = move_role(&rig, json!({"targetChat":"target","summary":"Second call.","idempotencyKey":"move-second"}))
        .await
        .unwrap_err();
    assert!(error.contains("handed off to chat target"), "{error}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let notices = rig.runs.lock().unwrap().iter().filter(|prompt| prompt.contains("moved its")).count();
    assert_eq!(notices, 1, "no second notice: {:?}", rig.runs.lock().unwrap());
    assert!(!rig.runs.lock().unwrap().iter().any(|prompt| prompt.contains("Second call.")));

    // The original key still replays.
    let again = move_role(&rig, json!({"targetChat":"target","summary":"First call.","idempotencyKey":"move-first"}))
        .await
        .expect("the original key replays");
    assert_eq!(again["replayed"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_archived_target_is_refused() {
    let (rig, _tmp) = host().await;
    chat(&rig, "old");
    rig.core.workspace.set_chat_archived("old", true).unwrap();
    let error = move_role(&rig, json!({"targetChat":"old","idempotencyKey":"move-archived"})).await.unwrap_err();
    assert!(error.contains("archived"), "{error}");
    untouched(&rig);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_target_in_another_project_is_refused() {
    let (rig, _tmp) = host().await;
    rig.client.call(methods::WORK_OUTLINE_MUTATE,
        json!({"op":"createWorkItem","spaceId":SPACE,"title":"q","operationId":"item-q"})).await.unwrap();
    let other = derive_id("item-q", roles::ITEM);
    mark_project(&rig.client, &other, "mark-q").await;
    chat(&rig, "elsewhere");
    rig.client.call(methods::WORK_OUTLINE_MUTATE,
        json!({"op":"assignChatToWorkItem","chatId":"elsewhere","workItemId":other,"operationId":"assign-elsewhere"}))
        .await
        .unwrap();
    let error = move_role(&rig, json!({"targetChat":"elsewhere","idempotencyKey":"move-project"})).await.unwrap_err();
    assert!(error.contains("another project"), "{error}");
    untouched(&rig);
    assert_eq!(rig.core.workspace.chat_assigned_work_item("elsewhere", SPACE).as_deref(), Some(other.as_str()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_target_in_another_space_is_refused() {
    let (rig, _tmp) = host().await;
    let repo = rig.root.join("repo-2");
    init_repo(&repo);
    rig.client.call(methods::MUTATE, json!({"op":"createSpace","spaceId":"space-2","deviceId":DEVICE,"path":repo})).await.unwrap();
    rig.core.workspace.create_chat("foreign", Some("space-2"), Some(&rig.core.device_id), None, None).unwrap();
    let error = move_role(&rig, json!({"targetChat":"foreign","idempotencyKey":"move-space"})).await.unwrap_err();
    assert!(error.contains("another Space"), "{error}");
    untouched(&rig);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_target_that_holds_a_role_is_refused() {
    let (rig, _tmp) = host().await;
    rig.client.call(methods::WORK_OUTLINE_MUTATE,
        json!({"op":"createWorkItem","spaceId":SPACE,"title":"lead item","parentWorkItemId":rig.item,"operationId":"item-l"}))
        .await
        .unwrap();
    let lead_item = derive_id("item-l", roles::ITEM);
    chat(&rig, "lead");
    rig.core.workspace.adopt_standing_role(StandingRoleKind::Lead, &lead_item, "lead", &[]).unwrap();
    let error = move_role(&rig, json!({"targetChat":"lead","idempotencyKey":"move-lead"})).await.unwrap_err();
    assert!(error.contains("already holds the"), "{error}");
    untouched(&rig);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chat_without_a_role_cannot_move_one() {
    let (rig, _tmp) = host().await;
    chat(&rig, "target");
    let token = rig.core.sessions.agent_tokens().mint("worker-1", "run-worker", SPACE, &rig.core.device_id);
    let error = rig.client
        .call(mast_proto::agent_tools::TOOL_CALL_METHOD,
            json!({"token": token.token(), "tool": "move_standing_role",
                "arguments": {"targetChat":"target","idempotencyKey":"move-none"}}))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("move_standing_role") || error.contains("holds none"), "{error}");
    untouched(&rig);
    assert_eq!(rig.core.workspace.standing_role_of_chat("target"), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_key_is_required() {
    let (rig, _tmp) = host().await;
    chat(&rig, "target");
    let error = move_role(&rig, json!({"targetChat":"target"})).await.unwrap_err();
    assert!(error.contains("idempotencyKey"), "{error}");
    untouched(&rig);
}
