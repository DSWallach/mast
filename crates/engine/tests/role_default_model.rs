//! A Claude Code chat started for a work item without a model gets its role's
//! default: the Space's worker default for a child chat, its Manager default
//! for a standing-role launch, its reviewer default (else the worker's) for a
//! launch that names the reviewer role. An explicit model wins, and a replayed
//! launch keeps the model its first run chose. A worker also takes its work
//! item's launch effort, and a replay keeps the effort its first run chose.

#![allow(clippy::disallowed_methods)] // spawn sites here are tests

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use mast_engine::{EngineCore, HarnessRegistry};
use mast_proto::{
    CreateChatForWorkItemParams, CreateChatForWorkItemReply, HarnessId, SandboxLevel,
    WorkItemPrompt, derive_id, roles,
};
use mast_rpc::{RpcClient, methods};
use serde_json::{Value, json};

const DEVICE: &str = "dev-a";
const SPACE: &str = "space-1";

fn init_repo(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    let git = |args: &[&str]| {
        let output = mast_harness::git_command()
            .args([
                "-c", "user.name=Zeron Test", "-c", "user.email=test@zeron.invalid",
                "-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main",
            ])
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
    _tmp: tempfile::TempDir,
    core: EngineCore,
    client: RpcClient,
}

async fn rig() -> Rig {
    let tmp = tempfile::Builder::new().prefix("mast-role-model-").tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init_repo(&repo);
    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("device-id"), DEVICE).unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../harness/tests/fixtures/fake-claude.sh");
    let harnesses = HarnessRegistry::new();
    harnesses.register(Arc::new(mast_harness::ClaudeHarness::new().with_executable(fixture)));
    let core = EngineCore::assemble(&data, Arc::new(harnesses), HarnessId::ClaudeCode, None).unwrap();
    let client = mast_rpc::memory_client(core.rpc_service());
    client
        .call(methods::MUTATE, json!({"op":"createSpace","spaceId":SPACE,"deviceId":DEVICE,"path":repo}))
        .await
        .unwrap();
    // The Manager that starts the workers.
    client
        .call(methods::MUTATE, json!({"op":"createChat","chatId":"manager","spaceId":SPACE,"deviceId":DEVICE}))
        .await
        .unwrap();
    Rig { _tmp: tmp, core, client }
}

async fn set_model(rig: &Rig, key: &str, role: &str, model: Option<&str>) {
    let mut params = json!({"op":"setRoleDefaultModel","spaceId":SPACE,"role":role,"operationId":key});
    if let Some(model) = model {
        params["model"] = json!(model);
    }
    rig.client.call(methods::WORK_OUTLINE_MUTATE, params).await.unwrap();
}

/// Launch a Claude Code chat for a fresh work item and return its stored model.
async fn launch(rig: &Rig, name: &str, parent: Option<&str>, model: Option<&str>) -> String {
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({"op":"createWorkItem","spaceId":SPACE,"title":name,"operationId":format!("item-{name}")}),
        )
        .await
        .unwrap();
    launch_item(rig, name, name, parent, model).await
}

fn launch_params(item: &str, op: &str, parent: Option<&str>, model: Option<&str>) -> CreateChatForWorkItemParams {
    let request = CreateChatForWorkItemParams {
        work_item_id: derive_id(&format!("item-{item}"), roles::ITEM),
        initial_prompt: WorkItemPrompt { text: "go".into(), attachments: Vec::new() },
        config: Some(mast_proto::ChatConfig {
            approval_rules: false,
            harness: HarnessId::ClaudeCode,
            model: model.map(str::to_owned),
            reasoning: None,
            model_options: Default::default(),
            sandbox: SandboxLevel::WorkspaceWrite,
            auto_approve: false,
        }),
        execution_override: None,
        worktree_choice: None,
        operation_id: format!("launch-{op}"),
        parent_chat_id: parent.map(str::to_owned),
        target_device_id: None,
        account_id: None,
        standing_role: None,
        launch_role: None,
    };
    request
}

async fn launch_item(rig: &Rig, item: &str, op: &str, parent: Option<&str>, model: Option<&str>) -> String {
    let request = launch_params(item, op, parent, model);
    let reply: CreateChatForWorkItemReply = serde_json::from_value(
        rig.client
            .call(methods::CREATE_CHAT_FOR_WORK_ITEM, serde_json::to_value(request).unwrap())
            .await
            .unwrap(),
    )
    .unwrap();
    rig.core.workspace.chat(&reply.chat_id).unwrap().unwrap().config.unwrap().model.unwrap()
}

