//! Per-role model defaults reach every launch: a Claude Code chat started for
//! a work item without a model, effort or window gets its role's default from
//! the nearest level that sets each field (item, ancestors, project, Space). A
//! Space with nothing configured launches exactly as before, an explicit
//! choice wins, and a retried launch keeps the config its first attempt stored.

#![allow(clippy::disallowed_methods)] // spawn sites here are tests

use std::path::Path;
use std::sync::Arc;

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
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../harness/tests/fixtures/fake-claude.sh");
    rig_with(fixture).await
}

async fn rig_with(executable: std::path::PathBuf) -> Rig {
    let tmp = tempfile::Builder::new().prefix("mast-role-model-").tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init_repo(&repo);
    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("device-id"), DEVICE).unwrap();
    let harnesses = HarnessRegistry::new();
    harnesses.register(Arc::new(mast_harness::ClaudeHarness::new().with_executable(executable)));
    harnesses.register(Arc::new(mast_harness::mock::MockHarness { script: Vec::new() }));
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
    CreateChatForWorkItemParams {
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
    }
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

/// `setRoleModelDefault` on the Space (`item` is `None`) or on a work item.
async fn set_default(rig: &Rig, key: &str, item: Option<&str>, role: &str, fields: Value) {
    let mut params = json!({"op":"setRoleModelDefault","spaceId":SPACE,"role":role,"operationId":key});
    if let Some(item) = item {
        params["workItemId"] = json!(derive_id(&format!("item-{item}"), roles::ITEM));
    }
    for (name, value) in fields.as_object().unwrap() {
        params[name] = value.clone();
    }
    rig.client.call(methods::WORK_OUTLINE_MUTATE, params).await.unwrap();
}

