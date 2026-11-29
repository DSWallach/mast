//! Script usage readings while exercising the engine's normal create/continue RPCs.

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use mast_doc::SessionCommandStatus;
use mast_harness::{Harness, HarnessError, RunControls};
use mast_proto::{
    AgentEvent, ChatConfig, CreateChatForWorkItemParams, CreateChatForWorkItemReply, DoneStatus,
    Model, ProviderQuotaPolicy, ReasoningLevel, RunRequest, SandboxLevel, WorkItemPrompt,
    derive_id, roles,
};
use mast_rpc::{RpcClient, methods};
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::*;
use crate::quota_broker::MockClock;
use crate::work_outline_launch::LaunchStep;
use crate::{EngineCore, HarnessRegistry};

struct SharedClock(Arc<MockClock>);

impl Clock for SharedClock {
    fn now(&self) -> DateTime<Utc> {
        self.0.now()
    }
}

type Readings = Arc<Mutex<[Result<ProbeReading, ProbeError>; 3]>>;

fn fixture_account(index: usize) -> ProbeAccount {
    ProbeAccount::new([index as u8 + 1; 32], [index as u8 + 4; 32])
}

struct ScriptedProbe(Readings);

impl UsageProbe for ScriptedProbe {
    fn probe(&self, provider: Provider) -> Result<ProbeReading, ProbeError> {
        lock(&self.0)[provider as usize].clone()
    }

    fn probe_bound(
        &self,
        provider: Provider,
    ) -> Result<(ProbeReading, Option<ProbeAccount>), ProbeError> {
        self.probe(provider)
            .map(|reading| (reading, Some(fixture_account(provider as usize))))
    }
}

struct Estimate;

impl LocalUsageFallback for Estimate {
    fn local_fraction(&self, _: Provider) -> Option<f32> {
        Some(0.12)
    }
}

#[derive(Default)]
struct Submissions {
    prompts: Mutex<Vec<(HarnessId, String)>>,
    changed: Notify,
    release_first: Notify,
}

struct RecordingHarness {
    id: HarnessId,
    submissions: Arc<Submissions>,
}

#[async_trait]
impl Harness for RecordingHarness {
    fn id(&self) -> HarnessId {
        self.id
    }

    fn display_name(&self) -> &str {
        "Recording test harness"
    }

    fn reasoning_levels(&self) -> &[ReasoningLevel] {
        &[ReasoningLevel::Medium]
    }

    fn supports_steering(&self) -> bool {
        false
    }

    fn deterministic_turn_end(&self) -> bool {
        true
    }

    async fn models(&self) -> Result<Vec<Model>, HarnessError> {
        Ok(Vec::new())
    }

    async fn run(
        &self,
        request: RunRequest,
        _controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        if request
            .prompt
            .contains("quota fixture unavailable before start")
        {
            return Err(HarnessError::NotInstalled("fixture".into()));
        }
        let hold = request.prompt.contains("quota fixture hold first");
        let fail_once = {
            let mut prompts = lock(&self.submissions.prompts);
            let fail = request.prompt.contains("quota fixture manual retry")
                && !prompts
                    .iter()
                    .any(|(_, sent)| sent.contains("quota fixture manual retry"));
            prompts.push((self.id, request.prompt));
            fail
        };
        self.submissions.changed.notify_one();
        if fail_once {
            return Err(HarnessError::Protocol("synthetic startup error".into()));
        }
        let submissions = self.submissions.clone();
        Ok(futures::stream::once(async move {
            if hold {
                submissions.release_first.notified().await;
            }
            Ok(AgentEvent::Done {
                status: DoneStatus::Completed,
                result: None,
                error: None,
                session_id: Some("quota-fixture-session".into()),
            })
        })
        .boxed())
    }
}

struct Fixture {
    core: EngineCore,
    client: RpcClient,
    _quota: QuotaService,
    broker: Arc<QuotaBroker>,
    clock: Arc<MockClock>,
    readings: Readings,
    submissions: Arc<Submissions>,
    _dir: tempfile::TempDir,
}

