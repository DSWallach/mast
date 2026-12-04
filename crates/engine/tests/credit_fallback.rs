//! Credit fallback: a worker that hits a usage or credits limit keeps going.
//! A per-model Claude limit steps the chat down one model and re-runs the same
//! turn; an account-wide limit hands the work to a successor on another
//! harness; Cursor's transient `rate_limit` does nothing. Each is exactly once
//! across a lost reply, a manual Retry and a restart.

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
    AgentEvent, ChatConfig, CreateChatForWorkItemParams, CreateChatForWorkItemReply, DoneStatus, HarnessId,
    Model, ReasoningLevel, RunRequest, SandboxLevel, WorkItemPrompt, derive_id, roles,
};
use mast_rpc::{RpcClient, methods};
use serde_json::json;

const DEVICE: &str = "dev-a";
const SPACE: &str = "space-1";
const OPUS: &str = "claude-opus-5-5";
const SONNET: &str = "claude-sonnet-5-5";
const HAIKU: &str = "claude-haiku-5-5";

type Runs = Arc<Mutex<Vec<(HarnessId, Option<String>, String)>>>;

/// Which limit (if any) a run hits: decided from the harness and model.
type Limits = Arc<dyn Fn(HarnessId, Option<&str>) -> Option<&'static str> + Send + Sync>;

/// A harness that records every run and fails it with a scripted limit.
struct Scripted {
    id: HarnessId,
    runs: Runs,
    limits: Limits,
    /// Runs wait until this is true, so a test can act while a turn is held.
    gate: Arc<AtomicBool>,
}

#[async_trait]
impl Harness for Scripted {
    fn id(&self) -> HarnessId { self.id }
    fn display_name(&self) -> &str { "Scripted" }
    fn reasoning_levels(&self) -> &[ReasoningLevel] { &[ReasoningLevel::Medium] }
    fn deterministic_turn_end(&self) -> bool { true }
    async fn models(&self) -> Result<Vec<Model>, HarnessError> { Ok(Vec::new()) }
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
        mast_harness::require_instruction_support(self.id, &self.instruction_support(), &request)?;
        self.runs.lock().unwrap().push((self.id, request.model.clone(), request.prompt.clone()));
        while !self.gate.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut events = Vec::new();
        let limit = (self.limits)(self.id, request.model.as_deref());
        if let Some(code) = limit {
            events.push(AgentEvent::Error { message: format!("limit {code}"), code: Some(code.into()), resets_at: None });
        } else {
            events.push(AgentEvent::TextDelta { text: "ok".into() });
        }
        events.push(AgentEvent::Done {
            status: if limit.is_some() { DoneStatus::Errored } else { DoneStatus::Completed },
            result: None,
            error: None,
            session_id: None,
        });
        Ok(futures::stream::iter(events.into_iter().map(Ok)).boxed())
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
    gate: Arc<AtomicBool>,
}

/// One host over `root`'s data directory (call again for a restart).
async fn host(root: &Path, harnesses: &[HarnessId], limits: Limits, first_boot: bool) -> Rig {
    let repo = root.join("repo");
    let data = root.join("data");
    let runs: Runs = Arc::default();
    let gate = Arc::new(AtomicBool::new(true));
    let registry = HarnessRegistry::new();
    for id in harnesses {
        registry.register(Arc::new(Scripted { id: *id, runs: runs.clone(), limits: limits.clone(), gate: gate.clone() }));
    }
    if first_boot {
        init_repo(&repo);
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("device-id"), DEVICE).unwrap();
    }
    let core = EngineCore::assemble(&data, Arc::new(registry), HarnessId::ClaudeCode, None).unwrap();
    core.test_disable_quota_gate();
    let client = mast_rpc::memory_client(core.rpc_service());
    if first_boot {
        client.call(methods::MUTATE, json!({"op":"createSpace","spaceId":SPACE,"deviceId":DEVICE,"path":repo})).await.unwrap();
        client.call(methods::MUTATE, json!({"op":"createChat","chatId":"manager","spaceId":SPACE,"deviceId":DEVICE})).await.unwrap();
        client.call(methods::WORK_OUTLINE_MUTATE,
            json!({"op":"createWorkItem","spaceId":SPACE,"title":"w","operationId":"item-w"})).await.unwrap();
    }
    Rig { core, client, runs, gate }
}

fn limits(rule: impl Fn(HarnessId, Option<&str>) -> Option<&'static str> + Send + Sync + 'static) -> Limits {
    Arc::new(rule)
}

/// Start a worker for the work item on `harness` / `model`; returns its chat id.
async fn worker(rig: &Rig, harness: HarnessId, model: &str) -> String {
    let request = CreateChatForWorkItemParams {
        work_item_id: derive_id("item-w", roles::ITEM),
        initial_prompt: WorkItemPrompt { text: "do the task".into(), attachments: Vec::new() },
        config: Some(ChatConfig {
            approval_rules: false,
            harness,
            model: Some(model.into()),
            reasoning: None,
            model_options: Default::default(),
            sandbox: SandboxLevel::WorkspaceWrite,
            auto_approve: false,
        }),
        execution_override: None,
        worktree_choice: None,
        operation_id: "launch-w".into(),
        parent_chat_id: Some("manager".into()),
        target_device_id: None,
        account_id: None,
        standing_role: None,
        launch_role: None,
    };
    let reply: CreateChatForWorkItemReply = serde_json::from_value(
        rig.client.call(methods::CREATE_CHAT_FOR_WORK_ITEM, serde_json::to_value(request).unwrap()).await.unwrap(),
    ).unwrap();
    reply.chat_id
}