#[tokio::test]
async fn a_worker_without_a_model_starts_on_the_worker_default_and_a_replay_keeps_it() {
    let rig = rig().await;

    // A Space with no setting: workers get the built-in worker default.
    assert_eq!(launch(&rig, "w1", Some("manager"), None).await, "claude-sonnet-5-5");
    // A chat the user starts is not a worker.
    assert_eq!(launch(&rig, "human", None, None).await, "claude-opus-5-5");
    // An explicit model wins.
    assert_eq!(launch(&rig, "explicit", Some("manager"), Some("claude-opus-5-5")).await, "claude-opus-5-5");

    // The setting reaches the next worker only; a replay of the first launch
    // after the change keeps the model it started on.
    set_model(&rig, "set-worker", "worker", Some("claude-haiku-5-5")).await;
    assert_eq!(launch(&rig, "w2", Some("manager"), None).await, "claude-haiku-5-5");
    assert_eq!(launch_item(&rig, "w1", "w1", Some("manager"), None).await, "claude-sonnet-5-5");

    // Clearing it returns to the built-in.
    set_model(&rig, "clear-worker", "worker", None).await;
    assert_eq!(launch(&rig, "w3", Some("manager"), None).await, "claude-sonnet-5-5");

    rig.core.shutdown().await;
}

#[tokio::test]
async fn a_retry_after_a_crash_keeps_the_model_the_first_attempt_chose() {
    let rig = rig().await;
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({"op":"createWorkItem","spaceId":SPACE,"title":"crash","operationId":"item-crash"}),
        )
        .await
        .unwrap();
    let request = launch_params("crash", "crash", Some("manager"), None);
    rig.core.test_inject_work_item_launch_fault(mast_engine::work_outline_launch::LaunchStep::ChatCreated);
    assert!(
        rig.client
            .call(methods::CREATE_CHAT_FOR_WORK_ITEM, serde_json::to_value(&request).unwrap())
            .await
            .is_err()
    );
    // The Space default changes between the attempts.
    set_model(&rig, "set-worker", "worker", Some("claude-haiku-5-5")).await;
    let reply: CreateChatForWorkItemReply = serde_json::from_value(
        rig.client
            .call(methods::CREATE_CHAT_FOR_WORK_ITEM, serde_json::to_value(&request).unwrap())
            .await
            .unwrap(),
    )
    .unwrap();
    let chat = rig.core.workspace.chat(&reply.chat_id).unwrap().unwrap();
    assert_eq!(chat.config.unwrap().model.as_deref(), Some("claude-sonnet-5-5"));
    let handle = rig.core.doc_host.open(&reply.chat_id).unwrap();
    let models: Vec<_> = handle
        .doc()
        .read_commands()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|c| match c.payload {
            mast_doc::SessionCommandPayload::Run { request, .. }
            | mast_doc::SessionCommandPayload::RunWithInstructions { request, .. } => request.model,
            _ => None,
        })
        .collect();
    assert_eq!(models, vec!["claude-sonnet-5-5".to_owned()], "the first turn uses the stored model");
    rig.core.shutdown().await;
}

async fn create_item(rig: &Rig, name: &str) {
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({"op":"createWorkItem","spaceId":SPACE,"title":name,"operationId":format!("item-{name}")}),
        )
        .await
        .unwrap();
}

async fn set_effort(rig: &Rig, name: &str, effort: Option<&str>, key: &str) {
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({
                "op":"updateWorkItem",
                "workItemId": derive_id(&format!("item-{name}"), roles::ITEM),
                "changes": {"launchEffort": effort},
                "operationId": key,
            }),
        )
        .await
        .unwrap();
}

async fn start(rig: &Rig, request: &CreateChatForWorkItemParams) -> mast_proto::ChatConfig {
    let reply: CreateChatForWorkItemReply = serde_json::from_value(
        rig.client
            .call(methods::CREATE_CHAT_FOR_WORK_ITEM, serde_json::to_value(request).unwrap())
            .await
            .unwrap(),
    )
    .unwrap();
    rig.core.workspace.chat(&reply.chat_id).unwrap().unwrap().config.unwrap()
}

fn reviewer(item: &str, op: &str, model: Option<&str>) -> CreateChatForWorkItemParams {
    CreateChatForWorkItemParams {
        launch_role: Some(mast_proto::LaunchRole::Reviewer),
        ..launch_params(item, op, Some("manager"), model)
    }
}