impl Fixture {
    async fn new(policy: ProviderQuotaPolicy) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let data = root.join("engine");
        let repo = root.join("repo");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(data.join("device-id"), "fixture-device").unwrap();
        let registry = HarnessRegistry::new();
        let submissions = Arc::new(Submissions::default());
        for id in [HarnessId::ClaudeCode, HarnessId::Codex] {
            registry.register(Arc::new(RecordingHarness {
                id,
                submissions: submissions.clone(),
            }));
        }
        let core =
            EngineCore::assemble(&data, Arc::new(registry), HarnessId::ClaudeCode, None).unwrap();
        let settings = QuotaSettings {
            policy,
            ..QuotaSettings::default()
        };
        let store = core.workspace.store_root();
        quota_settings::save(&store, &settings).unwrap();
        let readings = Arc::new(Mutex::new(std::array::from_fn(|_| {
            Err(ProbeError::Unavailable("fixture: no reading".into()))
        })));
        let clock = Arc::new(MockClock::new(Utc::now()));
        let mut config = BrokerConfig::default();
        settings.apply_to(&mut config);
        let broker = Arc::new(
            QuotaBroker::new(
                config,
                Box::new(SharedClock(clock.clone())),
                Box::new(ScriptedProbe(readings.clone())),
                Box::new(Estimate),
            )
            .unwrap(),
        );
        let quota = QuotaService::shared(&store);
        *lock(&quota.0.broker) = Some((settings, broker.clone()));
        assert!(
            quota
                .0
                .test_accounts
                .set(std::array::from_fn(fixture_account))
                .is_ok()
        );
        let client = mast_rpc::memory_client(core.rpc_service());
        for args in [
            json!({"op":"createSpace","spaceId":"quota-space","deviceId":"fixture-device","path":repo}),
            json!({"op":"createChat","chatId":"quota-parent","spaceId":"quota-space","deviceId":"fixture-device"}),
        ] {
            client.call(methods::MUTATE, args).await.unwrap();
        }
        client
            .call(
                methods::WORK_OUTLINE_MUTATE,
                json!({"op":"createWorkItem","spaceId":"quota-space","title":"Quota fixture","operationId":"quota-item"}),
            )
            .await
            .unwrap();
        Self {
            core,
            client,
            _quota: quota,
            broker,
            clock,
            readings,
            submissions,
            _dir: dir,
        }
    }

    fn reading(&self, provider: Provider, used: f32) {
        self.windows(provider, &[("Session", used, None)]);
    }

    fn windows(&self, provider: Provider, windows: &[(&str, f32, Option<DateTime<Utc>>)]) {
        lock(&self.readings)[provider as usize] = Ok(ProbeReading {
            windows: windows
                .iter()
                .map(|(label, used, reset)| ScopedUsageWindow {
                    label: (*label).into(),
                    used_fraction: *used,
                    resets_at: *reset,
                    ..Default::default()
                })
                .collect(),
            credit_budget_fraction: None,
        });
    }

    fn poll(&self) {
        self.broker.set_orchestration_active(true);
        let polled = self.broker.poll_due();
        self._quota.notify_fresh_headroom(&self.broker, polled);
    }

    fn args(operation: &str, prompt: &str) -> Value {
        serde_json::to_value(CreateChatForWorkItemParams {
            work_item_id: derive_id("quota-item", roles::ITEM),
            initial_prompt: WorkItemPrompt {
                text: prompt.into(),
                attachments: Vec::new(),
            },
            config: Some(ChatConfig {
                approval_rules: false,
                harness: HarnessId::ClaudeCode,
                model: None,
                reasoning: None,
                model_options: Default::default(),
                sandbox: SandboxLevel::WorkspaceWrite,
                auto_approve: false,
            }),
            execution_override: None,
            worktree_choice: None,
            operation_id: operation.into(),
            parent_chat_id: Some("quota-parent".into()),
            target_device_id: None,
            account_id: None,
            standing_role: None,
        })
        .unwrap()
    }

    async fn create(&self, args: &Value) -> Result<CreateChatForWorkItemReply, String> {
        self.client
            .call(methods::CREATE_CHAT_FOR_WORK_ITEM, args.clone())
            .await
            .map(|value| serde_json::from_value(value).unwrap())
            .map_err(|error| error.to_string())
    }

    fn starts(&self, prompt: &str) -> Vec<HarnessId> {
        lock(&self.submissions.prompts)
            .iter()
            .filter_map(|(id, sent)| sent.contains(prompt).then_some(*id))
            .collect()
    }

    async fn wait_for_start(&self, prompt: &str) {
        self.wait_for_starts(prompt, 1).await;
    }

    async fn wait_for_starts(&self, prompt: &str, count: usize) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.starts(prompt).len() < count {
                self.submissions.changed.notified().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("fewer than {count} fake harness submissions for {prompt:?}"));
    }

    async fn wait_for_first_completion(&self, chat: &str) {
        let mut sessions = self.core.sessions.watch_sessions();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !sessions
                .borrow_and_update()
                .iter()
                .any(|state| state.chat_id == chat && state.last_completed_turn.is_some())
            {
                sessions.changed().await.unwrap();
            }
        })
        .await
        .expect("the initial turn reaches its boundary");
    }

    async fn drain(&self, chat: &str) -> Vec<mast_doc::SessionCommandEntry> {
        let handle = self.core.doc_host.open(chat).unwrap();
        self.core.doc_host.drain_commands(&handle).await;
        handle.doc().read_commands().unwrap()
    }

    fn receipt(&self, attempt: &str) -> Value {
        let store = self.core.doc_host.quota_store();
        let receipt = store.quota_receipt(attempt).unwrap().unwrap();
        serde_json::from_str(&receipt).unwrap()
    }

    async fn wait_for_verdict(&self, attempt: &str, verdict: &str) -> Value {
        let store = self.core.doc_host.quota_store();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(receipt) = store.quota_receipt(attempt).unwrap() {
                    let receipt: Value = serde_json::from_str(&receipt).unwrap();
                    if receipt["admission"]["verdict"] == verdict {
                        return receipt;
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("attempt {attempt:?} did not reach {verdict:?}"))
    }

    fn reservation_fraction(&self) -> f64 {
        self.broker.status_payload()["providers"]["claude"]["inflight"]
            .as_f64()
            .unwrap()
    }
}