async fn create_child_item(rig: &Rig, name: &str, parent: &str) {
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({
                "op":"createWorkItem","spaceId":SPACE,"title":name,"operationId":format!("item-{name}"),
                "parentWorkItemId": derive_id(&format!("item-{parent}"), roles::ITEM),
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

fn model_value(name: &str) -> Value {
    json!({"value": {"harness": "claude-code", "model": name}})
}

#[tokio::test]
async fn a_space_with_nothing_configured_launches_every_role_exactly_as_before() {
    let rig = rig().await;
    for name in ["w", "r", "w2", "human"] {
        create_item(&rig, name).await;
    }
    let expected = |model: &str, window: Option<&str>| mast_proto::ChatConfig {
        approval_rules: false,
        harness: HarnessId::ClaudeCode,
        model: Some(model.into()),
        reasoning: None,
        model_options: window.map(|w| [("contextWindow".to_owned(), json!(w))].into_iter().collect()).unwrap_or_default(),
        sandbox: SandboxLevel::WorkspaceWrite,
        auto_approve: false,
    };
    // A role launch takes the 200k default window the model's catalog lists,
    // and the offline Claude catalog lists it for the built-in worker model
    // too. A chat the user starts keeps its window.
    assert_eq!(
        start(&rig, &launch_params("w", "w", Some("manager"), None)).await,
        expected("claude-sonnet-5-5", Some("200k"))
    );
    assert_eq!(start(&rig, &reviewer("r", "r", None)).await, expected("claude-sonnet-5-5", Some("200k")));
    assert_eq!(
        start(&rig, &launch_params("w2", "w2", Some("manager"), Some("claude-opus-5-5"))).await,
        expected("claude-opus-5-5", Some("200k"))
    );
    assert_eq!(start(&rig, &launch_params("human", "human", None, None)).await, expected("claude-opus-5-5", None));
    rig.core.shutdown().await;
}

#[tokio::test]
async fn a_reviewer_takes_its_own_default_else_the_workers_and_a_replay_keeps_it() {
    let rig = rig().await;
    for name in ["r1", "r2", "r3", "r4", "r5", "w"] {
        create_item(&rig, name).await;
    }
    set_model(&rig, "set-worker", "worker", Some("claude-haiku-5-5")).await;
    assert_eq!(start(&rig, &reviewer("r2", "r2", None)).await.model.as_deref(), Some("claude-haiku-5-5"));

    set_default(&rig, "set-reviewer", None, "reviewer", json!({"model": model_value("claude-opus-5-5")})).await;
    assert_eq!(start(&rig, &reviewer("r3", "r3", None)).await.model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(launch_item(&rig, "w", "w", Some("manager"), None).await, "claude-haiku-5-5", "workers keep theirs");
    assert_eq!(
        start(&rig, &reviewer("r4", "r4", Some("claude-sonnet-5-5"))).await.model.as_deref(),
        Some("claude-sonnet-5-5"),
        "an explicit model wins"
    );

    set_default(&rig, "change-reviewer", None, "reviewer", json!({"model": model_value("claude-sonnet-5-5")})).await;
    assert_eq!(
        start(&rig, &reviewer("r3", "r3", None)).await.model.as_deref(),
        Some("claude-opus-5-5"),
        "a replay keeps the model the first launch stored"
    );
    set_default(&rig, "clear-reviewer", None, "reviewer", json!({"model": "inherit"})).await;
    assert_eq!(start(&rig, &reviewer("r5", "r5", None)).await.model.as_deref(), Some("claude-haiku-5-5"));

    // A role this build does not know launches as an ordinary worker.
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
async fn an_item_override_reaches_its_descendants_until_a_nearer_one_shadows_it() {
    use mast_proto::ReasoningLevel::{High, Low, Max};
    let rig = rig().await;
    create_item(&rig, "parent").await;
    create_child_item(&rig, "child", "parent").await;
    create_child_item(&rig, "grandchild", "child").await;
    create_child_item(&rig, "legacy", "parent").await;
    let effort = |config: &mast_proto::ChatConfig| config.reasoning;

    // The Space's default is the lowest level.
    set_default(&rig, "space", None, "worker", json!({"effort": {"value": "low"}})).await;
    assert_eq!(effort(&start(&rig, &launch_params("legacy", "l0", Some("manager"), None)).await), Some(Low));
    // The parent's override reaches the grandchild through the child.
    set_default(&rig, "parent", Some("parent"), "worker", json!({"effort": {"value": "high"}})).await;
    assert_eq!(effort(&start(&rig, &launch_params("grandchild", "g1", Some("manager"), None)).await), Some(High));
    // A nearer override shadows it, for that item and below, and leaves the parent's own.
    set_default(&rig, "child", Some("child"), "worker", json!({"effort": {"value": "max"}})).await;
    assert_eq!(effort(&start(&rig, &launch_params("grandchild", "g2", Some("manager"), None)).await), Some(Max));
    assert_eq!(effort(&start(&rig, &launch_params("legacy", "l1", Some("manager"), None)).await), Some(High));
    // Each field resolves on its own: the effort override leaves the model to the Space.
    set_model(&rig, "space-model", "worker", Some("claude-haiku-5-5")).await;
    let config = start(&rig, &launch_params("grandchild", "g3", Some("manager"), None)).await;
    assert_eq!((effort(&config), config.model.as_deref()), (Some(Max), Some("claude-haiku-5-5")));
    // An explicit effort wins, and a chat the user starts is not a worker.
    let mut explicit = launch_params("grandchild", "g4", Some("manager"), None);
    explicit.config.as_mut().unwrap().reasoning = Some(Low);
    assert_eq!(effort(&start(&rig, &explicit).await), Some(Low));
    assert_eq!(effort(&start(&rig, &launch_params("grandchild", "g5", None, None)).await), None);
    rig.core.shutdown().await;
}

#[tokio::test]
async fn an_effort_the_harness_lacks_is_lowered_and_the_launch_says_so() {
    let rig = rig().await;
    create_item(&rig, "w").await;
    set_default(&rig, "ultra", None, "worker", json!({"effort": {"value": "ultra"}})).await;
    let request = launch_params("w", "w", Some("manager"), None);
    let reply: CreateChatForWorkItemReply = serde_json::from_value(
        rig.client.call(methods::CREATE_CHAT_FOR_WORK_ITEM, serde_json::to_value(&request).unwrap()).await.unwrap(),
    )
    .unwrap();
    let config = rig.core.workspace.chat(&reply.chat_id).unwrap().unwrap().config.unwrap();
    assert_eq!(config.reasoning, Some(mast_proto::ReasoningLevel::Max));
    let detail = reply.detail.expect("a launch note");
    assert!(detail.contains("Ultra") && detail.contains("Max"), "{detail}");
    rig.core.shutdown().await;
}

#[tokio::test]
async fn a_retry_after_a_crash_keeps_the_config_even_when_defaults_change() {
    let rig = rig().await;
    create_item(&rig, "crash").await;
    set_default(&rig, "first", None, "worker", json!({"effort": {"value": "medium"}})).await;
    let request = launch_params("crash", "crash", Some("manager"), None);
    rig.core.test_inject_work_item_launch_fault(mast_engine::work_outline_launch::LaunchStep::ChatCreated);
    assert!(
        rig.client
            .call(methods::CREATE_CHAT_FOR_WORK_ITEM, serde_json::to_value(&request).unwrap())
            .await
            .is_err()
    );
    set_default(&rig, "second", None, "worker", json!({"effort": {"value": "max"}})).await;
    assert_eq!(start(&rig, &request).await.reasoning, Some(mast_proto::ReasoningLevel::Medium));
    // A new operation is a new launch and takes the new value.
    let fresh = launch_params("crash", "crash-again", Some("manager"), None);
    assert_eq!(start(&rig, &fresh).await.reasoning, Some(mast_proto::ReasoningLevel::Max));
    rig.core.shutdown().await;
}

#[tokio::test]
async fn a_lost_reply_retried_under_a_new_operation_id_leaves_one_default_and_one_stored_config() {
    let rig = rig().await;
    create_item(&rig, "w").await;
    let fields = json!({"effort": {"value": "high"}, "model": model_value("claude-haiku-5-5")});
    // The reply to the first write is lost; the client retries with a new id.
    set_default(&rig, "write-1", None, "worker", fields.clone()).await;
    set_default(&rig, "write-2", None, "worker", fields.clone()).await;
    // A replay of an id already applied changes nothing, even after another edit.
    set_default(&rig, "write-3", None, "worker", json!({"effort": {"value": "low"}})).await;
    set_default(&rig, "write-1", None, "worker", fields).await;
    let config = start(&rig, &launch_params("w", "w", Some("manager"), None)).await;
    assert_eq!(config.reasoning, Some(mast_proto::ReasoningLevel::Low));
    assert_eq!(config.model.as_deref(), Some("claude-haiku-5-5"));
    // A fresh client over the same profile reads the same settings back.
    let snapshot = rig
        .core
        .workspace
        .work_outline_inputs(SPACE);
    let snapshot = mast_doc::materialize_work_outline(SPACE, &snapshot);
    assert_eq!(snapshot.space_settings.worker_default_model.as_deref(), Some("claude-haiku-5-5"));
    rig.core.shutdown().await;
}

fn write_overlay_model(rig: &Rig, id: &str, largest: &str) {
    let file = rig._tmp.path().join("data").join("models.json");
    std::fs::write(
        file,
        format!(
            r#"{{"format":"mast.models/v1","harnesses":{{"claude-code":{{"models":[
            {{"id":"{id}","label":"Overlay","options":[{{"id":"contextWindow","label":"Context Window",
              "choices":[{{"id":"default","label":"Default (200K)"}},{{"id":"{largest}","label":"{}"}}],"defaultChoice":"default"}}]}}]}}}}}}"#,
            largest.to_uppercase()
        ),
    )
    .unwrap();
}