#[tokio::test]
async fn a_reviewer_takes_its_own_default_else_the_workers_and_a_replay_keeps_it() {
    let rig = rig().await;
    for name in ["r1", "r2", "r3", "r4", "w"] {
        create_item(&rig, name).await;
    }

    // An existing Space with no setting: a reviewer launches as it did before,
    // on the built-in worker default.
    assert_eq!(start(&rig, &reviewer("r1", "r1", None)).await.model.as_deref(), Some("claude-sonnet-5-5"));
    // With only a worker default set, the reviewer follows it.
    set_model(&rig, "set-worker", "worker", Some("claude-haiku-5-5")).await;
    assert_eq!(start(&rig, &reviewer("r2", "r2", None)).await.model.as_deref(), Some("claude-haiku-5-5"));

    // Its own default beats the worker's and leaves workers alone.
    set_model(&rig, "set-reviewer", "reviewer", Some("claude-opus-5-5")).await;
    assert_eq!(start(&rig, &reviewer("r3", "r3", None)).await.model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(launch_item(&rig, "w", "w", Some("manager"), None).await, "claude-haiku-5-5");
    // An explicit model wins.
    assert_eq!(
        start(&rig, &reviewer("r4", "r4", Some("claude-sonnet-5-5"))).await.model.as_deref(),
        Some("claude-sonnet-5-5")
    );

    // A replay after the setting changes keeps the model the first launch stored.
    set_model(&rig, "change-reviewer", "reviewer", Some("claude-sonnet-5-5")).await;
    assert_eq!(start(&rig, &reviewer("r3", "r3", None)).await.model.as_deref(), Some("claude-opus-5-5"));
    // Clearing it returns to the worker default.
    set_model(&rig, "clear-reviewer", "reviewer", None).await;
    create_item(&rig, "r5").await;
    assert_eq!(start(&rig, &reviewer("r5", "r5", None)).await.model.as_deref(), Some("claude-haiku-5-5"));

    // A role this build does not know reads as absent: the launch is an
    // ordinary worker's.
    set_model(&rig, "again", "reviewer", Some("claude-opus-5-5")).await;
    create_item(&rig, "future").await;
    let mut wire = serde_json::to_value(launch_params("future", "future", Some("manager"), None)).unwrap();
    wire["launchRole"] = json!("an-unknown-role");
    let reply: CreateChatForWorkItemReply =
        serde_json::from_value(rig.client.call(methods::CREATE_CHAT_FOR_WORK_ITEM, wire).await.unwrap()).unwrap();
    let config = rig.core.workspace.chat(&reply.chat_id).unwrap().unwrap().config.unwrap();
    assert_eq!(config.model.as_deref(), Some("claude-haiku-5-5"));

    rig.core.shutdown().await;
}

#[tokio::test]
async fn a_worker_takes_its_items_effort_and_a_retry_keeps_the_first_attempts() {
    let rig = rig().await;
    for name in ["legacy", "high", "explicit", "human", "crash", "later"] {
        create_item(&rig, name).await;
    }
    let reasoning = |config: &mast_proto::ChatConfig| config.reasoning;

    // An item with no effort launches exactly as before.
    let legacy = start(&rig, &launch_params("legacy", "legacy", Some("manager"), None)).await;
    assert_eq!(reasoning(&legacy), None);

    set_effort(&rig, "high", Some("high"), "effort-high").await;
    let worker = start(&rig, &launch_params("high", "high", Some("manager"), None)).await;
    assert_eq!(reasoning(&worker), Some(mast_proto::ReasoningLevel::High));
    // An explicit effort wins, and a chat the user starts is not a worker.
    set_effort(&rig, "explicit", Some("high"), "effort-explicit").await;
    let mut request = launch_params("explicit", "explicit", Some("manager"), None);
    request.config.as_mut().unwrap().reasoning = Some(mast_proto::ReasoningLevel::Low);
    assert_eq!(reasoning(&start(&rig, &request).await), Some(mast_proto::ReasoningLevel::Low));
    set_effort(&rig, "human", Some("high"), "effort-human").await;
    assert_eq!(reasoning(&start(&rig, &launch_params("human", "human", None, None)).await), None);

    // A launch that crashed after its chat exists, retried after the item's
    // effort changed, keeps the effort the first attempt stored.
    set_effort(&rig, "crash", Some("medium"), "effort-crash").await;
    let request = launch_params("crash", "crash", Some("manager"), None);
    rig.core.test_inject_work_item_launch_fault(mast_engine::work_outline_launch::LaunchStep::ChatCreated);
    assert!(
        rig.client
            .call(methods::CREATE_CHAT_FOR_WORK_ITEM, serde_json::to_value(&request).unwrap())
            .await
            .is_err()
    );
    set_effort(&rig, "crash", Some("max"), "effort-crash-2").await;
    assert_eq!(reasoning(&start(&rig, &request).await), Some(mast_proto::ReasoningLevel::Medium));
    // A different operation on the same item is a new launch and takes the new value.
    let fresh = launch_params("crash", "crash-again", Some("manager"), None);
    assert_eq!(reasoning(&start(&rig, &fresh).await), Some(mast_proto::ReasoningLevel::Max));

    // Clearing the effort returns later launches to the harness default.
    set_effort(&rig, "later", Some("high"), "effort-later").await;
    set_effort(&rig, "later", None, "effort-later-clear").await;
    assert_eq!(reasoning(&start(&rig, &launch_params("later", "later", Some("manager"), None)).await), None);

    rig.core.shutdown().await;
}