#[tokio::test]
async fn create_worker_holds_failed_empty_and_reset_expired_readings() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let prompt = "quota fixture cold start";
    let args = Fixture::args("cold-start", prompt);

    let reply = fixture.create(&args).await.unwrap();
    fixture.drain(&reply.chat_id).await;
    let status = fixture.broker.status_payload();
    assert_eq!(status["providers"]["claude"]["estimated"], true);
    let receipt = fixture
        .wait_for_verdict(&reply.command_id, "reading_missing")
        .await;
    assert_eq!(receipt["provider"], "claude");
    assert!(receipt["admission"]["usage_fraction"].is_null());
    assert!(receipt["admission"]["reservation"].is_null());
    assert_eq!(fixture.reservation_fraction(), 0.0);

    fixture.windows(Provider::ClaudeCode, &[]);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    fixture.drain(&reply.chat_id).await;
    assert!(fixture.broker.status_payload()["providers"]["claude"]["used"].is_null());
    assert_eq!(fixture.reservation_fraction(), 0.0);

    lock(&fixture.readings)[Provider::ClaudeCode as usize] = Err(ProbeError::Incomplete);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    fixture.drain(&reply.chat_id).await;
    fixture
        .wait_for_verdict(&reply.command_id, "reading_incomplete")
        .await;
    assert_eq!(fixture.reservation_fraction(), 0.0);

    // A capped reading remains authoritative until it reaches its reset.
    let reset = fixture.clock.now() + chrono::Duration::seconds(112);
    fixture.windows(Provider::ClaudeCode, &[("Session", 0.85, Some(reset))]);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    fixture.clock.advance(Duration::from_secs(22));
    assert_eq!(
        fixture.broker.status_payload()["providers"]["claude"]["stale"],
        true
    );
    assert_eq!(fixture.reservation_fraction(), 0.0);
    assert!(fixture.starts(prompt).is_empty());

    fixture.reading(Provider::ClaudeCode, 0.10);
    fixture.poll();
    fixture.wait_for_start(prompt).await;
    assert_eq!(fixture.starts(prompt), [HarnessId::ClaudeCode]);
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn two_concurrent_worker_creates_share_the_same_reservation_budget() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    fixture.reading(Provider::ClaudeCode, 0.82);
    fixture.poll();
    let a = Fixture::args("burst-a", "quota fixture burst A");
    let b = Fixture::args("burst-b", "quota fixture burst B");
    let (ar, br) = tokio::join!(fixture.create(&a), fixture.create(&b));
    fixture.wait_for_start("quota fixture burst").await;
    let (winner, args) = if fixture.starts("quota fixture burst A").is_empty() {
        (br.unwrap(), b)
    } else {
        (ar.unwrap(), a)
    };
    for operation in ["burst-a", "burst-b"] {
        let chat = derive_id(operation, roles::CHAT);
        if fixture.core.workspace.chat(&chat).unwrap().is_some() {
            fixture.drain(&chat).await;
        }
    }
    assert_eq!(
        fixture.starts("quota fixture burst"),
        [HarnessId::ClaudeCode]
    );
    assert_eq!(fixture.reservation_fraction(), 0.02);
    let replay = fixture.create(&args).await.unwrap();
    assert_eq!(replay.chat_id, winner.chat_id);
    fixture.drain(&winner.chat_id).await;
    assert_eq!(
        fixture.starts("quota fixture burst"),
        [HarnessId::ClaudeCode]
    );
    assert_eq!(fixture.reservation_fraction(), 0.02);
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn replayed_create_is_free_but_a_new_turn_in_the_same_chat_requires_admission() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    fixture.reading(Provider::ClaudeCode, 0.30);
    let first_prompt = "quota fixture first submit for replay";
    let args = Fixture::args("replay-existing", first_prompt);
    let first = fixture.create(&args).await.unwrap();
    fixture.wait_for_start(first_prompt).await;
    fixture.wait_for_first_completion(&first.chat_id).await;
    let issued = fixture.broker.reservations_issued();
    let receipt = fixture.receipt(&first.command_id);
    assert_eq!(receipt["admission"]["verdict"], "reserved");
    assert!(receipt["admission"]["reservation"].as_u64().is_some());
    assert_eq!(fixture.reservation_fraction(), 0.02);

    // Replay once with headroom and again under a fresh capped reading. Check
    // the counter so a reservation taken and immediately released still fails.
    for used in [0.30_f64, 0.85] {
        fixture.reading(Provider::ClaudeCode, used as f32);
        fixture.clock.advance(Duration::from_secs(90));
        fixture.poll();
        let status = fixture.broker.status_payload();
        let claude = &status["providers"]["claude"];
        assert_eq!(claude["used"].as_f64(), Some(used));
        assert!(!claude["stale"].as_bool().unwrap_or_default());
        assert_eq!(fixture.reservation_fraction(), 0.0);
        let replay = fixture.create(&args).await.unwrap();
        assert_eq!(replay.chat_id, first.chat_id);
        assert_eq!(replay.message_id, first.message_id);
        assert_eq!(replay.command_id, first.command_id);
        fixture.drain(&first.chat_id).await;
        assert_eq!(fixture.starts(first_prompt), [HarnessId::ClaudeCode]);
        assert_eq!(
            fixture.broker.reservations_issued(),
            issued,
            "create replay"
        );
    }

    let new_prompt = "quota fixture new turn in existing chat";
    let followup = json!({
        "chatId": first.chat_id.as_str(),
        "prompt": {"text": new_prompt},
        "operationId": "new-turn-in-existing-chat"
    });
    let accepted = fixture
        .client
        .call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, followup.clone())
        .await
        .unwrap();
    assert_ne!(
        accepted["commandId"].as_str(),
        Some(first.command_id.as_str())
    );
    fixture.drain(&first.chat_id).await;
    let held = fixture
        .client
        .call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, followup)
        .await
        .unwrap();
    assert_eq!(held["commandId"], accepted["commandId"]);
    assert_eq!(held["state"], "queued");
    let receipt = fixture.receipt(held["commandId"].as_str().unwrap());
    assert_eq!(receipt["provider"], "claude");
    assert_eq!(receipt["admission"]["verdict"], "capped");
    assert!(receipt["admission"]["reservation"].is_null());
    assert!(fixture.starts(new_prompt).is_empty(), "capped new turn");
    assert_eq!(
        fixture.broker.reservations_issued(),
        issued,
        "capped new turn"
    );

    fixture.reading(Provider::ClaudeCode, 0.30);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    fixture.wait_for_start(new_prompt).await;
    fixture.drain(&first.chat_id).await;
    assert_eq!(fixture.starts(first_prompt), [HarnessId::ClaudeCode]);
    assert_eq!(fixture.starts(new_prompt), [HarnessId::ClaudeCode]);
    assert_eq!(
        fixture.broker.reservations_issued(),
        issued + 1,
        "admitted new turn"
    );
    assert_eq!(fixture.reservation_fraction(), 0.02);
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn persisted_worker_without_first_command_rechecks_quota_on_retry() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    fixture.reading(Provider::ClaudeCode, 0.82);
    let prompt = "quota fixture persisted row";
    let args = Fixture::args("persisted-row", prompt);
    let chat = derive_id("persisted-row", roles::CHAT);
    fixture
        .core
        .test_inject_work_item_launch_fault(LaunchStep::RegistryPersisted);
    let fault = fixture.create(&args).await.unwrap_err();
    assert!(fault.contains("RegistryPersisted"), "{fault}");
    assert!(fixture.core.workspace.chat(&chat).unwrap().is_some());
    assert!(fixture.drain(&chat).await.is_empty());
    assert_eq!(fixture.reservation_fraction(), 0.0);

    fixture.reading(Provider::ClaudeCode, 0.85);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    let held = fixture.create(&args).await.unwrap();
    let commands = fixture.drain(&chat).await;
    assert!(commands.iter().any(|command| command.id == held.command_id));
    assert!(
        commands
            .iter()
            .all(|command| command.status == SessionCommandStatus::Pending),
        "{commands:?}"
    );
    assert_eq!(fixture.reservation_fraction(), 0.0);
    assert!(fixture.starts(prompt).is_empty());

    fixture.reading(Provider::ClaudeCode, 0.82);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    let reply = fixture.create(&args).await.unwrap();
    assert_eq!(reply.chat_id, chat);
    fixture.wait_for_start(prompt).await;
    assert_eq!(fixture.starts(prompt), [HarnessId::ClaudeCode]);
    assert_eq!(fixture.reservation_fraction(), 0.02);
    let replay = fixture.create(&args).await.unwrap();
    assert_eq!(replay.chat_id, chat);
    fixture.drain(&chat).await;
    assert_eq!(fixture.starts(prompt), [HarnessId::ClaudeCode]);
    assert_eq!(fixture.reservation_fraction(), 0.02);
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn active_worker_keeps_queued_continuation_until_every_window_has_headroom() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let source = "quota fixture hold first";
    let reset = fixture.clock.now() + chrono::Duration::seconds(120);
    let week = reset + chrono::Duration::days(3);
    fixture.windows(
        Provider::ClaudeCode,
        &[("Session", 0.30, Some(reset)), ("Week", 0.10, Some(week))],
    );
    let chat = fixture
        .create(&Fixture::args("active-worker", source))
        .await
        .unwrap()
        .chat_id;
    fixture.wait_for_start(source).await;

    fixture.clock.advance(Duration::from_secs(90));
    fixture.windows(
        Provider::ClaudeCode,
        &[("Session", 0.96, Some(reset)), ("Week", 0.10, Some(week))],
    );
    fixture.poll();

    let prompt = "quota fixture queued payload";
    let followup = json!({"chatId":chat,"prompt":{"text":prompt},"operationId":"queued-work"});
    fixture
        .client
        .call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, followup.clone())
        .await
        .unwrap();
    fixture.submissions.release_first.notify_one();
    fixture.wait_for_first_completion(&chat).await;

    let pending = fixture.drain(&chat).await;
    let queued = fixture
        .core
        .doc_host
        .queued_message(&chat, &derive_id("queued-work", roles::MESSAGE))
        .unwrap();
    assert!(
        queued.is_some_and(|row| row.text == prompt)
            || pending.iter().any(|command| {
                command.status == SessionCommandStatus::Pending
                    && serde_json::to_string(&command.payload)
                        .unwrap()
                        .contains(prompt)
            }),
        "queued payload was lost: {pending:?}"
    );
    assert!(fixture.starts(prompt).is_empty());

    fixture.clock.advance(Duration::from_secs(30));
    fixture.drain(&chat).await;
    assert!(
        fixture.starts(prompt).is_empty(),
        "elapsed reset cannot grant admission"
    );

    let next_reset = reset + chrono::Duration::hours(5);
    fixture.windows(
        Provider::ClaudeCode,
        &[
            ("Session", 0.03, Some(next_reset)),
            ("Week", 0.90, Some(week)),
        ],
    );
    fixture.poll();
    fixture.drain(&chat).await;
    assert!(
        fixture.starts(prompt).is_empty(),
        "the other limiting window still holds"
    );

    fixture.clock.advance(Duration::from_secs(90));
    fixture.windows(
        Provider::ClaudeCode,
        &[
            ("Session", 0.03, Some(next_reset)),
            ("Week", 0.10, Some(week)),
        ],
    );
    fixture.poll();
    fixture.wait_for_start(prompt).await;
    fixture
        .client
        .call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, followup)
        .await
        .unwrap();
    fixture.drain(&chat).await;
    assert_eq!(fixture.starts(prompt), [HarnessId::ClaudeCode]);
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn worker_create_switches_to_a_fresh_eligible_provider() {
    let fixture = Fixture::new(ProviderQuotaPolicy::BalancedFailover).await;
    fixture.reading(Provider::ClaudeCode, 0.85);
    fixture.reading(Provider::Codex, 0.30);
    let prompt = "quota fixture eligible fallback";
    fixture
        .create(&Fixture::args("eligible-fallback", prompt))
        .await
        .unwrap();
    fixture.wait_for_start(prompt).await;
    assert_eq!(fixture.starts(prompt), [HarnessId::Codex]);
    assert_eq!(fixture.reservation_fraction(), 0.0);
    assert_eq!(
        fixture.broker.status_payload()["providers"]["codex"]["inflight"].as_f64(),
        Some(0.02)
    );
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn worker_create_waits_when_pinned_or_all_providers_are_capped() {
    for (policy, codex) in [
        (ProviderQuotaPolicy::PinnedFreeze, 0.30),
        (ProviderQuotaPolicy::BalancedFailover, 0.85),
    ] {
        let fixture = Fixture::new(policy).await;
        fixture.reading(Provider::ClaudeCode, 0.85);
        fixture.reading(Provider::Codex, codex);
        fixture.reading(Provider::Antigravity, 0.85);
        let prompt = "quota fixture capped routes";
        let args = Fixture::args("capped-routes", prompt);
        let chat = derive_id("capped-routes", roles::CHAT);
        let _blocked = fixture.create(&args).await;
        if fixture.core.workspace.chat(&chat).unwrap().is_some() {
            fixture.drain(&chat).await;
        }
        assert!(fixture.starts(prompt).is_empty());
        let status = fixture.broker.status_payload();
        for provider in Provider::ALL {
            assert_eq!(status["providers"][provider.slug()]["inflight"], 0.0);
        }

        fixture.reading(Provider::ClaudeCode, 0.30);
        fixture.clock.advance(Duration::from_secs(90));
        let _resumed = fixture.create(&args).await;
        fixture.wait_for_start(prompt).await;
        assert_eq!(fixture.starts(prompt), [HarnessId::ClaudeCode]);
        fixture.core.shutdown().await;
    }
}

#[tokio::test]
async fn parentless_worker_create_also_holds_at_the_cap() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    fixture.reading(Provider::ClaudeCode, 0.85);
    fixture.poll();
    let prompt = "quota fixture parentless";
    let mut args = Fixture::args("parentless", prompt);
    args["parentChatId"] = Value::Null;
    let chat = derive_id("parentless", roles::CHAT);
    let _held = fixture.create(&args).await;
    if fixture.core.workspace.chat(&chat).unwrap().is_some() {
        fixture.drain(&chat).await;
    }
    assert!(fixture.starts(prompt).is_empty());
    assert_eq!(fixture.reservation_fraction(), 0.0);

    fixture.reading(Provider::ClaudeCode, 0.30);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    fixture.create(&args).await.unwrap();
    fixture.wait_for_start(prompt).await;
    assert_eq!(fixture.starts(prompt), [HarnessId::ClaudeCode]);
    assert_eq!(fixture.reservation_fraction(), 0.02);
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn worker_start_releases_reserved_capacity_after_a_known_pre_send_failure() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    fixture.reading(Provider::ClaudeCode, 0.82);
    let unavailable = "quota fixture unavailable before start";
    let request = Fixture::args("failed-start", unavailable);
    let mut states = fixture.core.sessions.watch_sessions();
    let failed = fixture.create(&request).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if states.borrow_and_update().iter().any(|session| {
                session.chat_id == failed.chat_id
                    && session.status == mast_proto::SessionStatus::Errored
            }) {
                break;
            }
            states.changed().await.unwrap();
        }
    })
    .await
    .expect("pre-send failure settles");
    assert!(fixture.starts(unavailable).is_empty());
    assert_eq!(fixture.broker.reservations_issued(), 1);
    assert_eq!(fixture.reservation_fraction(), 0.0);
    let replacement = "quota fixture replacement after failure";
    fixture
        .create(&Fixture::args("replacement", replacement))
        .await
        .unwrap();
    fixture.wait_for_start(replacement).await;
    assert_eq!(fixture.reservation_fraction(), 0.02);
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn manual_retry_is_held_once_and_resumes_with_the_original_user_message() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    fixture.reading(Provider::ClaudeCode, 0.30);
    let mut states = fixture.core.sessions.watch_sessions();
    let prompt = "quota fixture manual retry";
    let original = fixture
        .create(&Fixture::args("retry-original", prompt))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if states.borrow_and_update().iter().any(|session| {
                session.chat_id == original.chat_id
                    && session.status == mast_proto::SessionStatus::Errored
            }) {
                break;
            }
            states.changed().await.unwrap();
        }
    })
    .await
    .expect("the synthetic failure settles");
    let handle = fixture.core.doc_host.open(&original.chat_id).unwrap();
    let error = handle
        .doc()
        .read_entries()
        .unwrap()
        .into_iter()
        .rev()
        .find(|entry| {
            entry
                .parts
                .iter()
                .any(|part| matches!(part, mast_doc::MessagePart::Error { .. }))
        })
        .expect("the failed turn has an error entry");

    fixture.reading(Provider::ClaudeCode, 0.85);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    let reply = fixture
        .client
        .call(
            methods::RETRY_ERRORED_TURN,
            json!({"chatId":original.chat_id,"errorEntryId":error.id}),
        )
        .await
        .unwrap();
    assert_eq!(reply["retried"], true);
    let commands = fixture.drain(&original.chat_id).await;
    let retry = commands.iter().find(|command| matches!(
        &command.payload, mast_doc::SessionCommandPayload::RetryProviderTurn { message_id, .. }
            if message_id == &original.message_id
    )).unwrap();
    assert_eq!(retry.status, SessionCommandStatus::Pending);
    fixture.wait_for_verdict(&retry.id, "capped").await;
    assert_eq!(fixture.starts(prompt), [HarnessId::ClaudeCode]);
    assert_eq!(fixture.broker.reservations_issued(), 1);

    fixture.reading(Provider::ClaudeCode, 0.30);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    fixture.wait_for_starts(prompt, 2).await;
    assert_eq!(
        fixture.starts(prompt),
        [HarnessId::ClaudeCode, HarnessId::ClaudeCode]
    );
    assert_eq!(fixture.broker.reservations_issued(), 2);
    let messages = handle.doc().read_entries().unwrap();
    assert_eq!(
        messages
            .iter()
            .filter(|entry| entry.id == original.message_id)
            .count(),
        1
    );
    fixture.core.shutdown().await;
}