#[tokio::test]
async fn a_window_above_the_models_largest_launches_at_that_largest() {
    let rig = rig().await;
    create_item(&rig, "w").await;
    write_overlay_model(&rig, "overlay-small", "272k");
    set_default(&rig, "huge", None, "worker", json!({"contextWindow": {"value": 500_000}})).await;
    let config = start(&rig, &launch_params("w", "w", Some("manager"), Some("overlay-small"))).await;
    assert_eq!(config.model_options["contextWindow"], "272k");
    rig.core.shutdown().await;
}

#[tokio::test]
async fn a_window_the_model_does_not_offer_rounds_up_to_the_next_offered_size() {
    let rig = rig().await;
    create_item(&rig, "w").await;
    write_overlay_model(&rig, "overlay-small", "272k");
    set_default(&rig, "narrow", None, "worker", json!({"contextWindow": {"value": 128_000}})).await;
    let config = start(&rig, &launch_params("w", "w", Some("manager"), Some("overlay-small"))).await;
    assert_eq!(config.model_options["contextWindow"], "272k");
    rig.core.shutdown().await;
}

#[tokio::test]
async fn a_catalog_that_cannot_be_read_refuses_a_launch_that_needs_its_window() {
    let rig = rig_with(std::path::PathBuf::from("/nonexistent/claude")).await;
    create_item(&rig, "w").await;
    let request = launch_params("w", "w", Some("manager"), None);
    let refused = rig
        .client
        .call(methods::CREATE_CHAT_FOR_WORK_ITEM, serde_json::to_value(&request).unwrap())
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("context window cannot be checked"), "{refused}");
    rig.core.shutdown().await;
}