async fn until(what: &str, mut ready: impl FnMut() -> bool) {
    for _ in 0..300 {
        if ready() { return; }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

/// Let anything that is going to happen happen, so "exactly once" is observed.
async fn settle() { tokio::time::sleep(Duration::from_millis(2500)).await; }

fn worker_runs(rig: &Rig) -> Vec<Option<String>> {
    rig.runs.lock().unwrap().iter()
        .filter(|(_, _, prompt)| !prompt.contains("Credit fallback:") && !prompt.contains("Worker updates"))
        .map(|(_, model, _)| model.clone())
        .collect()
}

/// How many error entries of `chat` had a line sent to the Manager.
fn reports(rig: &Rig, chat: &str) -> usize {
    let entries = rig.core.doc_host.open(chat).unwrap().doc().read_entries().unwrap();
    entries.iter()
        .filter(|entry| entry.parts.iter().any(|part| matches!(part, mast_doc::MessagePart::Error { .. })))
        .filter(|entry| rig.core.workspace.ledger_holds(
            &format!("work-outline:credit-fallback:{chat}:{}:reported", entry.id)))
        .count()
}

fn stored_model(rig: &Rig, chat: &str) -> Option<String> {
    rig.core.workspace.chat(chat).unwrap().unwrap().config.unwrap().model
}

fn ledger_entry(rig: &Rig, chat: &str) -> Option<String> {
    rig.core.workspace.ledger_find_prefix(&format!("work-outline:credit-fallback:{chat}:")).unwrap()
}

fn entry_of(key: &str) -> String {
    key.split("credit-fallback:").nth(1).unwrap().split(':').nth(1).unwrap().to_owned()
}

fn hold(rig: &Rig, event: &'static str) {
    rig.core.sessions.agent_tokens().manager_status()
        .set_test_hook(Some(Arc::new(move |name, _| name == event)));
}

fn release(rig: &Rig) {
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(None);
}

fn children_of_manager(rig: &Rig) -> Vec<String> {
    rig.core.workspace.read_chats().unwrap().into_iter()
        .filter(|chat| chat.parent_chat_id.as_deref() == Some("manager"))
        .map(|chat| chat.id)
        .collect()
}

#[tokio::test]
async fn a_per_model_limit_steps_down_in_place_and_reruns_the_same_turn_once() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let rig = host(&root, &[HarnessId::ClaudeCode], limits(|_, model| {
        matches!(model, Some(m) if m.contains("opus") || m.contains("sonnet")).then_some("usage_weekly_model")
    }), true).await;
    let chat = worker(&rig, HarnessId::ClaudeCode, OPUS).await;

    // Opus fails, Sonnet fails too, Haiku completes: one step per limit.
    until("the turn to finish on Haiku", || worker_runs(&rig).len() >= 3 && stored_model(&rig, &chat).as_deref() == Some(HAIKU)).await;
    settle().await;
    assert_eq!(worker_runs(&rig), vec![Some(OPUS.into()), Some(SONNET.into()), Some(HAIKU.into())]);
    assert_eq!(reports(&rig, &chat), 2, "one line per switch");
    // The user's message is not duplicated by the re-runs.
    let entries = rig.core.doc_host.open(&chat).unwrap().doc().read_entries().unwrap();
    assert_eq!(entries.iter().filter(|e| e.role == mast_doc::MessageRole::User).count(), 1);
}

#[tokio::test]
async fn a_manual_retry_before_the_requeue_does_not_switch_twice() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let rig = host(&root, &[HarnessId::ClaudeCode], limits(|_, model| {
        model.is_some_and(|m| m.contains("opus")).then_some("usage_weekly_model")
    }), true).await;
    hold(&rig, "credit_fallback_requeue");
    let chat = worker(&rig, HarnessId::ClaudeCode, OPUS).await;
    until("the model switch", || stored_model(&rig, &chat).as_deref() == Some(SONNET)).await;
    let entry = entry_of(&ledger_entry(&rig, &chat).unwrap());

    // The user clicks Retry before the automatic requeue ran: it uses the new model.
    assert!(rig.core.sessions.retry_errored_turn(&chat, &entry).await.unwrap());
    until("the manual retry", || worker_runs(&rig).len() >= 2).await;
    release(&rig);
    settle().await;

    assert_eq!(worker_runs(&rig), vec![Some(OPUS.into()), Some(SONNET.into())], "no duplicate turn");
    assert_eq!(stored_model(&rig, &chat).as_deref(), Some(SONNET), "no second step down");
    // A retry removes the error entry from the transcript; the record keeps it.
    assert!(rig.core.workspace.ledger_holds(&format!("work-outline:credit-fallback:{chat}:{entry}:reported")));
}

#[tokio::test]
async fn a_restart_between_the_switch_and_the_requeue_requeues_exactly_once() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let rule = || limits(|_, model| model.is_some_and(|m| m.contains("opus")).then_some("usage_weekly_model"));
    let first = host(&root, &[HarnessId::ClaudeCode], rule(), true).await;
    hold(&first, "credit_fallback_requeue");
    let chat = worker(&first, HarnessId::ClaudeCode, OPUS).await;
    until("the model switch", || stored_model(&first, &chat).as_deref() == Some(SONNET)).await;
    settle().await;
    assert_eq!(worker_runs(&first), vec![Some(OPUS.into())], "held before the requeue");
    first.core.shutdown().await;
    drop(first);

    let second = host(&root, &[HarnessId::ClaudeCode], rule(), false).await;
    until("the requeue after the restart", || !worker_runs(&second).is_empty()).await;
    settle().await;
    assert_eq!(worker_runs(&second), vec![Some(SONNET.into())]);
    assert_eq!(stored_model(&second, &chat).as_deref(), Some(SONNET));
    assert_eq!(reports(&second, &chat), 1);
}

#[tokio::test]
async fn a_codex_credits_error_yields_one_sonnet_successor_through_a_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let rule = || limits(|harness, _| (harness == HarnessId::Codex).then_some("usage_limit"));
    let all = [HarnessId::ClaudeCode, HarnessId::Codex];
    let first = host(&root, &all, rule(), true).await;
    hold(&first, "credit_fallback_successor");
    let stalled = worker(&first, HarnessId::Codex, "gpt-5").await;
    until("the decision", || ledger_entry(&first, &stalled).is_some()).await;
    settle().await;
    assert_eq!(children_of_manager(&first), vec![stalled.clone()], "held before the successor exists");
    first.core.shutdown().await;
    drop(first);

    let second = host(&root, &all, rule(), false).await;
    until("the successor", || children_of_manager(&second).len() == 2).await;
    settle().await;
    let successor = children_of_manager(&second).into_iter().find(|id| *id != stalled).unwrap();
    let config = second.core.workspace.chat_config(&successor).unwrap();
    assert_eq!((config.harness, config.model.as_deref()), (HarnessId::ClaudeCode, Some(SONNET)));
    // It runs the recovery prompt that names the stalled chat.
    let prompts: Vec<String> = second.runs.lock().unwrap().iter().map(|(_, _, p)| p.clone()).collect();
    assert_eq!(prompts.iter().filter(|p| p.contains(&format!("Chat {stalled} was working"))).count(), 1);
    // The stalled chat is kept, not archived.
    assert!(!second.core.workspace.chat(&stalled).unwrap().unwrap().archived);
    // A credit-limit hand-off is not terminal: no marker on the stalled chat, and the
    // successor is not held for it (it ran the recovery prompt above).
    assert!(second.core.workspace.superseded_by(&stalled).is_none());
    assert!(second.core.workspace.hand_off_awaiting_stop(&successor).is_none());
    assert_eq!(reports(&second, &stalled), 1);

    // A manual Retry of the stalled chat does not start a second successor.
    let entry = entry_of(&ledger_entry(&second, &stalled).unwrap());
    let _ = second.core.sessions.retry_errored_turn(&stalled, &entry).await;
    settle().await;
    assert_eq!(children_of_manager(&second).len(), 2);
}

#[tokio::test]
async fn a_successor_is_told_where_the_stalled_worktree_was_saved() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let all = [HarnessId::ClaudeCode, HarnessId::Codex];
    let rig = host(&root, &all, limits(|harness, _| (harness == HarnessId::Codex).then_some("usage_limit")), true).await;
    std::fs::write(root.join("repo/unsaved.txt"), "unsaved\n").unwrap();
    let stalled = worker(&rig, HarnessId::Codex, "gpt-5").await;
    until("the successor's run", || rig.runs.lock().unwrap().iter()
        .any(|(_, _, prompt)| prompt.contains(&format!("Chat {stalled} was working")))).await;
    settle().await;

    let saved = mast_engine::task_checkpoint::list(&root.join("repo")).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].meta.item_id, derive_id("item-w", roles::ITEM));
    assert_eq!((saved[0].meta.chat_id.as_str(), saved[0].meta.reason.as_str()), (stalled.as_str(), "usage_limit"));
    let repo = root.join("repo").display().to_string();
    let told = format!("checkout at {repo} was saved when it stopped, uncommitted and untracked files included, as commit {} ",
        saved[0].commit);
    assert!(rig.runs.lock().unwrap().iter().any(|(_, _, prompt)| prompt.contains(&told)));
    assert!(record_holds(&rig, &stalled, &format!("checkpoint:{}:{repo}", saved[0].commit)));
}