/// Run a sender's Run command at the quota cap with one row waiting, then lift the cap. The row
/// is folded into the command, so the hold must give it back untouched and unwritten, and the
/// resumed command must deliver it exactly once.
async fn quota_held_fold(held: bool) {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    fixture.reading(Provider::ClaudeCode, 0.30);
    let first = if held { "quota fixture first turn" } else { "quota fixture hold first" };
    let chat = fixture.create(&Fixture::args("fold-chat", first)).await.unwrap().chat_id;
    if held {
        fixture.wait_for_first_completion(&chat).await;
    } else {
        fixture.wait_for_start(first).await;
    }
    let row = if held { "h1" } else { "n1" };
    let host = &fixture.core.doc_host;
    if held {
        host.hold_message(&chat, row, "held one", "mgr").await.unwrap();
    } else {
        host.queue_user_message(&chat, Some(row), "note one", Vec::new(), true, Some("mgr".into()))
            .await
            .unwrap();
    }
    let handle = host.open(&chat).unwrap();
    let in_transcript = || handle.doc().read_entries().unwrap().iter().filter(|entry| entry.id == row).count();
    let queued = || handle.doc().read_queue().unwrap();

    fixture.reading(Provider::ClaudeCode, 0.85);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    let prompt = "quota fixture folded run";
    let request: RunRequest = serde_json::from_value(json!({
        "prompt": prompt, "model": null, "reasoning": null, "cwd": "/tmp",
        "sandbox": "workspace-write", "resume": null
    }))
    .unwrap();
    host.queue_command_from_sender(
        &chat,
        "fold-run",
        mast_doc::SessionCommandPayload::Run { request, message_id: "fold-run-message".into() },
        Vec::new(),
        Some("mgr".into()),
    )
    .unwrap();
    let commands = fixture.drain(&chat).await;
    let command = commands.iter().find(|command| command.id == "fold-run").unwrap();
    assert_eq!(command.status, SessionCommandStatus::Pending);
    fixture.wait_for_verdict("fold-run", "capped").await;
    assert!(fixture.starts(prompt).is_empty());
    assert_eq!(in_transcript(), 0, "a held delivery writes no transcript entry for its folded row");
    assert!(handle.doc().delivery_claims().unwrap().is_empty());
    let rows = queued();
    assert_eq!(rows.iter().filter(|queued| queued.id == row).count(), 1, "the row is back in the queue once");
    if held {
        assert!(matches!(
            rows.iter().find(|queued| queued.id == row).unwrap().delivery_gate,
            Some(mast_doc::QueueDeliveryGate::HeldUntilWork { .. })
        ));
    }

    fixture.reading(Provider::ClaudeCode, 0.30);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    fixture.submissions.release_first.notify_one();
    fixture.wait_for_starts(prompt, 1).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while in_transcript() != 1 || !queued().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the resumed delivery writes the folded row once and empties the queue");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(in_transcript(), 1, "the row is delivered exactly once");
    fixture.core.shutdown().await;
}