/// A harness with no window mechanism never has its catalog read, so an
/// unreadable Claude catalog neither refuses nor delays its launch.
#[tokio::test]
async fn a_launch_on_a_harness_without_a_window_ignores_an_unreadable_catalog() {
    let rig = rig_with(std::path::PathBuf::from("/nonexistent/claude")).await;
    create_item(&rig, "w").await;
    let mut request = launch_params("w", "w", Some("manager"), None);
    request.config.as_mut().unwrap().harness = HarnessId::Mock;
    let started = std::time::Instant::now();
    let reply: CreateChatForWorkItemReply = serde_json::from_value(
        rig.client.call(methods::CREATE_CHAT_FOR_WORK_ITEM, serde_json::to_value(&request).unwrap()).await.unwrap(),
    )
    .unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(10), "the launch did not wait on a catalog");
    let config = rig.core.workspace.chat(&reply.chat_id).unwrap().unwrap().config.unwrap();
    assert_eq!(config.harness, HarnessId::Mock);
    assert!(!config.model_options.contains_key("contextWindow"));
    rig.core.shutdown().await;
}

/// The model editor and the launch read one catalog: a window only the
/// `models.json` overlay lists is the window a launch applies.
#[tokio::test]
async fn a_window_listed_only_by_the_models_file_is_the_window_a_launch_applies() {
    let rig = rig().await;
    create_item(&rig, "w").await;
    write_overlay_model(&rig, "overlay-wide", "272k");
    set_default(&rig, "wide", None, "worker", json!({"contextWindow": {"value": 272_000}})).await;
    let config = start(&rig, &launch_params("w", "w", Some("manager"), Some("overlay-wide"))).await;
    assert_eq!(config.model_options["contextWindow"], "272k");
    rig.core.shutdown().await;
}

fn item_id(name: &str) -> String {
    derive_id(&format!("item-{name}"), roles::ITEM)
}