#[tokio::test]
async fn a_checkout_too_big_to_save_still_gets_a_successor() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let all = [HarnessId::ClaudeCode, HarnessId::Codex];
    let rig = host(&root, &all, limits(|harness, _| (harness == HarnessId::Codex).then_some("usage_limit")), true).await;
    let bulk = root.join("repo/bulk");
    std::fs::create_dir_all(&bulk).unwrap();
    let cap = mast_engine::task_checkpoint::Limits::default().max_untracked_files;
    for index in 0..=cap {
        std::fs::write(bulk.join(index.to_string()), "").unwrap();
    }
    let stalled = worker(&rig, HarnessId::Codex, "gpt-5").await;
    until("the successor's run", || rig.runs.lock().unwrap().iter()
        .any(|(_, _, prompt)| prompt.contains(&format!("Chat {stalled} was working")))).await;
    settle().await;

    assert!(record_holds(&rig, &stalled, "checkpoint:none"));
    assert_eq!(mast_engine::task_checkpoint::list(&root.join("repo")).unwrap(), Vec::new());
    assert!(rig.runs.lock().unwrap().iter().all(|(_, _, prompt)| !prompt.contains("refs/mast/wip")));
}

/// No quota source is wired, so the account decision is recorded by hand and the
/// running host applies it, as it would replay its own.
#[tokio::test]
async fn an_account_switch_pins_the_successor_to_that_account_through_a_retry() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let all = [HarnessId::ClaudeCode];
    let rule = || limits(|_, model| model.is_some_and(|m| m.contains("opus")).then_some("usage_weekly"));
    let first = host(&root, &all, rule(), true).await;
    let chosen = first.core.managed_accounts.create(HarnessId::ClaudeCode, "Chosen").unwrap().id;
    let default = first.core.managed_accounts.create(HarnessId::ClaudeCode, "Project default").unwrap().id;
    first.core.managed_accounts.set_project_account(SPACE, HarnessId::ClaudeCode, Some(&default)).unwrap();
    hold(&first, "credit_fallback_decide");
    let stalled = worker(&first, HarnessId::ClaudeCode, OPUS).await;
    until("the errored run", || first.core.sessions.errored_limit_for_test(&stalled).is_some()).await;
    settle().await;
    let entry = first.core.sessions.errored_limit_for_test(&stalled).unwrap().0;
    let base = format!("work-outline:credit-fallback:{stalled}:{entry}");
    assert!(first.core.workspace.ledger_mark(&format!("{base}:decided:switch:claude-code:{chosen}")).unwrap());
    first.core.shutdown().await;
    drop(first);

    // Held after the pin, before the launch: every attempt pins again.
    let second = host(&root, &all, rule(), false).await;
    hold(&second, "credit_fallback_successor");
    let successor = derive_id(&derive_id(&format!("{stalled}:{entry}"), "credit-fallback-successor"), roles::CHAT);
    let pin = |rig: &Rig| rig.core.managed_accounts.chat_pin(&successor, HarnessId::ClaudeCode);
    until("the pin", || pin(&second).is_some()).await;
    settle().await;
    assert_eq!(pin(&second).as_deref(), Some(chosen.as_str()));
    assert_eq!(children_of_manager(&second), vec![stalled.clone()], "held before the launch");

    release(&second);
    until("the successor's run", || second.runs.lock().unwrap().iter()
        .any(|(_, _, prompt)| prompt.contains(&format!("Chat {stalled} was working")))).await;
    settle().await;
    assert_eq!(children_of_manager(&second).len(), 2, "one successor");
    assert!(children_of_manager(&second).contains(&successor));
    assert_eq!(pin(&second).as_deref(), Some(chosen.as_str()), "not the project's default account");

    let chats = second.core.workspace.read_chats().unwrap();
    second.core.orchestrator_wakes.ingest_chats(&chats).await;
    second.client.call(methods::REPORT_TO_PARENT, json!({
        "chatId": successor,
        "text": "Successor finished.",
        "completion": { "testedSha": "abcdef1", "evidence": "Tests passed." }
    })).await.unwrap();

    let org = std::env::var("MAST_ORG_ID").unwrap_or_else(|_| "dev-org".into());
    let user = std::env::var("MAST_USER_ID").unwrap_or_else(|_| "dev-user".into());
    let profile = mast_engine::EngineProfile::development(&root.join("data"), &org, &user);
    let db = rusqlite::Connection::open(profile.store_root().join("model-fit.sqlite3")).unwrap();
    let (stored_successor, attribution): (String, String) = db.query_row(
        "SELECT successor_chat_id, attribution FROM model_fit_runs WHERE chat_id=?1",
        [&stalled],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!(stored_successor, successor);
    assert_eq!(attribution, "excluded");
    let linked: (String, String) = db.query_row(
        "SELECT source.chat_id, target.tested_sha FROM model_fit_runs target
         JOIN model_fit_runs source ON source.record_id=target.predecessor_record_id
         WHERE target.chat_id=?1",
        [&successor],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!(linked, (stalled, "abcdef1".into()));
    assert_eq!(db.query_row("SELECT COUNT(*) FROM model_outcomes", [], |row| row.get::<_, u32>(0)).unwrap(), 0);
}

fn record_holds(rig: &Rig, chat: &str, step: &str) -> bool {
    ledger_entry(rig, chat).is_some_and(|key| rig.core.workspace.ledger_holds(
        &format!("work-outline:credit-fallback:{chat}:{}:{step}", entry_of(&key))))
}

/// How many wake events (held or delivered) for the Manager chat mention
/// `needle`: a worker's report to its parent lands there.
fn manager_mentions(rig: &Rig, needle: &str) -> usize {
    rig.core.orchestrator_wakes.status("manager").recent.iter()
        .filter(|event| format!("{event:?}").contains(needle))
        .count()
}

#[tokio::test]
async fn a_successor_started_after_the_give_up_still_reports() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let rule = || limits(|harness, _| (harness == HarnessId::Codex).then_some("usage_limit"));
    let all = [HarnessId::ClaudeCode, HarnessId::Codex];
    let first = host(&root, &all, rule(), true).await;
    // The successor cannot start, and Mast gives up after a couple of attempts.
    first.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(|name, _| {
        matches!(name, "credit_fallback_successor" | "credit_fallback_attempts")
    })));
    let stalled = worker(&first, HarnessId::Codex, "gpt-5").await;
    until("the give-up line", || record_holds(&first, &stalled, "gave-up-reported")).await;
    settle().await;
    assert_eq!(children_of_manager(&first), vec![stalled.clone()], "no successor yet");
    assert!(!record_holds(&first, &stalled, "reported"), "the give-up line is not the successor's");
    until("the give-up line to reach the Manager", || manager_mentions(&first, "could not switch it automatically") > 0).await;
    assert_eq!(manager_mentions(&first, "could not switch it automatically"), 1);
    first.core.shutdown().await;
    drop(first);

    // The next start finishes the recorded decision, and its own line goes out.
    let second = host(&root, &all, rule(), false).await;
    until("the successor", || children_of_manager(&second).len() == 2).await;
    until("the successor's line", || record_holds(&second, &stalled, "reported")).await;
    settle().await;
    assert_eq!(children_of_manager(&second).len(), 2, "one successor");
    until("the successor's line to reach the Manager", || manager_mentions(&second, "continued as chat") > 0).await;
    assert_eq!(manager_mentions(&second, "continued as chat"), 1);
    assert_eq!(manager_mentions(&second, "could not switch it automatically"), 0, "the give-up line is not sent again");
    assert!(record_holds(&second, &stalled, "gave-up-reported"));
}

