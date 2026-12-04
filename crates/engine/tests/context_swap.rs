//! Context swap: a worker whose context passes its tier's hard-swap point is
//! checkpointed and continued by one successor, and its source is stopped.
//! Only workers in a Space with a model-fit policy row are touched.

#![allow(clippy::disallowed_methods)] // spawn sites here are tests

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use mast_engine::{EngineCore, HarnessRegistry};
use mast_harness::{Harness, HarnessError, RunControls};
use mast_proto::{
    AgentEvent, ChatConfig, CreateChatForWorkItemParams, CreateChatForWorkItemReply, DoneStatus, HarnessId, Model,
    ReasoningLevel, RunRequest, SandboxLevel, WorkItemPrompt, derive_id, roles,
};
use mast_rpc::{RpcClient, methods};
use serde_json::json;

const DEVICE: &str = "dev-a";
const SPACE: &str = "space-1";
const WORKER_PROMPT: &str = "do the task";

type Prompts = Arc<Mutex<Vec<String>>>;

/// Runs complete at once. The worker's own first prompt reports a context at
/// 65% of a 200k window (past Tier 1's 55% swap point); every other prompt,
/// the successor's included, reports a nearly empty one.
struct Scripted {
    prompts: Prompts,
    /// Runs wait until this is true, so a test can act while a turn is in flight.
    gate: Arc<AtomicBool>,
}

#[async_trait]
impl Harness for Scripted {
    fn id(&self) -> HarnessId {
        HarnessId::ClaudeCode
    }
    fn display_name(&self) -> &str {
        "Scripted"
    }
    fn reasoning_levels(&self) -> &[ReasoningLevel] {
        &[ReasoningLevel::Medium]
    }
    fn deterministic_turn_end(&self) -> bool {
        true
    }
    async fn models(&self) -> Result<Vec<Model>, HarnessError> {
        Ok(Vec::new())
    }
    /// A Manager launch delivers its role as instructions, so this harness takes them.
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
        mast_harness::require_instruction_support(self.id(), &self.instruction_support(), &request)?;
        self.prompts.lock().unwrap().push(request.prompt.clone());
        let tokens = if request.prompt == WORKER_PROMPT { 130_000 } else { 1_000 };
        let gate = self.gate.clone();
        let events: Vec<Result<AgentEvent, HarnessError>> = vec![
            AgentEvent::ContextUsage { tokens: Some(tokens), window: Some(200_000) },
            AgentEvent::TextDelta { text: "ok".into() },
            AgentEvent::Done { status: DoneStatus::Completed, result: None, error: None, session_id: None },
        ]
        .into_iter()
        .map(Ok)
        .collect();
        let held = futures::stream::once(async move {
            while !gate.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            futures::stream::iter(events)
        })
        .flatten();
        Ok(held.boxed())
    }
}

fn git(path: &Path, args: &[&str]) -> String {
    let output = mast_harness::git_command()
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "-c", "commit.gpgsign=false"])
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .current_dir(path)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    assert!(output.status.success(), "git {args:?}");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

struct Rig {
    core: EngineCore,
    client: RpcClient,
    prompts: Prompts,
    gate: Arc<AtomicBool>,
    repo: std::path::PathBuf,
    _tmp: tempfile::TempDir,
}

/// One host with a Space and a work item. `policy` adds the Space's model-fit
/// policy row, which is what makes its workers swappable.
async fn rig(policy: bool) -> Rig {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    let data = root.join("data");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("README"), "README\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "README"]);
    std::fs::write(data.join("device-id"), DEVICE).unwrap();

    let prompts: Prompts = Arc::default();
    let gate = Arc::new(AtomicBool::new(true));
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(Scripted { prompts: prompts.clone(), gate: gate.clone() }));
    let core = EngineCore::assemble(&data, Arc::new(registry), HarnessId::ClaudeCode, None).unwrap();
    core.test_disable_quota_gate();
    let client = mast_rpc::memory_client(core.rpc_service());
    client
        .call(methods::MUTATE, json!({"op":"createSpace","spaceId":SPACE,"deviceId":DEVICE,"path":repo}))
        .await
        .unwrap();
    client
        .call(methods::MUTATE, json!({"op":"createChat","chatId":"manager","spaceId":SPACE,"deviceId":DEVICE}))
        .await
        .unwrap();
    client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({"op":"createWorkItem","spaceId":SPACE,"title":"w","operationId":"item-w"}),
        )
        .await
        .unwrap();
    if policy {
        let row: mast_doc::RegistryRow = serde_json::from_value(json!({
            "kind": mast_doc::KIND_MODEL_FIT_POLICIES,
            "id": SPACE,
            "fields": { "minTier": "small" },
        }))
        .unwrap();
        assert!(core.workspace.apply_registry_rows(1, vec![row]));
    }
    Rig { core, client, prompts, gate, repo, _tmp: tmp }
}

/// Start a worker for the work item; returns its chat id.
async fn worker(rig: &Rig, operation: &str, parent: Option<&str>) -> String {
    worker_as(rig, operation, parent, None).await
}