/// A Lead on an item inside a project, holding an agent token, as in the
/// field: project, the Lead's item, and a ticket under it.
async fn lead_in_project(rig: &Rig) -> (mast_engine::agent_tools::AgentTokenLease, String) {
    create_item(rig, "proj").await;
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({"op":"updateWorkItem","workItemId":item_id("proj"),"changes":{"isProject":true},"operationId":"proj-mark"}),
        )
        .await
        .unwrap();
    create_child_item(rig, "lead-item", "proj").await;
    create_child_item(rig, "ticket", "lead-item").await;
    rig.client
        .call(methods::MUTATE, json!({"op":"createChat","chatId":"lead","spaceId":SPACE,"deviceId":DEVICE}))
        .await
        .unwrap();
    // The Lead itself runs on Opus with its own effort and window: none of it
    // is the project's worker default.
    let lead_config = mast_proto::ChatConfig {
        approval_rules: false,
        harness: HarnessId::ClaudeCode,
        model: Some("claude-opus-5-5".into()),
        reasoning: Some(mast_proto::ReasoningLevel::Medium),
        model_options: [("contextWindow".to_owned(), json!("200k"))].into_iter().collect(),
        sandbox: SandboxLevel::WorkspaceWrite,
        auto_approve: false,
    };
    rig.core.workspace.set_chat_config("lead", &lead_config).unwrap();
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({"op":"assignChatToWorkItem","chatId":"lead","workItemId":item_id("lead-item"),"operationId":"lead-assign"}),
        )
        .await
        .unwrap();
    rig.core
        .workspace
        .adopt_standing_role(mast_proto::StandingRoleKind::Lead, &item_id("lead-item"), "lead", &[])
        .unwrap();
    let lease = rig.core.sessions.agent_tokens().mint("lead", "run-1", SPACE, &rig.core.device_id);
    let token = lease.token().to_owned();
    (lease, token)
}

/// The project's Manager (on Opus, as in the field), holding an agent token.
/// Needs [`lead_in_project`] first.
async fn manager_on_project(rig: &Rig) -> (mast_engine::agent_tools::AgentTokenLease, String) {
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({"op":"assignChatToWorkItem","chatId":"manager","workItemId":item_id("proj"),"operationId":"manager-assign"}),
        )
        .await
        .unwrap();
    let manager_config = mast_proto::ChatConfig { model: Some("claude-opus-5-5".into()), ..rig.core.workspace.chat_config("lead").unwrap() };
    rig.core.workspace.set_chat_config("manager", &manager_config).unwrap();
    rig.core.workspace.adopt_standing_role(mast_proto::StandingRoleKind::Manager, &item_id("proj"), "manager", &[]).unwrap();
    let lease = rig.core.sessions.agent_tokens().mint("manager", "run-1", SPACE, &rig.core.device_id);
    let token = lease.token().to_owned();
    (lease, token)
}

/// What the MCP `create_chat` sends for a Lead's worker launch: it always
/// fills a config with the local default harness, and with the local default
/// model when the caller named a window (which it checks against that model).
fn mcp_launch(key: &str, model: Option<&str>, window: Option<&str>, reasoning: Option<&str>) -> Value {
    let filled_model = match (model, window) {
        (Some(model), _) => Some(model),
        (None, Some(_)) => Some("claude-opus-5-5"),
        (None, None) => None,
    };
    let options = window.map(|w| json!({"contextWindow": w})).unwrap_or_else(|| json!({}));
    json!({
        "idempotencyKey": key, "workItemId": item_id("ticket"), "prompt": "go",
        "config": {"harness": "claude-code", "model": filled_model, "reasoning": reasoning,
                   "modelOptions": options, "sandbox": "workspace-write", "autoApprove": false},
        "harnessOmitted": true, "modelOmitted": model.is_none(), "separate": true,
    })
}

async fn lead_launch(rig: &Rig, token: &str, args: Value) -> mast_proto::ChatConfig {
    let reply = rig
        .client
        .call(mast_proto::agent_tools::TOOL_CALL_METHOD, json!({"token": token, "tool": "chat_launch_child_for_item", "arguments": args}))
        .await
        .unwrap();
    let chat = reply["chatId"].as_str().unwrap();
    rig.core.workspace.chat_config(chat).unwrap()
}

fn window_of(config: &mast_proto::ChatConfig) -> Option<&str> {
    config.model_options.get("contextWindow").and_then(Value::as_str)
}