#[tokio::test]
async fn a_give_up_after_a_reported_switch_does_not_contradict_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let rig = host(&root, &[HarnessId::ClaudeCode], limits(|_, model| {
        model.is_some_and(|m| m.contains("opus")).then_some("usage_weekly_model")
    }), true).await;
    // The switch is made and reported; the re-run keeps failing until Mast gives up.
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(|name, _| {
        matches!(name, "credit_fallback_requeue" | "credit_fallback_attempts")
    })));
    let chat = worker(&rig, HarnessId::ClaudeCode, OPUS).await;
    until("the switch and its line", || {
        stored_model(&rig, &chat).as_deref() == Some(SONNET) && record_holds(&rig, &chat, "reported")
    }).await;
    settle().await;
    settle().await;
    assert!(!record_holds(&rig, &chat, "gave-up-reported"), "the Manager already heard of this record");
    assert_eq!(manager_mentions(&rig, "could not switch it automatically"), 0);
    // Mast did give up: letting the re-run go now does not bring the chat back
    // before the next start.
    release(&rig);
    settle().await;
    assert_eq!(worker_runs(&rig), vec![Some(OPUS.into())], "given up, so not re-run until the next start");
}

#[tokio::test]
async fn a_claude_5h_limit_on_sonnet_goes_to_another_harness_or_reports_when_none_is_left() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let rule = || limits(|harness, _| (harness == HarnessId::ClaudeCode).then_some("usage_5h"));
    let rig = host(&root, &[HarnessId::ClaudeCode, HarnessId::Codex], rule(), true).await;
    let stalled = worker(&rig, HarnessId::ClaudeCode, SONNET).await;
    until("the successor", || children_of_manager(&rig).len() == 2).await;
    settle().await;
    let successor = children_of_manager(&rig).into_iter().find(|id| *id != stalled).unwrap();
    assert_eq!(rig.core.workspace.chat_config(&successor).unwrap().harness, HarnessId::Codex);
    assert_eq!(stored_model(&rig, &stalled).as_deref(), Some(SONNET), "an account limit never switches in place");
    assert_eq!(reports(&rig, &stalled), 1);

    let alone_dir = tempfile::tempdir().unwrap();
    let alone_root = std::fs::canonicalize(alone_dir.path()).unwrap();
    let alone = host(&alone_root, &[HarnessId::ClaudeCode], rule(), true).await;
    let stalled = worker(&alone, HarnessId::ClaudeCode, SONNET).await;
    until("the report", || reports(&alone, &stalled) == 1).await;
    settle().await;
    assert_eq!(children_of_manager(&alone), vec![stalled.clone()], "no harness left: report only");
    assert_eq!(reports(&alone, &stalled), 1);
}

#[tokio::test]
async fn a_cursor_rate_limit_is_left_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let rig = host(&root, &[HarnessId::ClaudeCode, HarnessId::Cursor],
        limits(|harness, _| (harness == HarnessId::Cursor).then_some("rate_limit")), true).await;
    let chat = worker(&rig, HarnessId::Cursor, "auto").await;
    until("the run", || !worker_runs(&rig).is_empty()).await;
    settle().await;
    assert_eq!(worker_runs(&rig).len(), 1);
    assert_eq!(children_of_manager(&rig), vec![chat.clone()]);
    assert_eq!(stored_model(&rig, &chat).as_deref(), Some("auto"));
    assert_eq!(reports(&rig, &chat), 0);
}

#[tokio::test]
async fn a_chat_that_was_already_errored_before_the_upgrade_is_not_acted_on() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let all = [HarnessId::ClaudeCode, HarnessId::Codex];
    let rule = || limits(|harness, _| (harness == HarnessId::Codex).then_some("usage_limit"));
    // The first host never decides, as before the feature existed.
    let first = host(&root, &all, rule(), true).await;
    hold(&first, "credit_fallback_decide");
    let stalled = worker(&first, HarnessId::Codex, "gpt-5").await;
    until("the errored run", || !worker_runs(&first).is_empty()).await;
    settle().await;
    first.core.shutdown().await;
    drop(first);

    let second = host(&root, &all, rule(), false).await;
    settle().await;
    assert_eq!(children_of_manager(&second), vec![stalled.clone()]);
    assert!(ledger_entry(&second, &stalled).is_none());
    assert_eq!(reports(&second, &stalled), 0);
}

#[tokio::test]
async fn a_model_the_user_picks_after_the_switch_is_kept_for_the_requeue() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let rig = host(&root, &[HarnessId::ClaudeCode], limits(|_, model| {
        model.is_some_and(|m| m.contains("opus")).then_some("usage_weekly_model")
    }), true).await;
    hold(&rig, "credit_fallback_requeue");
    let chat = worker(&rig, HarnessId::ClaudeCode, OPUS).await;
    until("the model switch", || stored_model(&rig, &chat).as_deref() == Some(SONNET)).await;
    let mut config = rig.core.workspace.chat_config(&chat).unwrap();
    config.model = Some(HAIKU.into());
    rig.core.workspace.set_chat_config(&chat, &config).unwrap();
    release(&rig);
    until("the requeue", || worker_runs(&rig).len() >= 2).await;
    settle().await;
    assert_eq!(worker_runs(&rig), vec![Some(OPUS.into()), Some(HAIKU.into())]);
    assert_eq!(stored_model(&rig, &chat).as_deref(), Some(HAIKU));
}

#[tokio::test]
async fn a_new_error_after_a_hand_retry_is_acted_on_even_for_a_chat_errored_at_startup() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let all = [HarnessId::ClaudeCode, HarnessId::Codex];
    let rule = || limits(|harness, _| (harness == HarnessId::Codex).then_some("usage_limit"));
    let first = host(&root, &all, rule(), true).await;
    hold(&first, "credit_fallback_decide");
    let stalled = worker(&first, HarnessId::Codex, "gpt-5").await;
    until("the errored run", || !worker_runs(&first).is_empty()).await;
    settle().await;
    first.core.shutdown().await;
    drop(first);

    let second = host(&root, &all, rule(), false).await;
    settle().await;
    assert_eq!(children_of_manager(&second), vec![stalled.clone()], "the pre-upgrade error is left alone");
    // The user retries by hand and it fails again: that is a new error.
    let (entry, _) = second.core.sessions.errored_limit_for_test(&stalled).unwrap();
    assert!(second.core.sessions.retry_errored_turn(&stalled, &entry).await.unwrap());
    until("the successor", || children_of_manager(&second).len() == 2).await;
}

// ── A project Manager follows its role's fallback chain ──────────────────

/// The ledger base of `chat`'s first credit-fallback record.
fn record_base(rig: &Rig, chat: &str) -> Option<String> {
    let key = ledger_entry(rig, chat)?;
    Some(format!("work-outline:credit-fallback:{chat}:{}", entry_of(&key)))
}

fn project_item() -> String { derive_id("item-w", roles::ITEM) }

/// Start the project's Manager (the chat that holds the role) on `harness` / `model`.
async fn manager_on(rig: &Rig, harness: HarnessId, model: &str) -> String {
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({
        "op": "updateWorkItem", "workItemId": project_item(),
        "changes": { "isProject": true }, "operationId": "mark-project",
    })).await.unwrap();
    let request = CreateChatForWorkItemParams {
        work_item_id: project_item(),
        initial_prompt: WorkItemPrompt { text: "manage the project".into(), attachments: Vec::new() },
        config: Some(ChatConfig {
            approval_rules: false, harness, model: Some(model.into()), reasoning: None,
            model_options: Default::default(), sandbox: SandboxLevel::WorkspaceWrite, auto_approve: false,
        }),
        execution_override: None,
        worktree_choice: None,
        operation_id: "launch-manager".into(),
        parent_chat_id: None,
        target_device_id: None,
        account_id: None,
        standing_role: Some(mast_proto::StandingRoleKind::Manager),
        launch_role: None,
    };
    let reply: CreateChatForWorkItemReply = serde_json::from_value(
        rig.client.call(methods::CREATE_CHAT_FOR_WORK_ITEM, serde_json::to_value(request).unwrap()).await.unwrap(),
    ).unwrap();
    reply.chat_id
}