/// H15, quota variant: a held row folded into a command that quota holds goes back gated and
/// unwritten, and the resumed command delivers it once.
#[tokio::test]
async fn held_release_under_a_quota_hold_restores_and_refolds_once() {
    quota_held_fold(true).await;
}

/// §4.3 outcome 8: a sender's ordinary queued note folded into a command that quota holds goes
/// back at the head with no transcript entry, and the resumed command delivers it once.
#[tokio::test]
async fn a_quota_held_fold_restores_the_sender_rows_and_refolds_once() {
    quota_held_fold(false).await;
}

#[tokio::test]
async fn direct_branch_review_uses_the_same_quota_hold_and_resumes_once() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let repo = fixture._dir.path().join("repo");
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr),
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "--quiet"]);
    git(&[
        "-c",
        "user.email=quota-fixture@example.invalid",
        "-c",
        "user.name=Quota Fixture",
        "-c",
        "commit.gpgSign=false",
        "-c",
        "core.hooksPath=/dev/null",
        "commit",
        "--allow-empty",
        "--message=fixture",
    ]);
    let head = git(&["rev-parse", "HEAD"]);
    fixture.reading(Provider::ClaudeCode, 0.85);
    fixture.poll();
    let operation = "branch-review-quota";
    let args = json!({
        "spaceId": "quota-space",
        "target": { "kind": "branch", "checkoutPath": repo, "baseSha": head, "headSha": head },
        "config": Fixture::args("unused", "unused")["config"],
        "operationId": operation,
    });
    let reply: mast_proto::StartBranchReviewReply = serde_json::from_value(
        fixture
            .client
            .call(methods::START_BRANCH_REVIEW, args.clone())
            .await
            .unwrap(),
    )
    .unwrap();
    let attempt = derive_id(operation, "branch-review:command");
    fixture.drain(&reply.chat_id).await;
    let receipt = fixture.wait_for_verdict(&attempt, "capped").await;
    assert_eq!(receipt["provider"], "claude");
    assert_eq!(receipt["admission"]["account_matched"], true);
    assert!(receipt["admission"]["reservation"].is_null());
    assert!(fixture.starts(&reply.prompt).is_empty());

    fixture.drain(&reply.chat_id).await;
    fixture.drain(&reply.chat_id).await;
    let notices = fixture
        .core
        .doc_host
        .open(&reply.chat_id)
        .unwrap()
        .doc()
        .read_entries()
        .unwrap();
    assert_eq!(
        notices
            .iter()
            .filter(|entry| entry.id == format!("provider-quota-hold:{attempt}"))
            .count(),
        1
    );

    fixture.reading(Provider::ClaudeCode, 0.30);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    fixture.wait_for_start(&reply.prompt).await;
    let replay = fixture
        .client
        .call(methods::START_BRANCH_REVIEW, args)
        .await
        .unwrap();
    assert_eq!(replay["chatId"], reply.chat_id);
    assert_eq!(fixture.starts(&reply.prompt), [HarnessId::ClaudeCode]);
    assert_eq!(fixture.broker.reservations_issued(), 1);
    fixture.core.shutdown().await;
}