/// D-107: a worker a Lead starts with no model, effort or window takes the
/// project's worker-role defaults, whether or not the Lead named a window.
#[tokio::test]
async fn a_lead_started_worker_takes_the_projects_worker_model_effort_and_window() {
    use mast_proto::ReasoningLevel::{Low, Medium};
    let rig = rig().await;
    let (_lease, token) = lead_in_project(&rig).await;

    // Nothing configured: the built-in worker launch.
    let config = lead_launch(&rig, &token, mcp_launch("bare", None, None, None)).await;
    assert_eq!((config.model.as_deref(), config.reasoning, window_of(&config)), (Some("claude-sonnet-5-5"), None, Some("200k")));

    set_default(
        &rig, "proj-worker", Some("proj"), "worker",
        json!({"model": model_value("claude-haiku-5-5"), "effort": {"value": "medium"}, "contextWindow": {"value": 500_000}}),
    )
    .await;
    // No model, effort or window.
    let config = lead_launch(&rig, &token, mcp_launch("t1", None, None, None)).await;
    assert_eq!(
        (config.harness, config.model.as_deref(), config.reasoning, window_of(&config)),
        (HarnessId::ClaudeCode, Some("claude-haiku-5-5"), Some(Medium), Some("500k"))
    );
    // Only a window: the model the MCP server checked it against is not a choice.
    let config = lead_launch(&rig, &token, mcp_launch("t7", None, Some("200k"), None)).await;
    assert_eq!(
        (config.model.as_deref(), config.reasoning, window_of(&config)),
        (Some("claude-haiku-5-5"), Some(Medium), Some("200k"))
    );
    // Explicit values win.
    let config = lead_launch(&rig, &token, mcp_launch("explicit", Some("claude-opus-5-5"), Some("200k"), Some("low"))).await;
    assert_eq!(
        (config.model.as_deref(), config.reasoning, window_of(&config)),
        (Some("claude-opus-5-5"), Some(Low), Some("200k"))
    );
    rig.core.shutdown().await;
}

/// The project's worker default on another harness than the one the MCP
/// server filled in moves the launch to that harness, as for a Manager.
#[tokio::test]
async fn a_lead_started_worker_runs_on_the_harness_of_the_projects_worker_default() {
    let rig = rig().await;
    let (_lease, token) = lead_in_project(&rig).await;
    set_default(
        &rig, "proj-worker", Some("proj"), "worker",
        json!({"model": {"value": {"harness": "mock", "model": "model-worker"}}}),
    )
    .await;
    let config = lead_launch(&rig, &token, mcp_launch("cross", None, None, None)).await;
    assert_eq!((config.harness, config.model.as_deref()), (HarnessId::Mock, Some("model-worker")));
    assert_eq!(config.reasoning, None, "nothing sets an effort");
    // A caller that names the harness keeps it.
    let mut named = mcp_launch("named", None, None, None);
    named["harnessOmitted"] = json!(false);
    let config = lead_launch(&rig, &token, named).await;
    assert_eq!(config.harness, HarnessId::ClaudeCode);
    rig.core.shutdown().await;
}