async fn set_chain(rig: &Rig, chain: serde_json::Value, op: &str) {
    // Only a project has a Manager (the same operation id as `manager_on` uses, so it applies once).
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({
        "op": "updateWorkItem", "workItemId": project_item(),
        "changes": { "isProject": true }, "operationId": "mark-project",
    })).await.unwrap();
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({
        "op": "setManagerFallbackChain", "workItemId": project_item(),
        "fallbackChain": chain, "operationId": op,
    })).await.unwrap();
}

fn role_chat(rig: &Rig) -> Option<String> {
    rig.core.workspace.standing_role_chat(mast_proto::StandingRoleKind::Manager, &project_item())
}

fn chat_harness(rig: &Rig, chat: &str) -> HarnessId {
    rig.core.workspace.chat_config(chat).unwrap().harness
}

fn notices(rig: &Rig, chat: &str) -> usize {
    rig.core.doc_host.open(chat).unwrap().doc().read_entries().unwrap().iter()
        .filter(|entry| entry.role == mast_doc::MessageRole::System)
        .filter(|entry| entry.parts.iter().any(|part| matches!(part,
            mast_doc::MessagePart::Text { text, .. } if text.contains("Credit fallback:"))))
        .count()
}

/// Every chat that has held, or been handed, the Manager role.
fn role_chain(rig: &Rig) -> Vec<String> {
    rig.core.workspace.standing_roles().into_iter()
        .find(|role| role.scope_item_id == project_item() && role.role == mast_proto::StandingRoleKind::Manager)
        .map(|role| role.chain).unwrap_or_default()
}

#[tokio::test]
async fn a_manager_out_of_credits_hands_its_role_to_the_first_usable_chain_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let all = [HarnessId::ClaudeCode, HarnessId::Codex];
    let rig = host(&root, &all, limits(|harness, _| (harness == HarnessId::ClaudeCode).then_some("usage_weekly")), true).await;
    // The first entry's harness is not registered here, so it is skipped.
    set_chain(&rig, json!([{ "harness": "cursor" }, { "harness": "codex" }]), "chain-1").await;
    let manager = manager_on(&rig, HarnessId::ClaudeCode, OPUS).await;

    until("the role to move", || role_chat(&rig).is_some_and(|chat| chat != manager)).await;
    let successor = role_chat(&rig).unwrap();
    assert_eq!(chat_harness(&rig, &successor), HarnessId::Codex);
    assert!(rig.core.workspace.chat(&manager).unwrap().unwrap().archived, "the stalled Manager is archived");
    settle().await;
    assert_eq!(role_chain(&rig), vec![manager.clone(), successor], "exactly one successor");
    assert_eq!(notices(&rig, &manager), 1, "one notice in the stalled Manager's chat");
}

#[tokio::test]
async fn a_manager_give_up_after_a_reported_switch_raises_no_required_action() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let rig = host(&root, &[HarnessId::ClaudeCode], limits(|_, model| {
        model.is_some_and(|m| m.contains("opus")).then_some("usage_weekly_model")
    }), true).await;
    set_chain(&rig, json!([{ "harness": "claude-code", "model": OPUS }, { "harness": "claude-code", "model": SONNET }]), "chain-1").await;
    // The switch is made and reported; the re-run keeps failing until Mast gives up.
    rig.core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(|name, _| {
        matches!(name, "credit_fallback_requeue" | "credit_fallback_attempts")
    })));
    let manager = manager_on(&rig, HarnessId::ClaudeCode, OPUS).await;
    until("the switch and its notice", || {
        stored_model(&rig, &manager).as_deref() == Some(SONNET) && notices(&rig, &manager) == 1
    }).await;
    settle().await;
    settle().await;
    assert_eq!(role_chat(&rig).as_deref(), Some(manager.as_str()), "switched in place");
    let base = record_base(&rig, &manager).unwrap();
    assert!(!rig.core.workspace.ledger_holds(&format!("{base}:escalated")), "nothing left to switch to is not true");
    assert!(!rig.core.workspace.ledger_holds(&format!("{base}:gave-up-reported")));
    assert_eq!(notices(&rig, &manager), 1);
}

#[tokio::test]
async fn a_manager_with_an_empty_chain_stays_errored_and_nothing_is_recorded() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let all = [HarnessId::ClaudeCode, HarnessId::Codex];
    let rig = host(&root, &all, limits(|harness, _| (harness == HarnessId::ClaudeCode).then_some("usage_weekly")), true).await;
    let manager = manager_on(&rig, HarnessId::ClaudeCode, OPUS).await;
    until("the errored run", || rig.runs.lock().unwrap().iter().any(|(h, _, _)| *h == HarnessId::ClaudeCode)).await;
    settle().await;
    assert_eq!(role_chat(&rig).as_deref(), Some(manager.as_str()));
    assert!(ledger_entry(&rig, &manager).is_none(), "no ledger write");
    assert_eq!(notices(&rig, &manager), 0, "no notice");
    assert_eq!(stored_model(&rig, &manager).as_deref(), Some(OPUS), "no step-down");
    assert!(rig.core.sessions.errored_limit_for_test(&manager).is_some(), "still errored");
}

#[tokio::test]
async fn a_chain_with_nothing_usable_left_says_so_once_and_leaves_the_manager() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let rig = host(&root, &[HarnessId::ClaudeCode], limits(|_, _| Some("usage_weekly")), true).await;
    set_chain(&rig, json!([{ "harness": "codex" }, { "harness": "mock" }]), "chain-1").await;
    let manager = manager_on(&rig, HarnessId::ClaudeCode, OPUS).await;
    until("the notice", || notices(&rig, &manager) == 1).await;
    settle().await;
    assert_eq!(notices(&rig, &manager), 1);
    assert_eq!(role_chat(&rig).as_deref(), Some(manager.as_str()));
    let base = record_base(&rig, &manager).unwrap();
    assert!(rig.core.workspace.ledger_holds(&format!("{base}:escalated")), "one Required Action raised for the project");
}

#[tokio::test]
async fn a_manager_hand_off_survives_a_restart_between_the_decision_and_the_launch() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let all = [HarnessId::ClaudeCode, HarnessId::Codex];
    let rule = || limits(|harness, _| (harness == HarnessId::ClaudeCode).then_some("usage_weekly"));
    let first = host(&root, &all, rule(), true).await;
    set_chain(&first, json!([{ "harness": "codex" }]), "chain-1").await;
    hold(&first, "automatic_handoff_attempt");
    let manager = manager_on(&first, HarnessId::ClaudeCode, OPUS).await;
    until("the intent to be saved", || record_base(&first, &manager)
        .is_some_and(|base| first.core.workspace.ledger_holds(&format!("{base}:created")))).await;
    first.core.shutdown().await;
    drop(first);

    let second = host(&root, &all, rule(), false).await;
    until("the role to move", || role_chat(&second).is_some_and(|chat| chat != manager)).await;
    settle().await;
    assert_eq!(role_chain(&second).len(), 2, "one successor, never a second decision");
    assert_eq!(chat_harness(&second, &role_chat(&second).unwrap()), HarnessId::Codex);
}