async fn worker_as(
    rig: &Rig, operation: &str, parent: Option<&str>, standing_role: Option<mast_proto::StandingRoleKind>,
) -> String {
    let request = CreateChatForWorkItemParams {
        work_item_id: derive_id("item-w", roles::ITEM),
        initial_prompt: WorkItemPrompt { text: WORKER_PROMPT.into(), attachments: Vec::new() },
        config: Some(ChatConfig {
            approval_rules: false,
            harness: HarnessId::ClaudeCode,
            model: Some("claude-haiku-5-5".into()),
            reasoning: None,
            model_options: Default::default(),
            sandbox: SandboxLevel::WorkspaceWrite,
            auto_approve: false,
        }),
        execution_override: None,
        worktree_choice: None,
        operation_id: operation.into(),
        parent_chat_id: parent.map(str::to_owned),
        target_device_id: None,
        account_id: None,
        standing_role,
        launch_role: None,
    };
    let reply: CreateChatForWorkItemReply = serde_json::from_value(
        rig.client.call(methods::CREATE_CHAT_FOR_WORK_ITEM, serde_json::to_value(request).unwrap()).await.unwrap(),
    )
    .unwrap();
    reply.chat_id
}

async fn until(what: &str, mut ready: impl FnMut() -> bool) {
    for _ in 0..300 {
        if ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

/// Let anything that is going to happen happen, so "exactly once" is observed.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(2500)).await;
}

fn chat_count(rig: &Rig) -> usize {
    rig.core.workspace.read_chats().unwrap().into_iter().filter(|c| c.id != "manager").count()
}

fn wip_refs(rig: &Rig) -> usize {
    git(&rig.repo, &["for-each-ref", "refs/mast/wip"]).lines().count()
}

fn successor_prompts(rig: &Rig) -> Vec<String> {
    rig.prompts.lock().unwrap().iter().filter(|p| p.contains("context window filled up")).cloned().collect()
}

#[tokio::test]
async fn a_worker_past_its_swap_point_is_checkpointed_and_continued_once_and_stopped() {
    let rig = rig(true).await;
    let chat = worker(&rig, "launch-w", Some("manager")).await;
    let successor = derive_id(&derive_id(&chat, "context-swap-successor"), roles::CHAT);

    until("the successor to be created", || rig.core.workspace.chat(&successor).unwrap().is_some()).await;
    settle().await;

    // Exactly one successor, one checkpoint, the source recorded as handed off.
    assert_eq!(chat_count(&rig), 2, "the worker and its one successor");
    assert_eq!(rig.core.workspace.handed_off_to(&chat).as_deref(), Some(successor.as_str()));
    assert_eq!(wip_refs(&rig), 1);
    // The successor's prompt names the saved ref and says the source is stopped.
    let prompts = successor_prompts(&rig);
    assert_eq!(prompts.len(), 1, "the successor ran once");
    assert!(prompts[0].contains("refs/mast/wip"), "{}", prompts[0]);
    assert!(prompts[0].contains("has been stopped"));
    // The worker's own turn ran once and nothing restarted it.
    let worker_runs = rig.prompts.lock().unwrap().iter().filter(|p| *p == WORKER_PROMPT).count();
    assert_eq!(worker_runs, 1);
    // Credit fallback will not make a third chat from the source.
    assert!(
        rig.core
            .workspace
            .ledger_find_prefix(&format!("work-outline:credit-fallback-succ:{chat}:"))
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn without_a_model_fit_policy_row_nothing_is_swapped() {
    let rig = rig(false).await;
    let _chat = worker(&rig, "launch-w", Some("manager")).await;
    until("the worker's turn", || !rig.prompts.lock().unwrap().is_empty()).await;
    settle().await;
    assert_eq!(chat_count(&rig), 1);
    assert_eq!(wip_refs(&rig), 0);
    assert!(successor_prompts(&rig).is_empty());
}

#[tokio::test]
async fn a_chat_without_a_parent_is_never_swapped() {
    let rig = rig(true).await;
    let _chat = worker(&rig, "launch-w", None).await;
    until("the worker's turn", || !rig.prompts.lock().unwrap().is_empty()).await;
    settle().await;
    assert_eq!(chat_count(&rig), 1);
    assert_eq!(wip_refs(&rig), 0);
}

#[tokio::test]
async fn a_chat_credit_fallback_already_continued_is_not_swapped_again() {
    let rig = rig(true).await;
    let chat = derive_id("launch-w", roles::CHAT);
    // Credit fallback recorded a successor for this chat before its turn.
    rig.core
        .workspace
        .ledger_mark(&format!("work-outline:credit-fallback-succ:{chat}:some-other-chat"))
        .unwrap();
    assert_eq!(worker(&rig, "launch-w", Some("manager")).await, chat);
    until("the worker's turn", || !rig.prompts.lock().unwrap().is_empty()).await;
    settle().await;
    assert_eq!(chat_count(&rig), 1, "no second successor");
    assert_eq!(wip_refs(&rig), 0);
    assert!(successor_prompts(&rig).is_empty());
}

#[tokio::test]
async fn a_chat_handed_off_by_hand_is_not_swapped() {
    let rig = rig(true).await;
    rig.gate.store(false, Ordering::SeqCst);
    let chat = worker(&rig, "launch-w", Some("manager")).await;
    until("the worker's turn to start", || !rig.prompts.lock().unwrap().is_empty()).await;
    rig.client
        .call(
            methods::HAND_OFF_ORCHESTRATOR,
            json!({"chatId": chat, "summary": "Continue by hand", "operationId": "manual-handoff", "archive": false}),
        )
        .await
        .unwrap();
    let by_hand = rig.core.workspace.handed_off_to(&chat).expect("the hand-off was recorded");
    rig.gate.store(true, Ordering::SeqCst);
    settle().await;
    assert_eq!(rig.core.workspace.handed_off_to(&chat).as_deref(), Some(by_hand.as_str()));
    assert_eq!(wip_refs(&rig), 0);
    assert!(successor_prompts(&rig).is_empty(), "no context-swap successor");
}

#[tokio::test]
async fn a_standing_role_chat_is_never_swapped() {
    let rig = rig(true).await;
    // Only a project has a Manager.
    rig.client
        .call(
            methods::WORK_OUTLINE_MUTATE,
            json!({"op":"updateWorkItem","workItemId":derive_id("item-w", roles::ITEM),
                   "changes":{"isProject":true},"operationId":"mark-project"}),
        )
        .await
        .unwrap();
    let _chat = worker_as(&rig, "launch-manager", None, Some(mast_proto::StandingRoleKind::Manager)).await;
    until("the Manager's turn", || !rig.prompts.lock().unwrap().is_empty()).await;
    settle().await;
    assert_eq!(chat_count(&rig), 1);
    assert_eq!(wip_refs(&rig), 0);
    assert!(successor_prompts(&rig).is_empty());
}

// ---- directive enforcement (IS-T2, case C2/C8) ---------------------------------------

const PM_007_RULE: &str = "One job per slot a/b/c, cap 3 total.";
const SLOT_RULE: &str = "Desktop slots a\u{2013}f; heavy cap 2 in a\u{2013}d, 1 in e/f.";

/// PM-007's wording was a rule David approved; the slot rule then replaces it.
/// Returns the labels the ledger allocated, `(old, new)`.
async fn seed_slot_supersession(core: &EngineCore, client: &RpcClient) -> (String, String) {
    let mut ids = Vec::new();
    for (text, op) in [(PM_007_RULE, "pm-007"), (SLOT_RULE, "slot-rule")] {
        let supersedes: Vec<String> = ids.clone();
        let reply = client
            .call(
                methods::PROPOSE_DIRECTIVE,
                json!({ "spaceId": SPACE, "scope": { "scope": "spaceRoot" }, "kind": "decision",
                        "topic": "cargo.slots", "text": text, "supersedes": supersedes, "operationId": op }),
            )
            .await
            .unwrap();
        ids.push(reply["directiveId"].as_str().unwrap().to_owned());
    }
    let views = core.workspace.directive_views(SPACE, chrono::Utc::now().timestamp_millis());
    let label = |id: &str| views.iter().find(|view| view.id == id).unwrap().label.clone();
    (label(&ids[0]), label(&ids[1]))
}

/// The successor must read the slot rule under In force and the old wording
/// only on its Retired line.
fn assert_supersession(prompt: &str, old: &str, new: &str) {
    let in_force = prompt.find("In force:").expect("an In force section");
    let retired = prompt.find("Retired \u{2014} ignore this wording").expect("a Retired section");
    assert!(in_force < retired, "{prompt}");
    assert!(prompt[in_force..retired].contains(&format!("{new} [decision \u{b7} cargo.slots] {SLOT_RULE}")), "{prompt}");
    assert!(prompt[retired..].contains(&format!("{old} \"{PM_007_RULE}\" \u{2192} {new}.")), "{prompt}");
    assert_eq!(prompt.matches("cap 3").count(), 1, "\"cap 3\" only on the Retired line:\n{prompt}");
}

#[tokio::test]
async fn a_swap_successor_gets_the_directive_list() {
    let rig = rig(true).await;
    // The Retired list is what changed since the predecessor started, so the
    // supersession lands while its first turn is held.
    rig.gate.store(false, Ordering::SeqCst);
    let chat = worker(&rig, "launch-w", Some("manager")).await;
    until("the worker's turn to start", || !rig.prompts.lock().unwrap().is_empty()).await;
    let (old, new) = seed_slot_supersession(&rig.core, &rig.client).await;
    rig.gate.store(true, Ordering::SeqCst);
    let successor = derive_id(&derive_id(&chat, "context-swap-successor"), roles::CHAT);
    until("the successor to be created", || rig.core.workspace.chat(&successor).unwrap().is_some()).await;
    settle().await;
    let prompts = successor_prompts(&rig);
    assert_eq!(prompts.len(), 1, "the successor ran once");
    assert_supersession(&prompts[0], &old, &new);
    assert_eq!(prompts[0].matches("<mast_directives").count(), 1, "added once:\n{}", prompts[0]);
    // The hand-off recorded one generation for the successor.
    assert_eq!(rig.core.workspace.directive_set_revisions(SPACE).len(), 1);
}