/// The same launch from the project's Manager: model, effort and window all
/// come from the project's worker defaults, with or without a window named.
#[tokio::test]
async fn a_manager_started_worker_takes_the_projects_worker_model_effort_and_window() {
    use mast_proto::ReasoningLevel::Medium;
    let rig = rig().await;
    // The project and its items; the Lead stays idle here.
    let (_lead_lease, _) = lead_in_project(&rig).await;
    let (_lease, token) = manager_on_project(&rig).await;

    // Nothing configured: the built-in worker launch.
    let config = lead_launch(&rig, &token, mcp_launch("m-bare", None, None, None)).await;
    assert_eq!((config.model.as_deref(), config.reasoning, window_of(&config)), (Some("claude-sonnet-5-5"), None, Some("200k")));

    set_default(
        &rig, "proj-worker", Some("proj"), "worker",
        json!({"model": model_value("claude-haiku-5-5"), "effort": {"value": "medium"}, "contextWindow": {"value": 500_000}}),
    )
    .await;
    let config = lead_launch(&rig, &token, mcp_launch("m-t1", None, None, None)).await;
    assert_eq!(
        (config.harness, config.model.as_deref(), config.reasoning, window_of(&config)),
        (HarnessId::ClaudeCode, Some("claude-haiku-5-5"), Some(Medium), Some("500k"))
    );
    let config = lead_launch(&rig, &token, mcp_launch("m-t7", None, Some("200k"), None)).await;
    assert_eq!(
        (config.model.as_deref(), config.reasoning, window_of(&config)),
        (Some("claude-haiku-5-5"), Some(Medium), Some("200k"))
    );
    // The Space's worker effort reaches it when the project leaves effort to inherit.
    set_default(&rig, "proj-effort-inherit", Some("proj"), "worker", json!({"effort": "inherit"})).await;
    set_default(&rig, "space-effort", None, "worker", json!({"effort": {"value": "high"}})).await;
    let config = lead_launch(&rig, &token, mcp_launch("m-space", None, None, None)).await;
    assert_eq!(config.reasoning, Some(mast_proto::ReasoningLevel::High));
    rig.core.shutdown().await;
}

/// D-107 with the defaults only at the Space: a worker the Manager or a Lead
/// starts with no model, effort or window takes the Space's worker model,
/// effort and window. A stored `Auto` on the project or an item is not a
/// choice yet, so the launch keeps walking up to the Space.
#[tokio::test]
async fn a_space_worker_default_reaches_manager_and_lead_started_workers_through_auto() {
    use mast_proto::ReasoningLevel::High;
    let rig = rig().await;
    let (_lead_lease, lead) = lead_in_project(&rig).await;
    let (_manager_lease, manager) = manager_on_project(&rig).await;
    set_default(
        &rig, "space-worker", None, "worker",
        json!({"model": model_value("claude-haiku-5-5"), "effort": {"value": "high"}, "contextWindow": {"value": 500_000}}),
    )
    .await;
    // The save reads back as the Space's worker model, effort and window.
    let saved = mast_doc::materialize_work_outline(SPACE, &rig.core.workspace.work_outline_inputs(SPACE)).space_settings;
    assert_eq!(saved.worker_default_model.as_deref(), Some("claude-haiku-5-5"));
    assert_eq!(saved.worker_context_window, Some(500_000));
    assert_eq!(
        saved.role_model_defaults.get(mast_proto::LaunchRole::Worker).map(|s| s.effort.clone()),
        Some(mast_proto::FieldSetting::Value(High))
    );
    let space = (HarnessId::ClaudeCode, Some("claude-haiku-5-5"), Some(High), Some("500k"));
    let shape = |c: &mast_proto::ChatConfig| (c.harness, c.model.clone(), c.reasoning, window_of(c).map(str::to_owned));
    let expect = (space.0, space.1.map(str::to_owned), space.2, space.3.map(str::to_owned));

    for (who, token) in [("manager", &manager), ("lead", &lead)] {
        let config = lead_launch(&rig, token, mcp_launch(&format!("{who}-space"), None, None, None)).await;
        assert_eq!(shape(&config), expect, "{who}: Space defaults, nothing on the project or item");
    }

    // Auto on the project (every field) and on the Lead's item (model and
    // effort) falls through to the Space.
    set_default(
        &rig, "proj-auto", Some("proj"), "worker",
        json!({"model": "auto", "effort": "auto", "contextWindow": "auto"}),
    )
    .await;
    set_default(&rig, "item-auto", Some("lead-item"), "worker", json!({"model": "auto", "effort": "auto"})).await;
    for (who, token) in [("manager", &manager), ("lead", &lead)] {
        let config = lead_launch(&rig, token, mcp_launch(&format!("{who}-auto"), None, None, None)).await;
        assert_eq!(shape(&config), expect, "{who}: Auto above the ticket takes the Space value");
        let config = lead_launch(&rig, token, mcp_launch(&format!("{who}-auto-window"), None, Some("200k"), None)).await;
        assert_eq!(
            (config.model.as_deref(), config.reasoning, window_of(&config)),
            (Some("claude-haiku-5-5"), Some(High), Some("200k")),
            "{who}: a named window still takes the Space model and effort"
        );
    }
    rig.core.shutdown().await;
}