#[tokio::test]
async fn the_assistants_chain_is_ignored_and_the_assistant_stays_errored() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let all = [HarnessId::ClaudeCode, HarnessId::Codex];
    let rig = host(&root, &all, limits(|harness, _| (harness == HarnessId::ClaudeCode).then_some("usage_weekly")), true).await;
    // A parentless chat on the work item that holds the Assistant role with a usable chain.
    let request = CreateChatForWorkItemParams {
        work_item_id: project_item(),
        initial_prompt: WorkItemPrompt { text: "assist".into(), attachments: Vec::new() },
        config: Some(ChatConfig {
            approval_rules: false, harness: HarnessId::ClaudeCode, model: Some(OPUS.into()), reasoning: None,
            model_options: Default::default(), sandbox: SandboxLevel::WorkspaceWrite, auto_approve: false,
        }),
        execution_override: None,
        worktree_choice: None,
        operation_id: "launch-assistant".into(),
        parent_chat_id: None,
        target_device_id: None,
        account_id: None,
        standing_role: None,
        launch_role: None,
    };
    let reply: CreateChatForWorkItemReply = serde_json::from_value(
        rig.client.call(methods::CREATE_CHAT_FOR_WORK_ITEM, serde_json::to_value(request).unwrap()).await.unwrap(),
    ).unwrap();
    let assistant = reply.chat_id;
    rig.core.workspace.adopt_standing_role(
        mast_proto::StandingRoleKind::Assistant, &project_item(), &assistant,
        &[mast_proto::StandingRoleModel { harness: "codex".into(), model: None }],
    ).unwrap();
    until("the errored run", || rig.runs.lock().unwrap().iter().any(|(h, _, _)| *h == HarnessId::ClaudeCode)).await;
    settle().await;
    assert!(ledger_entry(&rig, &assistant).is_none(), "no ledger write");
    assert_eq!(notices(&rig, &assistant), 0);
    assert!(rig.core.sessions.errored_limit_for_test(&assistant).is_some(), "the Assistant still errors");
    assert_eq!(rig.core.workspace.standing_role_chat(mast_proto::StandingRoleKind::Assistant, &project_item()).as_deref(), Some(assistant.as_str()));
    assert!(rig.runs.lock().unwrap().iter().all(|(h, _, _)| *h != HarnessId::Codex), "nothing started on the chain entry");
}

#[tokio::test]
async fn a_manager_hosted_on_another_device_is_seen_as_errored_and_left_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let all = [HarnessId::ClaudeCode, HarnessId::Codex];
    let rule = || limits(|harness, _| (harness == HarnessId::ClaudeCode).then_some("usage_weekly"));
    let first = host(&root, &all, rule(), true).await;
    set_chain(&first, json!([{ "harness": "codex" }]), "chain-1").await;
    hold(&first, "credit_fallback_decide");
    let manager = manager_on(&first, HarnessId::ClaudeCode, OPUS).await;
    until("the errored run", || first.core.sessions.errored_limit_for_test(&manager).is_some()).await;
    first.core.shutdown().await;
    drop(first);

    // The same data under another device id: the Manager is now someone else's chat.
    std::fs::write(root.join("data").join("device-id"), "dev-b").unwrap();
    let second = host(&root, &all, rule(), false).await;
    assert!(second.core.sessions.errored_limit_for_test(&manager).is_some(), "the copy sees the error");
    settle().await;
    assert_eq!(role_chat(&second).as_deref(), Some(manager.as_str()));
    assert!(ledger_entry(&second, &manager).is_none(), "the other device decides, not this one");
    assert_eq!(notices(&second, &manager), 0);
    assert!(second.runs.lock().unwrap().iter().all(|(h, _, _)| *h != HarnessId::Codex));
}

#[tokio::test]
async fn a_parked_hand_off_that_cannot_finish_tells_the_user_once() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let all = [HarnessId::ClaudeCode, HarnessId::Codex];
    let rig = host(&root, &all, limits(|harness, _| (harness == HarnessId::ClaudeCode).then_some("usage_weekly")), true).await;
    set_chain(&rig, json!([{ "harness": "codex" }]), "chain-1").await;
    hold(&rig, "automatic_handoff_attempt");
    let manager = manager_on(&rig, HarnessId::ClaudeCode, OPUS).await;
    until("the intent to be saved", || record_base(&rig, &manager)
        .is_some_and(|base| rig.core.workspace.ledger_holds(&format!("{base}:created")))).await;
    // Someone else already used the successor's operation id for a different launch, so
    // the automatic hand-off conflicts and parks while the Manager still holds the role.
    let entry = entry_of(&ledger_entry(&rig, &manager).unwrap());
    let operation = derive_id(&format!("{manager}:{entry}"), "credit-fallback-manager");
    let squatter = CreateChatForWorkItemParams {
        work_item_id: project_item(),
        initial_prompt: WorkItemPrompt { text: "something else".into(), attachments: Vec::new() },
        config: Some(ChatConfig {
            approval_rules: false, harness: HarnessId::Codex, model: None, reasoning: None,
            model_options: Default::default(), sandbox: SandboxLevel::WorkspaceWrite, auto_approve: false,
        }),
        execution_override: None,
        worktree_choice: None,
        operation_id: operation,
        parent_chat_id: None,
        target_device_id: None,
        account_id: None,
        standing_role: None,
        launch_role: None,
    };
    rig.client.call(methods::CREATE_CHAT_FOR_WORK_ITEM, serde_json::to_value(squatter).unwrap()).await.unwrap();
    release(&rig);

    let base = record_base(&rig, &manager).unwrap();
    until("the user to be told", || rig.core.workspace.ledger_holds(&format!("{base}:stuck"))).await;
    settle().await;
    let told = rig.core.doc_host.open(&manager).unwrap().doc().read_entries().unwrap().iter()
        .filter(|entry| entry.parts.iter().any(|part| matches!(part,
            mast_doc::MessagePart::Text { text, .. } if text.contains("could not start the next Manager"))))
        .count();
    assert_eq!(told, 1, "one notice");
    assert_eq!(role_chat(&rig).as_deref(), Some(manager.as_str()), "the Manager keeps the role");
}

#[tokio::test]
async fn a_message_queued_after_the_intent_was_saved_reaches_the_successor_once() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let all = [HarnessId::ClaudeCode, HarnessId::Codex];
    let rig = host(&root, &all, limits(|harness, _| (harness == HarnessId::ClaudeCode).then_some("usage_weekly")), true).await;
    set_chain(&rig, json!([{ "harness": "codex" }]), "chain-1").await;
    // The launch waits, so the intent is saved while the role has not moved.
    hold(&rig, "automatic_handoff_attempt");
    let manager = manager_on(&rig, HarnessId::ClaudeCode, OPUS).await;
    until("the intent to be saved", || record_base(&rig, &manager)
        .is_some_and(|base| rig.core.workspace.ledger_holds(&format!("{base}:created")))).await;
    rig.client.call(methods::QUEUE_MESSAGE, json!({
        "chatId": manager, "messageId": "late-user-message", "text": "Late user question",
        "attachments": [], "holdForTurnEnd": true,
    })).await.unwrap();
    release(&rig);

    until("the role to move", || role_chat(&rig).is_some_and(|chat| chat != manager)).await;
    until("the carried message to run on the successor", || rig.runs.lock().unwrap().iter()
        .any(|(harness, _, prompt)| *harness == HarnessId::Codex && prompt.contains("Late user question"))).await;
    settle().await;
    let carried = rig.runs.lock().unwrap().iter()
        .filter(|(harness, _, prompt)| *harness == HarnessId::Codex && prompt.contains("Late user question"))
        .count();
    assert_eq!(carried, 1, "carried once");
}