/// A Lead, verifier or reviewer child launches on its own role's defaults,
/// never on the Worker's, whoever starts it. The project sets all four roles
/// apart, so any mix-up shows. A Lead cannot start a sub-Lead (only the
/// project's Manager starts Leads), so the Lead case runs from the Manager.
#[tokio::test]
async fn a_lead_verifier_and_reviewer_child_take_their_own_role_defaults() {
    use mast_proto::ReasoningLevel::{High, Low, Max, Medium};
    let rig = rig().await;
    let (_lead_lease, lead) = lead_in_project(&rig).await;
    let (_manager_lease, manager) = manager_on_project(&rig).await;
    create_child_item(&rig, "second-lead", "proj").await;
    for (key, role, model, effort, window) in [
        ("p-worker", "worker", "claude-haiku-5-5", "medium", 500_000),
        ("p-reviewer", "reviewer", "claude-haiku-5-5", "low", 500_000),
        ("p-lead", "lead", "claude-opus-5-5", "high", 200_000),
        ("p-verifier", "verifier", "claude-sonnet-5-5", "max", 200_000),
    ] {
        set_default(
            &rig, key, Some("proj"), role,
            json!({"model": model_value(model), "effort": {"value": effort}, "contextWindow": {"value": window}}),
        )
        .await;
    }
    let shape = |c: &mast_proto::ChatConfig| (c.harness, c.model.clone(), c.reasoning, window_of(c).map(str::to_owned));
    let expect = |model: &str, effort, window: &str| (HarnessId::ClaudeCode, Some(model.to_owned()), Some(effort), Some(window.to_owned()));
    let worker = expect("claude-haiku-5-5", Medium, "500k");
    let reviewer = expect("claude-haiku-5-5", Low, "500k");
    let verifier = expect("claude-sonnet-5-5", Max, "200k");

    // The Manager starts a Lead: the Lead default, not the Worker's.
    let mut second = mcp_launch("m-lead", None, None, None);
    second["workItemId"] = json!(item_id("second-lead"));
    second["standingRole"] = json!("lead");
    assert_eq!(shape(&lead_launch(&rig, &manager, second).await), expect("claude-opus-5-5", High, "200k"), "a Manager-started Lead");

    for (who, token) in [("manager", &manager), ("lead", &lead)] {
        let child = |key: &str, role: Option<&str>| {
            let mut args = mcp_launch(&format!("{who}-{key}"), None, None, None);
            if let Some(role) = role {
                args["launchRole"] = json!(role);
            }
            args
        };
        assert_eq!(shape(&lead_launch(&rig, token, child("verifier", Some("verifier"))).await), verifier, "{who}: a verifier");
        assert_eq!(shape(&lead_launch(&rig, token, child("reviewer", Some("reviewer"))).await), reviewer, "{who}: a reviewer");
        assert_eq!(shape(&lead_launch(&rig, token, child("worker", None)).await), worker, "{who}: a worker");
    }

    // A Lead asking for a sub-Lead is refused before any default applies.
    let mut sub_lead = mcp_launch("lead-sub-lead", None, None, None);
    sub_lead["standingRole"] = json!("lead");
    let refused = rig
        .client
        .call(mast_proto::agent_tools::TOOL_CALL_METHOD, json!({"token": lead, "tool": "chat_launch_child_for_item", "arguments": sub_lead}))
        .await
        .unwrap_err();
    assert!(format!("{refused:?}").contains("must be started by the project's Manager"), "{refused:?}");
    rig.core.shutdown().await;
}