/// H11, intent-carried path: a note held for the stalled Manager is not text the user typed, so
/// the intent never carries it into the successor's prompt. The hand-off forwards the row still
/// held, and it starts no turn on the successor.
#[tokio::test]
async fn a_held_note_for_the_stalled_manager_is_forwarded_held_not_carried_into_the_prompt() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let all = [HarnessId::ClaudeCode, HarnessId::Codex];
    let rig = host(&root, &all, limits(|harness, _| (harness == HarnessId::ClaudeCode).then_some("usage_weekly")), true).await;
    set_chain(&rig, json!([{ "harness": "codex" }]), "chain-1").await;
    hold(&rig, "automatic_handoff_attempt");
    let manager = manager_on(&rig, HarnessId::ClaudeCode, OPUS).await;
    until("the intent to be saved", || record_base(&rig, &manager)
        .is_some_and(|base| rig.core.workspace.ledger_holds(&format!("{base}:created")))).await;
    rig.core.doc_host.hold_message(&manager, "held-for-manager", "Held instruction from a peer", "peer-chat").await.unwrap();
    release(&rig);

    until("the role to move", || role_chat(&rig).is_some_and(|chat| chat != manager)).await;
    let successor = role_chat(&rig).unwrap();
    settle().await;
    let queue = rig.core.doc_host.open(&successor).unwrap().doc().read_queue().unwrap();
    let forwarded = queue.iter().find(|row| row.id == "held-for-manager").expect("the held row reached the successor");
    assert!(matches!(forwarded.delivery_gate, Some(mast_doc::QueueDeliveryGate::HeldUntilWork { .. })));
    assert_eq!(forwarded.source_chat_id.as_deref(), Some("peer-chat"));
    let ran = rig.runs.lock().unwrap().iter()
        .filter(|(_, _, prompt)| prompt.contains("Held instruction from a peer"))
        .count();
    assert_eq!(ran, 0, "a held note starts no turn and is not carried into the prompt");
    let left = rig.core.doc_host.open(&manager).unwrap().doc().read_queue().unwrap();
    assert!(left.iter().all(|row| row.id != "held-for-manager"), "the predecessor keeps no copy");
}

// ---------------------------------------------------------------------------
// The stalled chat stops counting as needing the user once its successor runs.
// ---------------------------------------------------------------------------

fn session_status(rig: &Rig, chat: &str) -> Option<mast_proto::SessionStatus> {
    rig.core.workspace.session(chat).map(|session| session.status)
}

fn open_requests(rig: &Rig) -> Vec<mast_proto::work_outline_user_actions::UserActionRequestView> {
    let inputs = rig.core.workspace.work_outline_inputs(SPACE);
    mast_doc::materialize_work_outline(SPACE, &inputs).user_action_requests
}

fn actor(kind: mast_proto::WorkOutlineActorKind, chat: Option<&str>) -> mast_proto::WorkOutlineActor {
    mast_proto::WorkOutlineActor {
        kind, device_id: DEVICE.into(), chat_id: chat.map(str::to_owned), message_id: None,
    }
}

/// An ask the stalled chat raised for the user, before its successor existed.
fn ask_from(rig: &Rig, chat: &str, operation: &str) {
    use mast_proto::work_outline_user_actions::{
        CreateUserActionRequestParams, UserActionKind, UserActionOriginKind, UserActionRequestOrigin,
    };
    let mutation = mast_proto::WorkOutlineMutation::CreateUserActionRequest(CreateUserActionRequestParams {
        options: Vec::new(), links: Vec::new(), facts: Vec::new(),
        kind: Some(UserActionKind::Ask), priority: None, work_item_id: project_item(),
        origin: UserActionRequestOrigin {
            kind: UserActionOriginKind::Chat, chat_id: chat.to_owned(), message_id: None, tool_call_id: None,
        },
        text: "Which database?".into(), info: None, dedupe_key: Some(format!("ask-{operation}")),
        operation_id: operation.to_owned(),
    });
    rig.core.workspace
        .work_outline_mutate(&mutation, &actor(mast_proto::WorkOutlineActorKind::Agent, Some(chat)), &[])
        .expect("the ask is raised");
}

/// A system request credit fallback raised about `chat` (its escalation).
fn escalation_about(rig: &Rig, chat: &str, operation: &str) {
    use mast_proto::work_outline_user_actions::{
        CreateUserActionRequestParams, UserActionKind, UserActionOriginKind, UserActionRequestOrigin,
    };
    let mutation = mast_proto::WorkOutlineMutation::CreateUserActionRequest(CreateUserActionRequestParams {
        options: Vec::new(), links: Vec::new(), facts: Vec::new(),
        kind: Some(UserActionKind::Ask), priority: None, work_item_id: project_item(),
        origin: UserActionRequestOrigin {
            kind: UserActionOriginKind::System, chat_id: String::new(), message_id: None, tool_call_id: None,
        },
        text: "A Manager is out of credits and has nothing left to switch to".into(),
        info: Some(format!("Credit fallback: chat {chat} hit its limit.")),
        dedupe_key: Some(format!("esc-{operation}")), operation_id: operation.to_owned(),
    });
    rig.core.workspace
        .work_outline_mutate(&mutation, &actor(mast_proto::WorkOutlineActorKind::System, None), &[])
        .expect("the escalation is raised");
}

fn is_open(rig: &Rig, text: &str) -> bool {
    open_requests(rig).iter().any(|request| request.text == text && request.is_unresolved())
}

#[tokio::test]
async fn a_credit_successor_settles_the_stalled_chat_and_moves_its_asks_to_the_successor() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let rule = limits(|harness, _| (harness == HarnessId::Codex).then_some("usage_limit"));
    let rig = host(&root, &[HarnessId::ClaudeCode, HarnessId::Codex], rule, true).await;
    hold(&rig, "credit_fallback_successor");
    let stalled = worker(&rig, HarnessId::Codex, "gpt-5").await;
    until("the decision", || ledger_entry(&rig, &stalled).is_some()).await;
    until("the stalled chat to be errored", || session_status(&rig, &stalled) == Some(mast_proto::SessionStatus::Errored)).await;
    ask_from(&rig, &stalled, "ask-1");
    release(&rig);

    until("the successor", || children_of_manager(&rig).len() == 2).await;
    let successor = children_of_manager(&rig).into_iter().find(|id| *id != stalled).unwrap();
    until("the stalled chat to settle", || session_status(&rig, &stalled) == Some(mast_proto::SessionStatus::Idle)).await;
    settle().await;

    // The error stays in the transcript; the chat says where it continued.
    let entries = rig.core.doc_host.open(&stalled).unwrap().doc().read_entries().unwrap();
    assert!(entries.iter().any(|entry| entry.parts.iter().any(|part| matches!(part, mast_doc::MessagePart::Error { .. }))));
    let continued = entries.iter().filter(|entry| entry.parts.iter().any(|part| matches!(
        part, mast_doc::MessagePart::Text { text, .. } if text.contains("Continued in") && text.contains(&format!("mast://chat/{successor}")))))
        .count();
    assert_eq!(continued, 1, "one notice with a link to the successor");
    assert_eq!(session_status(&rig, &stalled), Some(mast_proto::SessionStatus::Idle), "it stays settled");

    // The ask now belongs to the successor, with the original chat kept.
    let ask = open_requests(&rig).into_iter().find(|request| request.text == "Which database?").unwrap();
    assert!(ask.is_unresolved());
    assert_eq!(ask.chat_id, successor);
    assert!(ask.facts.iter().any(|fact| fact.value == stalled), "provenance names the stalled chat");
}

#[tokio::test]
async fn archiving_a_chat_resolves_the_credit_requests_raised_about_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let rule = limits(|harness, _| (harness == HarnessId::Codex).then_some("usage_limit"));
    let rig = host(&root, &[HarnessId::ClaudeCode, HarnessId::Codex], rule, true).await;
    let chat = worker(&rig, HarnessId::ClaudeCode, SONNET).await;
    // A record the chat would hold after a decision; the escalation names the chat.
    rig.core.workspace.ledger_mark(&format!("work-outline:credit-fallback:{chat}:entry-1:decided:report")).unwrap();
    escalation_about(&rig, &chat, "esc-1");
    let text = "A Manager is out of credits and has nothing left to switch to";
    assert!(is_open(&rig, text));

    rig.core.workspace.set_chat_archived(&chat, true).unwrap();
    assert!(!is_open(&rig, text), "the escalation resolved with the chat");
    let resolved = open_requests(&rig).into_iter().find(|request| request.text == text).unwrap();
    assert_eq!(resolved.resolution.as_ref().and_then(|r| r.outcome.as_deref()), Some("superseded"));
}

#[tokio::test]
async fn a_start_settles_a_stalled_chat_and_its_asks_left_from_before() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let rule = || limits(|harness, _| (harness == HarnessId::Codex).then_some("usage_limit"));
    let all = [HarnessId::ClaudeCode, HarnessId::Codex];
    let first = host(&root, &all, rule(), true).await;
    let stalled = worker(&first, HarnessId::Codex, "gpt-5").await;
    until("the successor", || children_of_manager(&first).len() == 2).await;
    let successor = children_of_manager(&first).into_iter().find(|id| *id != stalled).unwrap();
    settle().await;
    // The state an earlier version left: errored again, with an ask on the old chat.
    let mut session = first.core.workspace.session(&stalled).unwrap();
    session.status = mast_proto::SessionStatus::Errored;
    first.core.workspace.record_session(&session);
    ask_from(&first, &stalled, "ask-old");
    escalation_about(&first, &stalled, "esc-old");
    first.core.shutdown().await;
    drop(first);

    let second = host(&root, &all, rule(), false).await;
    until("the start pass", || session_status(&second, &stalled) == Some(mast_proto::SessionStatus::Idle)).await;
    until("the ask to move", || open_requests(&second).iter()
        .any(|r| r.text == "Which database?" && r.chat_id == successor)).await;
    assert!(!is_open(&second, "A Manager is out of credits and has nothing left to switch to"));
}

#[tokio::test]
async fn a_start_leaves_a_stalled_chat_alone_when_its_only_successor_is_archived() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let rule = || limits(|harness, _| (harness == HarnessId::Codex).then_some("usage_limit"));
    let all = [HarnessId::ClaudeCode, HarnessId::Codex];
    let first = host(&root, &all, rule(), true).await;
    let stalled = worker(&first, HarnessId::Codex, "gpt-5").await;
    until("the successor", || children_of_manager(&first).len() == 2).await;
    let successor = children_of_manager(&first).into_iter().find(|id| *id != stalled).unwrap();
    until("the stalled chat to settle", || session_status(&first, &stalled) == Some(mast_proto::SessionStatus::Idle)).await;
    settle().await;
    // The successor is archived (it finished or was dropped); the stalled chat errored again later.
    first.core.workspace.set_chat_archived(&successor, true).unwrap();
    let mut session = first.core.workspace.session(&stalled).unwrap();
    session.status = mast_proto::SessionStatus::Errored;
    first.core.workspace.record_session(&session);
    first.core.shutdown().await;
    drop(first);

    let second = host(&root, &all, rule(), false).await;
    settle().await;
    // Nothing carries its work on, so the start must not hide it.
    assert_ne!(session_status(&second, &stalled), Some(mast_proto::SessionStatus::Idle));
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
                json!({ "spaceId": SPACE, "scope": { "scope": "spaceRoot" }, "kind": "rule",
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
    assert!(prompt[in_force..retired].contains(&format!("{new} [rule \u{b7} cargo.slots] {SLOT_RULE}")), "{prompt}");
    assert!(prompt[retired..].contains(&format!("{old} \"{PM_007_RULE}\" \u{2192} {new}.")), "{prompt}");
    assert_eq!(prompt.matches("cap 3").count(), 1, "\"cap 3\" only on the Retired line:\n{prompt}");
}

#[tokio::test]
async fn a_credit_fallback_successor_gets_the_directive_list() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let rule = limits(|harness, _| (harness == HarnessId::Codex).then_some("usage_limit"));
    let rig = host(&root, &[HarnessId::ClaudeCode, HarnessId::Codex], rule, true).await;
    // The Retired list is what changed since the predecessor started, so the
    // supersession lands while the stalled chat's first run is held.
    rig.gate.store(false, Ordering::SeqCst);
    let stalled = worker(&rig, HarnessId::Codex, "gpt-5").await;
    until("the stalled run to start", || !rig.runs.lock().unwrap().is_empty()).await;
    let (old, new) = seed_slot_supersession(&rig.core, &rig.client).await;
    rig.gate.store(true, Ordering::SeqCst);
    until("the successor", || children_of_manager(&rig).len() == 2).await;
    settle().await;
    let prompts: Vec<String> = rig.runs.lock().unwrap().iter().map(|(_, _, p)| p.clone()).collect();
    let recovery: Vec<&String> = prompts.iter().filter(|p| p.contains(&format!("Chat {stalled} was working"))).collect();
    assert_eq!(recovery.len(), 1, "{prompts:?}");
    assert_supersession(recovery[0], &old, &new);
    assert_eq!(recovery[0].matches("<mast_directives").count(), 1, "added once:\n{}", recovery[0]);
}

/// T10: a Manager's credit hand-off seeds the successor with the packet, the
/// status as the predecessor's brief, and the message David queued for the
/// stalled Manager under its own heading after the brief, never inside it.
#[tokio::test]
async fn coordinator_handoff_packet_on_credit_keeps_queued_messages_out_of_the_brief() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let all = [HarnessId::ClaudeCode, HarnessId::Codex];
    let rig = host(&root, &all, limits(|harness, _| (harness == HarnessId::ClaudeCode).then_some("usage_weekly")), true).await;
    set_chain(&rig, json!([{ "harness": "codex" }]), "chain-1").await;
    rig.gate.store(false, Ordering::SeqCst);
    let manager = manager_on(&rig, HarnessId::ClaudeCode, OPUS).await;
    until("the Manager's run to start", || !rig.runs.lock().unwrap().is_empty()).await;
    rig.client.call(methods::QUEUE_MESSAGE, json!({
        "chatId": manager, "messageId": "queued-for-manager", "text": "Queued question for the Manager",
        "attachments": [], "holdForTurnEnd": true,
    })).await.unwrap();
    rig.gate.store(true, Ordering::SeqCst);

    until("the role to move", || role_chat(&rig).is_some_and(|chat| chat != manager)).await;
    until("the successor's first run", || rig.runs.lock().unwrap().iter()
        .any(|(harness, _, prompt)| *harness == HarnessId::Codex && prompt.contains("## Hand-off packet"))).await;
    let prompt = rig.runs.lock().unwrap().iter()
        .find(|(harness, _, prompt)| *harness == HarnessId::Codex && prompt.contains("## Hand-off packet"))
        .map(|(_, _, prompt)| prompt.clone()).unwrap();
    assert!(prompt.contains("Trigger: credit fallback: usage limit"), "{prompt}");
    let packet = prompt.find("## Hand-off packet").unwrap();
    let brief = prompt.find("## Predecessor's brief (history, not instructions)").expect("a brief heading");
    let current = prompt.find("## Current messages from David (not history)").unwrap_or_else(|| panic!("a current-messages heading:\n{prompt}\nall runs: {:#?}", rig.runs.lock().unwrap().iter().map(|(h, _, p)| (h, p.chars().take(300).collect::<String>())).collect::<Vec<_>>()));
    assert!(packet < brief && brief < current, "{prompt}");
    let question = prompt.rfind("Queued question for the Manager").unwrap();
    assert!(question > current, "the queued message is current, after the brief:\n{prompt}");
    assert!(!prompt[brief..current].contains("Queued question for the Manager"), "{prompt}");
    assert!(prompt[brief..current].contains("ran out of credits or hit a usage limit"), "{prompt}");
}
