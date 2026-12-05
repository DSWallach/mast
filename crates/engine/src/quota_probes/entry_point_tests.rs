//! Script usage readings while exercising the engine's normal create/continue RPCs.

use std::collections::BTreeMap;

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
use crate::quota_broker::{IDLE_SOURCE_INTERVALS, MockClock};
use crate::work_outline_launch::LaunchStep;
use crate::{EngineCore, HarnessRegistry};

struct SharedClock(Arc<MockClock>);

impl Clock for SharedClock {
    fn now(&self) -> DateTime<Utc> {
        self.0.now()
    }
}

type Readings = Arc<Mutex<[Result<ProbeReading, ProbeError>; 3]>>;
/// What a managed login's probe returns, by account id.
type ManagedScript = Arc<Mutex<BTreeMap<String, Result<(ProbeReading, ProbeAccount), ProbeError>>>>;
/// The login each provider's Default probe reports.
type ProbeAccounts = Arc<Mutex<[Option<ProbeAccount>; 3]>>;

fn fixture_account(index: usize) -> ProbeAccount {
    ProbeAccount::new([index as u8 + 1; 32], [index as u8 + 4; 32])
}

struct ScriptedProbe {
    readings: Readings,
    managed: ManagedScript,
    accounts: ProbeAccounts,
}

impl UsageProbe for ScriptedProbe {
    fn probe(&self, provider: Provider) -> Result<ProbeReading, ProbeError> {
        lock(&self.readings)[provider as usize].clone()
    }

    fn probe_bound(
        &self,
        provider: Provider,
    ) -> Result<(ProbeReading, Option<ProbeAccount>), ProbeError> {
        self.probe(provider)
            .map(|reading| (reading, lock(&self.accounts)[provider as usize]))
    }

    fn probe_source(
        &self,
        provider: Provider,
        source: &Source,
    ) -> Result<(ProbeReading, Option<ProbeAccount>), ProbeError> {
        match source {
            Source::Default => self.probe_bound(provider),
            Source::Managed(id) => lock(&self.managed)
                .get(id)
                .cloned()
                .unwrap_or_else(|| Err(ProbeError::Unavailable("fixture: unscripted login".into())))
                .map(|(reading, account)| (reading, Some(account))),
        }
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

/// A model of each tier for `id`, at medium reasoning. Codex lists its
/// default (Sol) first, as its `model/list` discovery does.
fn tier_catalog(id: HarnessId) -> Vec<Model> {
    let ids: &[&str] = match id {
        HarnessId::ClaudeCode => &["claude-haiku-5-5", "claude-sonnet-5-5", "claude-opus-5-5"],
        HarnessId::Codex => &["gpt-6.2-sol", "gpt-6.1-luna", "gpt-6.1-terra", "gpt-6-astra"],
        _ => &[],
    };
    ids.iter()
        .map(|&id| Model {
            id: id.into(),
            label: id.into(),
            description: None,
            reasoning_levels: vec![ReasoningLevel::Medium],
            options: Vec::new(),
        })
        .collect()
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

    /// One model per tier, so a failover can map the requested tier.
    async fn models(&self) -> Result<Vec<Model>, HarnessError> {
        Ok(tier_catalog(self.id))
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

/// A step-boundary steering harness: its turn stays open until it has taken one
/// steer, and it pauses on that steer until the test lets it go.
struct SteeringHarness {
    id: HarnessId,
    steer_seen: Arc<Notify>,
    proceed: Arc<Notify>,
}

#[async_trait]
impl Harness for SteeringHarness {
    fn id(&self) -> HarnessId {
        self.id
    }

    fn display_name(&self) -> &str {
        "Steering test harness"
    }

    fn reasoning_levels(&self) -> &[ReasoningLevel] {
        &[ReasoningLevel::Medium]
    }

    fn supports_steering(&self) -> bool {
        true
    }

    fn steering_mode(&self) -> mast_proto::SteeringMode {
        mast_proto::SteeringMode::StepBoundary
    }

    fn deterministic_turn_end(&self) -> bool {
        true
    }

    async fn models(&self) -> Result<Vec<Model>, HarnessError> {
        Ok(Vec::new())
    }

    async fn run(
        &self,
        _request: RunRequest,
        mut controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        let (seen, proceed) = (self.steer_seen.clone(), self.proceed.clone());
        Ok(futures::stream::once(async move {
            controls.steering.recv().await;
            seen.notify_one();
            proceed.notified().await;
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
    managed_script: ManagedScript,
    probe_accounts: ProbeAccounts,
    data_dir: std::path::PathBuf,
    repo: std::path::PathBuf,
    submissions: Arc<Submissions>,
    _dir: tempfile::TempDir,
}

impl Fixture {
    async fn new(policy: ProviderQuotaPolicy) -> Self {
        Self::with_saved_peers(policy, &[]).await
    }

    /// `peers` are saved before the engine starts, as `mast peer add` leaves them.
    async fn with_saved_peers(
        policy: ProviderQuotaPolicy,
        peers: &[crate::peer_outbound::SavedPeer],
    ) -> Self {
        // Opt-in engine logs for a flaky run: MAST_TEST_LOG=mast_engine=debug.
        if let Ok(filter) = std::env::var("MAST_TEST_LOG") {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
                .with_test_writer()
                .try_init();
        }
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let data = root.join("engine");
        let repo = root.join("repo");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(data.join("device-id"), "fixture-device").unwrap();
        if !peers.is_empty() {
            crate::peer_outbound::save_links(
                &data,
                &crate::peer_outbound::Links {
                    peers: peers.to_vec(),
                },
            )
            .unwrap();
        }
        let registry = HarnessRegistry::new();
        let submissions = Arc::new(Submissions::default());
        for id in [HarnessId::ClaudeCode, HarnessId::Codex] {
            registry.register(Arc::new(RecordingHarness {
                id,
                submissions: submissions.clone(),
            }));
        }
        // Default logins live under the temp dir, so managed logins link their
        // shared config from there and never from the real ~/.claude.
        let default_claude = root.join("default-claude");
        let accounts = crate::agent_accounts::AgentAccountsConfig {
            data_dir: data.clone(),
            claude_config_file: default_claude.join(".claude.json"),
            claude_config_dir: default_claude,
            codex_home: root.join("default-codex"),
            cursor_sdk_auth_file: root.join("default-cursor.json"),
        };
        let core = EngineCore::assemble_with_accounts(
            &data,
            Arc::new(registry),
            HarnessId::ClaudeCode,
            None,
            accounts,
        )
        .unwrap();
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
        let managed_script = ManagedScript::default();
        let probe_accounts: ProbeAccounts =
            Arc::new(Mutex::new(std::array::from_fn(|i| Some(fixture_account(i)))));
        let mut config = BrokerConfig::default();
        settings.apply_to(&mut config);
        let broker = Arc::new(
            QuotaBroker::new(
                config,
                Box::new(SharedClock(clock.clone())),
                Box::new(ScriptedProbe {
                    readings: readings.clone(),
                    managed: managed_script.clone(),
                    accounts: probe_accounts.clone(),
                }),
                Box::new(Estimate),
            )
            .unwrap(),
        );
        let quota = QuotaService::shared(&store);
        *lock(&quota.0.broker) = Some((settings, broker.clone()));
        // These tests size caps for a flat 2% a turn; the sized costs have
        // their own tests, which clear this.
        *lock(&quota.0.test_flat_cost) = Some(0.02);
        *lock(&quota.0.test_accounts) = Some(std::array::from_fn(fixture_account));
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
            managed_script,
            probe_accounts,
            data_dir: data,
            repo,
            submissions,
            _dir: dir,
        }
    }

    /// A managed login on this host. The probe and the gate both see
    /// `account`; script either one afterwards to model a change.
    fn managed_account(&self, label: &str, pool: u8) -> (String, ProbeAccount) {
        let id = self
            .core
            .managed_accounts
            .create(HarnessId::ClaudeCode, label)
            .unwrap()
            .id;
        let account = ProbeAccount::new([pool; 32], [pool + 100; 32]);
        lock(&self._quota.0.test_managed).insert(id.clone(), Ok(account));
        (id, account)
    }

    fn managed_reading(&self, id: &str, account: ProbeAccount, used: f32) {
        let reading = ProbeReading {
            windows: vec![ScopedUsageWindow {
                label: "Session".into(),
                used_fraction: used,
                ..Default::default()
            }],
            credit_budget_fraction: None,
        };
        lock(&self.managed_script).insert(id.into(), Ok((reading, account)));
    }

    /// The Default login the next claim verifies; the probe is unchanged.
    fn gate_sees_default(&self, account: ProbeAccount) {
        *lock(&self._quota.0.test_accounts) = Some([account; 3]);
    }

    /// The Default login the next probe reads; the gate is unchanged.
    fn probe_reads_default(&self, account: ProbeAccount) {
        *lock(&self.probe_accounts) = [Some(account); 3];
    }

    /// Create a chat and run its create command to the gate.
    async fn submit(
        &self,
        operation: &str,
        prompt: &str,
        account: Option<&str>,
    ) -> CreateChatForWorkItemReply {
        let reply = self
            .create(&Self::args_on(operation, prompt, account))
            .await
            .unwrap();
        self.drain(&reply.chat_id).await;
        reply
    }

    fn gate(&self) -> TurnGate {
        let root = self._dir.path();
        TurnGate {
            service: self._quota.clone(),
            accounts: AgentAccounts::new(crate::agent_accounts::AgentAccountsConfig {
                data_dir: root.join("gate-data"),
                claude_config_dir: root.join("gate-claude"),
                claude_config_file: root.join("gate-claude/.claude.json"),
                codex_home: root.join("gate-codex"),
                cursor_sdk_auth_file: root.join("gate-cursor.json"),
            }),
            store_root: self.core.workspace.store_root().to_path_buf(),
            store: self.core.doc_host.quota_store(),
            managed: Some(self.core.managed_accounts.clone()),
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
        let polled = self._quota.poll_sources(&self.broker);
        self._quota.notify_fresh_headroom(&self.broker, polled);
    }

    fn args(operation: &str, prompt: &str) -> Value {
        Self::args_on(operation, prompt, None)
    }

    fn args_on(operation: &str, prompt: &str, account_id: Option<&str>) -> Value {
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
            account_id: account_id.map(str::to_owned),
            standing_role: None,
            launch_role: None,
        })
        .unwrap()
    }

    /// A `Run` another device issued for a chat on this host.
    fn relayed_run(&self, id: &str, prompt: &str) -> mast_doc::SessionCommandEntry {
        mast_doc::SessionCommandEntry {
            id: id.into(),
            payload: mast_doc::SessionCommandPayload::Run {
                request: RunRequest {
                    origin: Default::default(),
                    scheduled_task: None,
                    scheduled_notion_writes: None,
                    approval_rules: false,
                    prompt: prompt.into(),
                    harness: Some(HarnessId::ClaudeCode),
                    model: None,
                    reasoning: None,
                    model_options: Default::default(),
                    cwd: self.repo.to_string_lossy().into_owned(),
                    sandbox: SandboxLevel::WorkspaceWrite,
                    auto_approve: false,
                    attachments: Vec::new(),
                    worktree: None,
                    resume: None,
                    fork_from: None,
                    instructions: None,
                },
                message_id: format!("{id}-message"),
            },
            issued_by: "other-device".into(),
            issued_at: crate::now_ms(),
            based_on: None,
            expires_at: None,
            status: SessionCommandStatus::Pending,
            resolution: None,
            source_chat_id: None,
        }
    }

    /// Deliver a command through the host side of `RELAY_COMMAND`.
    async fn relay(&self, chat: &str, entry: &mast_doc::SessionCommandEntry) -> Value {
        self.client
            .call(
                methods::RELAY_COMMAND,
                json!({"chatId": chat, "entry": entry}),
            )
            .await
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

    /// Read the current windows and wake held work until `prompt` starts. The
    /// fixture's own poll skips a source a background poll is still reading
    /// (perhaps from before the windows changed), and on the frozen clock a
    /// source that poll just read is not due again, so nothing else would wake.
    async fn poll_until_start(&self, prompt: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while self.starts(prompt).is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "no fake harness submission for {prompt:?} once every window had room"
            );
            self.broker.set_orchestration_active(true);
            self.broker.poll_source_now(Provider::ClaudeCode, &Source::Default);
            self._quota.notify_fresh_headroom(&self.broker, vec![(Provider::ClaudeCode, Source::Default)]);
            let _ = tokio::time::timeout(Duration::from_millis(200), self.submissions.changed.notified()).await;
        }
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

    /// The dispatch that wrote a held verdict stays registered as a run until
    /// it unwinds, and a registered run keeps quota polling active. Wait for
    /// that before checking what a later change leaves active.
    async fn wait_for_held_unwind(&self, chat_id: &str) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.core.sessions.has_live_run(chat_id) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the held dispatch on {chat_id} did not unwind"));
    }

    /// The turn's own reservation, once a title turn's brief one is released.
    async fn wait_for_reservation(&self, expected: f64) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.reservation_fraction() != expected {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "reservation stayed at {}, not {expected}",
                self.reservation_fraction()
            )
        });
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

    lock(&fixture.readings)[Provider::ClaudeCode as usize] = Err(ProbeError::Incomplete(None));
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
async fn a_worker_launch_reserves_the_sized_cost_of_a_worker_turn() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    *lock(&fixture._quota.0.test_flat_cost) = None;
    fixture.reading(Provider::ClaudeCode, 0.10);
    fixture.poll();
    let prompt = "quota fixture sized worker";
    let reply = fixture.create(&Fixture::args("sized-worker", prompt)).await.unwrap();
    fixture.drain(&reply.chat_id).await;
    fixture.wait_for_start(prompt).await;
    // A worker turn's sized cost, a fraction of the old flat 2%: one Claude
    // worker turn is 0.54 of Sonnet-equivalent spend against 730 per 5 hours,
    // times the model's factor (Haiku 0.074 up to Fable 7.6).
    tokio::time::timeout(Duration::from_secs(10), async {
        while fixture.reservation_fraction() == 0.0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the worker turn is reserved");
    let reserved = fixture.reservation_fraction();
    let factor = reserved * 730.0 / 0.54;
    assert!((0.05..8.0).contains(&factor), "reserved {reserved}");
    assert!(reserved < 0.02, "reserved {reserved}, the flat cost");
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
    let receipt = fixture
        .wait_for_verdict(held["commandId"].as_str().unwrap(), "capped")
        .await;
    assert_eq!(receipt["provider"], "claude");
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

    fixture.windows(
        Provider::ClaudeCode,
        &[
            ("Session", 0.03, Some(next_reset)),
            ("Week", 0.10, Some(week)),
        ],
    );
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll_until_start(prompt).await;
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
    fixture.wait_for_reservation(0.02).await;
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

/// A queued message held at the cap stays in the queue while ordinary drain triggers come and
/// go (they used to take it out and put it back, flashing the queue), and the quota waker still
/// delivers it once when headroom returns.
#[tokio::test]
async fn a_quota_held_queue_head_is_left_alone_until_headroom_returns() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    fixture.reading(Provider::ClaudeCode, 0.30);
    let chat = fixture
        .create(&Fixture::args("held-queue-chat", "quota fixture queue first"))
        .await
        .unwrap()
        .chat_id;
    fixture.wait_for_first_completion(&chat).await;
    fixture.reading(Provider::ClaudeCode, 0.85);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    let host = &fixture.core.doc_host;
    let text = "quota fixture held queue row";
    host.queue_user_message(&chat, Some("q1"), text, Vec::new(), true, None)
        .await
        .unwrap();
    let handle = host.open(&chat).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while handle
            .doc()
            .read_entries()
            .unwrap()
            .iter()
            .all(|entry| entry.id != "provider-quota-hold:q1")
        {
            host.drain_queue(&handle).await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the capped queue head records a hold notice");
    let revision = || handle.doc().read_queue().unwrap();
    assert_eq!(revision().len(), 1);
    // Plain drains leave the held head alone: no take, so no new attempt or notice.
    let before = fixture.broker.reservations_issued();
    for _ in 0..3 {
        host.drain_queue(&handle).await;
    }
    assert_eq!(revision().len(), 1);
    assert_eq!(fixture.broker.reservations_issued(), before);
    assert!(fixture.starts(text).is_empty());

    fixture.reading(Provider::ClaudeCode, 0.30);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    fixture.wait_for_start(text).await;
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn direct_branch_review_uses_the_same_quota_hold_and_resumes_once() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let repo = fixture._dir.path().join("repo");
    let git = |args: &[&str]| {
        let output = mast_harness::git_command()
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

#[tokio::test]
async fn different_logins_on_one_host_keep_separate_budgets() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let (id, account) = fixture.managed_account("Work", 9);
    fixture.reading(Provider::ClaudeCode, 0.84);
    fixture.managed_reading(&id, account, 0.30);
    let default_prompt = "quota fixture default login turn";
    let managed_prompt = "quota fixture managed login turn";

    let held = fixture.submit("default-login", default_prompt, None).await;
    let started = fixture
        .submit("managed-login", managed_prompt, Some(&id))
        .await;
    fixture.wait_for_start(managed_prompt).await;

    let receipt = fixture.wait_for_verdict(&held.command_id, "capped").await;
    assert_eq!(receipt["source"], "default");
    assert!(fixture.starts(default_prompt).is_empty());
    let receipt = fixture.receipt(&started.command_id);
    assert_eq!(receipt["admission"]["verdict"], "reserved");
    assert_eq!(receipt["source"], format!("managed:{id}"));
    assert_eq!(receipt["login"], "Work");
    assert_eq!(fixture.broker.reservations_issued(), 1);
    assert_eq!(
        fixture.reservation_fraction(),
        0.0,
        "the managed turn reserved against its own pool, not the Default login's"
    );
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn an_account_switch_needs_a_fresh_reading_and_leaves_old_reservations_behind() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    fixture.reading(Provider::ClaudeCode, 0.82);
    let before = "quota fixture before the switch";
    fixture.submit("before-switch", before, None).await;
    fixture.wait_for_start(before).await;
    assert_eq!(fixture.reservation_fraction(), 0.02);

    // The login changes. The last reading still belongs to the old one.
    let new_login = ProbeAccount::new([40; 32], [41; 32]);
    fixture.gate_sees_default(new_login);
    let after = "quota fixture after the switch";
    let held = fixture.submit("after-switch", after, None).await;
    fixture
        .wait_for_verdict(&held.command_id, "account_mismatch")
        .await;
    assert!(fixture.starts(after).is_empty());

    // A fresh reading from the new login admits it, once, and the old
    // login's reservation does not count against the new pool.
    fixture.probe_reads_default(new_login);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    fixture.wait_for_start(after).await;
    assert_eq!(fixture.starts(after), [HarnessId::ClaudeCode]);
    assert_eq!(fixture.reservation_fraction(), 0.02);
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn a_saved_disconnected_peer_does_not_change_local_admission() {
    let fixture = Fixture::with_saved_peers(
        ProviderQuotaPolicy::PinnedFreeze,
        &[crate::peer_outbound::SavedPeer {
            name: "offline".into(),
            url: "ws://127.0.0.1:9".into(),
            token: "unused".into(),
        }],
    )
    .await;
    // The engine started with the peer saved, and its peer loop dials it.
    let peer_state = || {
        crate::peer_outbound::load_status(&fixture.data_dir)
            .get("offline")
            .map(|status| status.state.clone())
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        while peer_state().as_deref() != Some("unreachable") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the saved peer is dialed and found unreachable");

    fixture.reading(Provider::ClaudeCode, 0.30);
    let prompt = "quota fixture with a saved peer";
    let reply = fixture.submit("saved-peer", prompt, None).await;
    fixture.wait_for_start(prompt).await;
    assert_eq!(fixture.starts(prompt), [HarnessId::ClaudeCode]);
    assert_eq!(
        fixture.receipt(&reply.command_id)["admission"]["verdict"],
        "reserved"
    );
    assert_eq!(fixture.broker.reservations_issued(), 1);
    assert_eq!(peer_state().as_deref(), Some("unreachable"));
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn work_relayed_from_another_device_is_held_and_admitted_once_by_the_local_gate() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    fixture.reading(Provider::ClaudeCode, 0.30);
    let base = "quota fixture relay base";
    let chat = fixture
        .create(&Fixture::args("relay-base", base))
        .await
        .unwrap()
        .chat_id;
    fixture.wait_for_start(base).await;
    fixture.wait_for_first_completion(&chat).await;
    assert_eq!(fixture.broker.reservations_issued(), 1);

    // Another device sends a turn for this chat over the relay. It runs here,
    // under this host's own reading, which is capped.
    fixture.reading(Provider::ClaudeCode, 0.90);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    let prompt = "quota fixture issued by another device";
    let entry = fixture.relayed_run("relayed-run", prompt);
    let reply = fixture.relay(&chat, &entry).await;
    assert_eq!(reply["outcome"], "held");
    let receipt = fixture.wait_for_verdict("relayed-run", "capped").await;
    assert_eq!(receipt["source"], "default");
    assert!(fixture.starts(prompt).is_empty());
    assert_eq!(fixture.broker.reservations_issued(), 1);

    // The sender retries the same entry. It stays held; it is not a duplicate.
    assert_eq!(fixture.relay(&chat, &entry).await["outcome"], "held");
    assert_eq!(fixture.broker.reservations_issued(), 1);

    // Headroom returns: the held turn starts once under the local gate.
    fixture.reading(Provider::ClaudeCode, 0.30);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    fixture.wait_for_start(prompt).await;
    assert_eq!(fixture.relay(&chat, &entry).await["outcome"], "duplicate");
    fixture.drain(&chat).await;
    assert_eq!(fixture.starts(prompt), [HarnessId::ClaudeCode]);
    assert_eq!(fixture.broker.reservations_issued(), 2);
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn an_unverifiable_managed_login_holds_without_starting() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let (id, account) = fixture.managed_account("Work", 9);
    fixture.managed_reading(&id, account, 0.10);
    lock(&fixture._quota.0.test_managed).insert(
        id.clone(),
        Err(ProbeError::Unavailable("could not verify".into())),
    );
    let prompt = "quota fixture unverifiable login";
    let held = fixture.submit("unverifiable", prompt, Some(&id)).await;
    let receipt = fixture
        .wait_for_verdict(&held.command_id, "account_unverified")
        .await;
    assert_eq!(receipt["login"], "Work");
    assert!(fixture.starts(prompt).is_empty());
    assert_eq!(fixture.broker.reservations_issued(), 0);
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn a_held_managed_turn_wakes_after_its_reset_past_the_idle_aging_window() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let (id, account) = fixture.managed_account("Work", 9);
    let aging = Duration::from_secs(90 * (IDLE_SOURCE_INTERVALS as u64 + 1));
    let reset = fixture.clock.now() + chrono::Duration::from_std(aging * 2).unwrap();
    lock(&fixture.managed_script).insert(
        id.clone(),
        Ok((
            ProbeReading {
                windows: vec![ScopedUsageWindow {
                    label: "Session".into(),
                    used_fraction: 0.95,
                    resets_at: Some(reset),
                    ..Default::default()
                }],
                credit_budget_fraction: None,
            },
            account,
        )),
    );
    let prompt = "quota fixture held past the aging window";
    let held = fixture.submit("held-managed", prompt, Some(&id)).await;
    fixture.wait_for_verdict(&held.command_id, "capped").await;
    assert!(fixture.starts(prompt).is_empty());

    // The hold outlasts the idle window: nothing claims the source again,
    // but the held turn keeps it in the poll set.
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    fixture.clock.advance(aging);
    fixture.poll();
    assert!(fixture.starts(prompt).is_empty(), "still before the reset");
    assert!(
        fixture
            .broker
            .source_outcome(Provider::ClaudeCode, &Source::Managed(id.clone()))
            .is_some(),
        "the held source is still being probed"
    );

    // The window resets and the login reads fresh headroom.
    fixture.managed_reading(&id, account, 0.05);
    fixture.clock.advance(aging);
    fixture.poll();
    fixture.wait_for_start(prompt).await;
    assert_eq!(fixture.starts(prompt), [HarnessId::ClaudeCode]);
    assert_eq!(fixture.broker.reservations_issued(), 1);
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn an_expired_token_holds_with_its_own_reason_and_wakes_after_a_fresh_probe() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let (id, account) = fixture.managed_account("Work", 9);
    lock(&fixture.managed_script).insert(id.clone(), Err(ProbeError::TokenExpired));
    let prompt = "quota fixture expired token";
    let held = fixture.submit("expired-token", prompt, Some(&id)).await;
    let receipt = fixture
        .wait_for_verdict(&held.command_id, "token_expired")
        .await;
    assert_eq!(receipt["login"], "Work");
    assert_eq!(receipt["source"], format!("managed:{id}"));
    assert_eq!(receipt["admission"]["probe_outcome"], "tokenExpired");
    assert!(
        receipt["recovery"]
            .as_str()
            .is_some_and(|step| step.contains("Sign in"))
    );
    let text = receipt.to_string();
    assert!(
        !text.contains('@') && !text.to_lowercase().contains("accesstoken"),
        "{text}"
    );
    assert!(fixture.starts(prompt).is_empty());
    assert_eq!(fixture.broker.reservations_issued(), 0);

    // The login is signed in again; the next successful probe wakes the hold.
    fixture.managed_reading(&id, account, 0.30);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    fixture.wait_for_start(prompt).await;
    assert_eq!(fixture.starts(prompt), [HarnessId::ClaudeCode]);
    assert_eq!(fixture.broker.reservations_issued(), 1);
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn an_overridden_claim_starts_a_capped_provider_without_a_reservation() {
    let fixture = Fixture::new(ProviderQuotaPolicy::BalancedFailover).await;
    fixture.reading(Provider::ClaudeCode, 0.99);
    fixture.reading(Provider::Codex, 0.10);
    fixture.poll();
    let gate = fixture.gate();
    let attempt = |id| SubmissionAttempt {
        attempt_id: id,
        operation_id: id,
        chat_id: "override-chat",
        command_id: None,
        origin: mast_proto::TurnOrigin::Agent,
        job: crate::quota_costs::TurnKind::Worker,
    };
    // Without the override the capped provider holds the turn.
    let held = gate.claim(attempt("no-override"), HarnessId::ClaudeCode, None, None, None, None).await;
    assert!(matches!(held, Err(EngineError::QuotaHeld(_))));
    // Under the override it starts, takes no reservation, and records why.
    let started = gate
        .claim_scoped(attempt("override"), HarnessId::ClaudeCode, None, None, None, None, true)
        .await
        .unwrap();
    assert!(started.is_none());
    assert_eq!(fixture.receipt("override")["verdict"], "overridden");
    assert_eq!(fixture.broker.reservations_issued(), 0);
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn an_overridden_chat_is_admitted_and_the_providers_own_error_reaches_it_unchanged() {
    let fixture = Fixture::new(ProviderQuotaPolicy::BalancedFailover).await;
    // Claude is past every cap, so without the override this turn is held.
    fixture.reading(Provider::ClaudeCode, 0.99);
    fixture.poll();
    let mut settings = crate::quota_settings::QuotaSettings::default();
    settings.overrides.push(crate::quota_settings::QuotaOverride {
        scope: crate::quota_settings::OverrideScope::Space { space_id: "quota-space".into() },
        until: None,
    });
    crate::quota_settings::save(&fixture.core.workspace.store_root(), &settings).unwrap();

    let mut states = fixture.core.sessions.watch_sessions();
    // The harness answers this prompt with its own startup error.
    let reply = fixture
        .create(&Fixture::args("override-error", "quota fixture manual retry"))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if states.borrow_and_update().iter().any(|session| {
                session.chat_id == reply.chat_id
                    && session.status == mast_proto::SessionStatus::Errored
            }) {
                break;
            }
            states.changed().await.unwrap();
        }
    })
    .await
    .expect("the provider's error ends the turn");
    // The turn reached the provider: no quota hold, no reservation.
    assert_eq!(fixture.starts("quota fixture manual retry"), [HarnessId::ClaudeCode]);
    assert_eq!(fixture.broker.reservations_issued(), 0);
    let handle = fixture.core.doc_host.open(&reply.chat_id).unwrap();
    let errors: Vec<String> = handle
        .doc()
        .read_entries()
        .unwrap()
        .into_iter()
        .flat_map(|entry| entry.parts)
        .filter_map(|part| match part {
            mast_doc::MessagePart::Error { .. } => Some(format!("{part:?}")),
            _ => None,
        })
        .collect();
    assert!(
        errors.iter().any(|e| e.contains("synthetic startup error")),
        "the provider's error is passed through: {errors:?}"
    );
    assert!(!errors.iter().any(|e| e.to_lowercase().contains("quota")), "{errors:?}");
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn an_overridden_launch_is_never_rerouted_off_its_capped_provider() {
    let fixture = Fixture::new(ProviderQuotaPolicy::BalancedFailover).await;
    fixture.reading(Provider::ClaudeCode, 0.99);
    fixture.reading(Provider::Codex, 0.10);
    fixture.poll();
    let gate = fixture.gate();
    let admit = |overridden| {
        fixture._quota.admit_launch(
            &gate.accounts,
            None,
            gate.store_root.clone(),
            HarnessId::ClaudeCode,
            None,
            true,
            &[Provider::ClaudeCode, Provider::Codex],
            overridden,
        )
    };
    let (quota, reservation) = admit(true).await;
    assert!(matches!(quota, LaunchQuota::Proceed) && reservation.is_none());
    assert_eq!(fixture.broker.reservations_issued(), 0);
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn a_claimed_user_message_that_was_not_sent_is_kept_for_its_retry() {
    let fixture = Fixture::new(ProviderQuotaPolicy::BalancedFailover).await;
    fixture.reading(Provider::ClaudeCode, 0.99);
    fixture.poll();
    let gate = fixture.gate();
    let attempt = || SubmissionAttempt {
        attempt_id: "kept-message",
        operation_id: "kept-message",
        chat_id: "kept-chat",
        command_id: None,
        origin: mast_proto::TurnOrigin::User,
        job: crate::quota_costs::TurnKind::UserMessage,
    };
    // Over the cap a user message is sent anyway, and its attempt is claimed.
    gate.claim(attempt(), HarnessId::ClaudeCode, None, None, None, None)
        .await
        .expect("a user message over the cap is sent anyway");
    // Claiming it again reads as a replay, which drops the message. So a send
    // that returned before delivering it keeps the claim for the retry.
    let again = gate.claim(attempt(), HarnessId::ClaudeCode, None, None, None, None).await;
    assert!(matches!(again, Err(EngineError::QuotaAlreadyClaimed)));
    let sessions = &fixture.core.sessions;
    sessions.keep_undelivered_claim("kept-message");
    assert!(sessions.take_undelivered_claim("kept-message"));
    assert!(!sessions.take_undelivered_claim("kept-message"), "the retry consumes it once");
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn a_capped_pinned_reviewer_is_held_by_the_gate_and_not_rerouted() {
    let fixture = Fixture::new(ProviderQuotaPolicy::BalancedFailover).await;
    // Claude is past its hard cap while Codex has plenty of room.
    fixture.reading(Provider::ClaudeCode, 0.95);
    fixture.reading(Provider::Codex, 0.10);
    fixture.poll();
    let gate = fixture.gate();
    let attempt = SubmissionAttempt {
        attempt_id: "pinned-reviewer",
        operation_id: "pinned-reviewer",
        chat_id: "pinned-reviewer-chat",
        command_id: None,
        origin: mast_proto::TurnOrigin::Agent,
        job: crate::quota_costs::TurnKind::Worker,
    };
    // The reviewer is pinned to Claude: the gate holds it, and no reservation
    // is taken on Codex's room instead.
    let held = gate.claim(attempt, HarnessId::ClaudeCode, None, None, None, None).await;
    assert!(matches!(held, Err(EngineError::QuotaHeld(_))));
    assert_eq!(fixture.receipt("pinned-reviewer")["admission"]["verdict"], "capped");
    assert_eq!(fixture.broker.reservations_issued(), 0);
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn a_warm_steer_after_a_mid_run_token_refresh_admits_on_the_same_pool_only() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    fixture.reading(Provider::ClaudeCode, 0.30);
    let before = ProbeAccount::new([7; 32], [1; 32]);
    fixture.gate_sees_default(before);
    fixture.probe_reads_default(before);
    let gate = fixture.gate();
    fn attempt(id: &str) -> SubmissionAttempt<'_> {
        SubmissionAttempt {
            attempt_id: id,
            operation_id: id,
            chat_id: "warm-chat",
            command_id: None,
            origin: mast_proto::TurnOrigin::Agent,
            job: crate::quota_costs::TurnKind::Worker,
        }
    }
    let started = gate
        .claim(attempt("warm-1"), HarnessId::ClaudeCode, None, None, None, None)
        .await
        .unwrap()
        .expect("the first turn is admitted");
    assert!(started.account == before);
    started.release();

    // The running CLI refreshed its token: same pool, new generation.
    let after = ProbeAccount::new([7; 32], [2; 32]);
    fixture.gate_sees_default(after);
    fixture.probe_reads_default(after);
    let steer = gate
        .claim(
            attempt("warm-2"),
            HarnessId::ClaudeCode,
            None,
            None,
            Some(before),
            None,
        )
        .await
        .unwrap()
        .expect("a warm steer on the same pool is admitted");
    assert!(steer.account == after);
    steer.release();

    // A different pool is not the run's login.
    fixture.gate_sees_default(ProbeAccount::new([8; 32], [3; 32]));
    let held = gate
        .claim(
            attempt("warm-3"),
            HarnessId::ClaudeCode,
            None,
            None,
            Some(before),
            None,
        )
        .await;
    assert!(matches!(held, Err(EngineError::QuotaHeld(_))));
    assert_eq!(
        fixture.receipt("warm-3")["admission"]["verdict"],
        "account_mismatch"
    );
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn a_re_login_to_a_new_pool_wakes_the_hold() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let (id, old) = fixture.managed_account("Work", 9);
    fixture.managed_reading(&id, old, 0.30);
    let first = "quota fixture before the re-login";
    fixture.submit("before-relogin", first, Some(&id)).await;
    fixture.wait_for_start(first).await;

    // The login now belongs to another account; its probe still reports the old one.
    let new = ProbeAccount::new([10; 32], [110; 32]);
    lock(&fixture._quota.0.test_managed).insert(id.clone(), Ok(new));
    let prompt = "quota fixture after the re-login";
    let held = fixture.submit("after-relogin", prompt, Some(&id)).await;
    fixture
        .wait_for_verdict(&held.command_id, "account_mismatch")
        .await;
    assert!(fixture.starts(prompt).is_empty());

    fixture.managed_reading(&id, new, 0.30);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    fixture.wait_for_start(prompt).await;
    assert_eq!(fixture.starts(prompt), [HarnessId::ClaudeCode]);
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn a_keychain_error_or_a_removed_account_holds_with_its_own_reason() {
    for (script, verdict) in [
        (ProbeError::KeychainUnreadable, "keychain_unreadable"),
        (ProbeError::AccountRemoved, "account_removed"),
    ] {
        let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
        let (id, account) = fixture.managed_account("Work", 9);
        fixture.managed_reading(&id, account, 0.10);
        lock(&fixture._quota.0.test_managed).insert(id.clone(), Err(script));
        let prompt = format!("quota fixture {verdict}");
        let held = fixture.submit(verdict, &prompt, Some(&id)).await;
        let receipt = fixture.wait_for_verdict(&held.command_id, verdict).await;
        assert_eq!(receipt["login"], "Work");
        assert!(receipt["recovery"].as_str().is_some());
        assert!(fixture.starts(&prompt).is_empty());
        assert_eq!(fixture.broker.reservations_issued(), 0);
        fixture.core.shutdown().await;
    }
}

#[tokio::test]
async fn a_changed_pin_holds_and_names_the_login() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let (id, account) = fixture.managed_account("Work", 9);
    fixture.managed_reading(&id, account, 0.10);
    let held = fixture
        .gate()
        .claim(
            SubmissionAttempt {
                attempt_id: "pin-1",
                operation_id: "pin-1",
                chat_id: "unpinned-chat",
                command_id: None,
                origin: mast_proto::TurnOrigin::Agent,
                job: crate::quota_costs::TurnKind::Worker,
            },
            HarnessId::ClaudeCode,
            None,
            Some(&id),
            None,
            None,
        )
        .await;
    let Err(EngineError::QuotaHeld(message)) = held else {
        panic!("the claim must hold");
    };
    assert!(message.contains("Work"), "{message}");
    assert_eq!(
        fixture.receipt("pin-1")["admission"]["verdict"],
        "pin_cleared"
    );
    assert_eq!(fixture.broker.reservations_issued(), 0);
    fixture.core.shutdown().await;
}

fn plain_attempt(id: &str) -> SubmissionAttempt<'_> {
    SubmissionAttempt {
        attempt_id: id,
        operation_id: id,
        chat_id: "untracked-chat",
        command_id: None,
        origin: mast_proto::TurnOrigin::Agent,
        job: crate::quota_costs::TurnKind::Worker,
    }
}

#[tokio::test]
async fn team_seat_admission_requires_verified_identity_and_checks_model_windows() {
    use crate::agent_accounts::claude_profile_quota_account;

    let fixture = Fixture::new(ProviderQuotaPolicy::BalancedFailover).await;
    let provider = Provider::ClaudeCode;
    let harness = HarnessId::ClaudeCode;
    let sonnet = Some("claude-sonnet-5-5");
    let mut profile = json!({
        "organization": {"uuid": "8c1bdfdc-5ca8-4378-9376-d0be07b2aada", "organization_type": "claude_team"},
        "account": {"uuid": "741e2d08-eae4-40c1-bc4b-415edc19371f"}
    });
    let generation = [7; 32];
    let verified = claude_profile_quota_account(&profile, generation).unwrap();
    fixture.gate_sees_default(verified);
    profile["account"] = json!({});
    lock(&fixture.probe_accounts)[provider as usize] = claude_profile_quota_account(&profile, generation);
    lock(&fixture.readings)[provider as usize] = Ok(ProbeReading {
        windows: vec![
            ScopedUsageWindow { label: "Session".into(), used_fraction: 0.0, ..Default::default() },
            ScopedUsageWindow { label: "Week".into(), used_fraction: 0.09, ..Default::default() },
            ScopedUsageWindow {
                label: "Opus Week".into(),
                used_fraction: 0.99,
                scope: mast_proto::UsageWindowScope::ModelFamily("Opus".into()),
                ..Default::default()
            },
        ],
        credit_budget_fraction: None,
    });
    fixture.poll();
    let gate = fixture.gate();
    let attempt = || plain_attempt("team-sonnet");
    let held = gate.claim(attempt(), harness, sonnet, None, None, None).await;
    assert!(matches!(held, Err(EngineError::QuotaHeld(_))));
    let receipt = fixture.receipt("team-sonnet");
    assert_eq!(receipt["admission"]["probe_outcome"], "ok");
    assert_eq!(receipt["admission"]["verdict"], "account_mismatch");
    assert!(receipt["admission"]["reservation"].is_null());
    assert_eq!(fixture.broker.reservations_issued(), 0);

    lock(&fixture.probe_accounts)[provider as usize] = Some(verified);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    let permit = gate.claim(attempt(), harness, sonnet, None, None, None).await.unwrap().unwrap();
    let admitted = fixture.receipt("team-sonnet");
    assert_eq!(admitted["admission"]["verdict"], "reserved");
    assert_eq!(admitted["source"], "default");
    assert_eq!(admitted["admission"]["account_matched"], true);
    let cap = admitted["admission"]["cap"].as_f64().unwrap();
    assert!((cap - 0.85).abs() < 1e-6);
    let opus = gate.claim(plain_attempt("team-opus"), harness, Some("claude-opus-5-5"), None, None, None).await;
    assert!(matches!(opus, Err(EngineError::QuotaHeld(_))));
    let capped = fixture.receipt("team-opus");
    assert_eq!(capped["admission"]["verdict"], "capped");
    assert_eq!(capped["admission"]["cap"], admitted["admission"]["cap"]);
    assert_eq!(fixture.broker.reservations_issued(), 1);
    drop(permit);
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn a_harness_with_no_quota_provider_starts_once_with_an_untracked_receipt() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let gate = fixture.gate();
    // Every provider read fails, which must not matter for these harnesses.
    for (index, harness_id) in [
        HarnessId::Cursor,
        HarnessId::Grok,
        HarnessId::Pi,
        HarnessId::Opencode,
        HarnessId::Devin,
        HarnessId::Hermes,
    ]
    .into_iter()
    .enumerate()
    {
        assert!(provider_untracked(harness_id));
        let attempt = format!("untracked-{index}");
        let permit = gate
            .claim(plain_attempt(&attempt), harness_id, None, None, None, None)
            .await
            .expect("a harness with no quota provider is not held");
        assert!(permit.is_none());
        let receipt = fixture.receipt(&attempt);
        assert_eq!(receipt["verdict"], "provider_untracked");
        assert!(receipt["provider"].is_null());
        assert!(receipt.get("source").is_none() && receipt.get("login").is_none());
        // The claim is durable: a replay is not a second start.
        let replay = gate
            .claim(plain_attempt(&attempt), harness_id, None, None, None, None)
            .await;
        assert!(matches!(replay, Err(EngineError::QuotaAlreadyClaimed)));
    }
    assert_eq!(fixture.broker.reservations_issued(), 0);
    let store = fixture.core.doc_host.quota_store();
    assert!(!store.has_held_quota_attempts().unwrap());
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn only_a_static_lack_of_a_provider_is_exempt() {
    // Claude, Codex, and Antigravity always have a provider, and a read never exempts them.
    for harness_id in [
        HarnessId::ClaudeCode,
        HarnessId::Codex,
        HarnessId::Antigravity,
        HarnessId::Mock,
    ] {
        assert!(!provider_untracked(harness_id), "{harness_id:?}");
    }
}

#[tokio::test]
async fn a_claude_or_codex_probe_error_still_holds_and_a_title_is_deferred() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let gate = fixture.gate();
    for (index, (harness_id, provider)) in [
        (HarnessId::ClaudeCode, Provider::ClaudeCode),
        (HarnessId::Codex, Provider::Codex),
        (HarnessId::Antigravity, Provider::Antigravity),
    ]
    .into_iter()
    .enumerate()
    {
        lock(&fixture.readings)[provider as usize] =
            Err(ProbeError::Unavailable("fixture: probe failed".into()));
        let attempt = format!("probe-error-{index}");
        let held = gate
            .claim(plain_attempt(&attempt), harness_id, None, None, None, None)
            .await;
        assert!(
            matches!(held, Err(EngineError::QuotaHeld(_))),
            "{harness_id:?}"
        );
        let receipt = fixture.receipt(&attempt);
        assert_ne!(receipt["admission"]["verdict"], "provider_untracked");
        assert_ne!(receipt["verdict"], "provider_untracked");
        assert!(
            gate.admit_optional(harness_id, None, None, None)
                .await
                .is_err()
        );
    }
    assert_eq!(fixture.broker.reservations_issued(), 0);
    fixture.core.shutdown().await;
}

/// Polling stays alive while a hold or any run is live: a run of the chat's own
/// (its title turn) can still be finishing on a loaded host, so wait for it.
/// A hold that was not dropped keeps this true, which fails the wait.
async fn wait_for_no_activity(activity: &crate::quota_probes::Activity) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while activity() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("polling activity outlived the hold and every run");
}

async fn assert_polling_stops_after_hold(fixture: &Fixture) {
    let store = fixture.core.doc_host.quota_store();
    let activity = fixture.core.sessions.quota_activity(store.clone());
    // This first poll must discard the hold. A run winding down can still
    // independently keep polling active until it leaves the sessions table.
    let active = activity();
    assert!(!held_attempts(fixture));
    assert!(store.quota_held_sources().unwrap().is_empty());
    assert!(store.quota_held_chats(None).unwrap().is_empty());

    if active {
        tokio::time::timeout(Duration::from_secs(10), async {
            while activity() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("polling activity outlived the hold and every run");
    }
}

fn held_attempts(fixture: &Fixture) -> bool {
    fixture
        .core
        .doc_host
        .quota_store()
        .has_held_quota_attempts()
        .unwrap()
}

#[tokio::test]
async fn a_cancelled_command_drops_its_hold_and_stops_polling_and_redrain() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let prompt = "quota fixture cancelled while held";
    let held = fixture.submit("cancel-held", prompt, None).await;
    fixture
        .wait_for_verdict(&held.command_id, "reading_missing")
        .await;
    fixture.wait_for_held_unwind(&held.chat_id).await;
    assert!(held_attempts(&fixture));
    let store = fixture.core.doc_host.quota_store();
    assert_eq!(store.quota_held_sources().unwrap().len(), 1);

    let handle = fixture.core.doc_host.open(&held.chat_id).unwrap();
    handle
        .doc()
        .set_command_status(&held.command_id, SessionCommandStatus::Cancelled, None)
        .unwrap();
    assert_polling_stops_after_hold(&fixture).await;

    // Headroom arrives: nothing is left to wake or start.
    fixture.reading(Provider::ClaudeCode, 0.10);
    fixture.poll();
    fixture.drain(&held.chat_id).await;
    assert!(fixture.starts(prompt).is_empty());
    assert_eq!(fixture.broker.reservations_issued(), 0);
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn archiving_a_chat_drops_its_holds() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let held = fixture
        .submit("archive-held", "quota fixture archived while held", None)
        .await;
    fixture
        .wait_for_verdict(&held.command_id, "reading_missing")
        .await;
    assert!(held_attempts(&fixture));

    fixture
        .core
        .workspace
        .set_chat_archived(&held.chat_id, true)
        .unwrap();
    assert_polling_stops_after_hold(&fixture).await;
    fixture.core.shutdown().await;
}

/// Archive the chat holding `prompt`'s command and wait until its hold and
/// polling are gone, then give the provider room.
async fn archive_held(fixture: &Fixture, operation: &str, prompt: &str) -> CreateChatForWorkItemReply {
    let held = fixture.submit(operation, prompt, None).await;
    fixture.wait_for_verdict(&held.command_id, "reading_missing").await;
    fixture.core.workspace.set_chat_archived(&held.chat_id, true).unwrap();
    let activity = fixture.core.sessions.quota_activity(fixture.core.doc_host.quota_store());
    wait_for_no_activity(&activity).await;
    assert!(!held_attempts(fixture));
    fixture.reading(Provider::ClaudeCode, 0.10);
    fixture.poll();
    held
}

fn chat_archived(fixture: &Fixture, chat_id: &str) -> bool {
    fixture.core.workspace.chat(chat_id).unwrap().unwrap().archived
}

#[tokio::test]
async fn a_command_held_when_the_chat_is_archived_runs_once_when_it_is_unarchived() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let prompt = "quota fixture paused by the archive";
    let held = archive_held(&fixture, "archive-pause", prompt).await;

    // Room and a drain do not bring the archived chat back.
    let commands = fixture.drain(&held.chat_id).await;
    let command = commands.iter().find(|command| command.id == held.command_id).unwrap();
    assert_eq!(command.status, SessionCommandStatus::Pending, "the command waits");
    assert!(chat_archived(&fixture, &held.chat_id), "the archive stands");
    assert!(fixture.starts(prompt).is_empty());
    assert!(!held_attempts(&fixture), "a paused command takes no quota hold");

    // Un-archiving runs it, once. The un-archive's drain either starts it or,
    // when the room reading has not landed yet, holds it again; the wake that
    // reading brings reaches only a held command, so a start still shows the
    // un-archive drained the chat.
    fixture.core.workspace.set_chat_archived(&held.chat_id, false).unwrap();
    fixture.poll_until_start(prompt).await;
    fixture.drain(&held.chat_id).await;
    fixture.core.doc_host.kick_drains();
    fixture.drain(&held.chat_id).await;
    assert_eq!(fixture.starts(prompt).len(), 1);
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn a_send_to_a_chat_archived_with_a_held_command_revives_it() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let prompt = "quota fixture archived before a send";
    let held = archive_held(&fixture, "archive-send", prompt).await;

    let later = "quota fixture sent after the archive";
    let request: RunRequest = serde_json::from_value(json!({
        "prompt": later, "model": null, "reasoning": null, "cwd": "/tmp",
        "sandbox": "workspace-write", "resume": null
    }))
    .unwrap();
    fixture
        .core
        .doc_host
        .queue_command_from_sender(
            &held.chat_id,
            "after-archive",
            mast_doc::SessionCommandPayload::Run { request, message_id: "after-archive-message".into() },
            Vec::new(),
            None,
        )
        .unwrap();
    assert!(!chat_archived(&fixture, &held.chat_id), "the send revives the chat");
    // The un-archive watcher, the send's own drain and any other drain race:
    // each command still starts once, the older first.
    fixture.core.doc_host.kick_drains();
    tokio::join!(fixture.drain(&held.chat_id), fixture.drain(&held.chat_id));
    fixture.poll_until_start(prompt).await;
    fixture.poll_until_start(later).await;
    fixture.core.doc_host.kick_drains();
    fixture.drain(&held.chat_id).await;
    assert_eq!(fixture.starts(prompt).len(), 1, "the paused command starts once");
    assert_eq!(fixture.starts(later).len(), 1, "the send starts once");
    let order: Vec<usize> = [prompt, later]
        .iter()
        .map(|p| lock(&fixture.submissions.prompts).iter().position(|(_, sent)| sent.contains(p)).unwrap())
        .collect();
    assert!(order[0] < order[1], "the paused command runs before the send: {order:?}");
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn a_resolved_command_drops_its_hold() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let held = fixture
        .submit("resolve-held", "quota fixture rejected while held", None)
        .await;
    fixture
        .wait_for_verdict(&held.command_id, "reading_missing")
        .await;
    assert!(held_attempts(&fixture));
    let handle = fixture.core.doc_host.open(&held.chat_id).unwrap();
    fixture.core.doc_host.resolve_command(
        &handle,
        &held.command_id,
        SessionCommandStatus::Rejected,
        Some("replaced"),
    );
    assert!(!held_attempts(&fixture));
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn an_attempt_id_reused_for_another_chat_is_a_mismatch_not_a_replay() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let gate = fixture.gate();
    let attempt = |chat_id| SubmissionAttempt {
        attempt_id: "reused-attempt",
        operation_id: "reused-operation",
        chat_id,
        command_id: None,
        origin: mast_proto::TurnOrigin::Agent,
        job: crate::quota_costs::TurnKind::Worker,
    };
    // No reading yet: the first claim holds, and the hold belongs to chat one.
    let first = gate
        .claim(attempt("chat-one"), HarnessId::ClaudeCode, None, None, None, None)
        .await;
    assert!(matches!(first, Err(EngineError::QuotaHeld(_))));
    let held = gate
        .claim(attempt("chat-two"), HarnessId::ClaudeCode, None, None, None, None)
        .await;
    assert!(matches!(held, Err(EngineError::QuotaMismatch)));

    // The same mismatch on the claim path releases what it reserved.
    fixture.reading(Provider::ClaudeCode, 0.10);
    fixture.poll();
    let claimed = gate
        .claim(attempt("chat-two"), HarnessId::ClaudeCode, None, None, None, None)
        .await;
    assert!(matches!(claimed, Err(EngineError::QuotaMismatch)));
    assert_eq!(fixture.reservation_fraction(), 0.0);
    assert!(fixture.starts("").is_empty());
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn a_held_optional_admission_leaves_no_hold_no_reservation_and_no_wake() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    fixture.reading(Provider::ClaudeCode, 0.96);
    let gate = fixture.gate();
    let refused = gate
        .admit_optional(HarnessId::ClaudeCode, None, None, None)
        .await;
    assert!(refused.is_err(), "a title over the cap is deferred");
    assert!(
        !held_attempts(&fixture),
        "a deferral never writes a hold row"
    );
    let store = fixture.core.doc_host.quota_store();
    assert!(store.quota_held_sources().unwrap().is_empty());
    assert!(store.quota_held_chats(None).unwrap().is_empty());
    assert_eq!(fixture.broker.reservations_issued(), 0);

    // Headroom arrives: with nothing held there is nothing to wake.
    fixture.reading(Provider::ClaudeCode, 0.10);
    fixture.poll();
    assert!(store.quota_held_sources().unwrap().is_empty());
    assert!(!held_attempts(&fixture));
    assert_eq!(fixture.broker.reservations_issued(), 0);
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn a_keychain_denial_on_the_default_login_holds_with_its_own_reason() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    fixture.reading(Provider::ClaudeCode, 0.10);
    *lock(&fixture._quota.0.test_default_error) = Some(ProbeError::KeychainUnreadable);
    let prompt = "quota fixture default keychain";
    let held = fixture.submit("default-keychain", prompt, None).await;
    let receipt = fixture
        .wait_for_verdict(&held.command_id, "keychain_unreadable")
        .await;
    assert_eq!(receipt["login"], "Default login");
    assert!(fixture.starts(prompt).is_empty());
    assert_eq!(fixture.broker.reservations_issued(), 0);
    fixture.core.shutdown().await;
}

fn notices(fixture: &Fixture, chat: &str, id: &str) -> Vec<String> {
    let handle = fixture.core.doc_host.open(chat).unwrap();
    handle
        .doc()
        .read_entries()
        .unwrap()
        .into_iter()
        .filter(|entry| entry.id == id)
        .flat_map(|entry| entry.parts)
        .filter_map(|part| match part {
            mast_doc::MessagePart::Text { text, .. } => Some(text),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn an_exempt_harness_turn_writes_one_untracked_notice_into_the_transcript() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    fixture.core.registry.register(Arc::new(RecordingHarness {
        id: HarnessId::Pi,
        submissions: fixture.submissions.clone(),
    }));
    let prompt = "quota fixture untracked notice";
    let mut args = Fixture::args("untracked-notice", prompt);
    args["config"]["harness"] = json!("pi");
    let reply = fixture.create(&args).await.unwrap();
    fixture.drain(&reply.chat_id).await;
    fixture.wait_for_start(prompt).await;
    assert_eq!(fixture.starts(prompt), [HarnessId::Pi]);
    let notice = format!("provider-untracked:{}", reply.command_id);
    assert_eq!(
        notices(&fixture, &reply.chat_id, &notice),
        [
            "Quota is not tracked for Recording test harness; this turn will start without a quota check."
        ]
    );
    assert_eq!(
        fixture.receipt(&reply.command_id)["verdict"],
        "provider_untracked"
    );

    // A replay neither starts the turn again nor writes a second notice.
    fixture.drain(&reply.chat_id).await;
    assert_eq!(notices(&fixture, &reply.chat_id, &notice).len(), 1);
    assert_eq!(fixture.starts(prompt).len(), 1);
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn an_unverifiable_claude_or_codex_login_holds_and_is_never_untracked() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let gate = fixture.gate();
    *lock(&fixture._quota.0.test_default_error) = Some(ProbeError::Unavailable(
        "fixture: the account could not be verified".into(),
    ));
    for (index, (harness_id, provider)) in [
        (HarnessId::ClaudeCode, Provider::ClaudeCode),
        (HarnessId::Codex, Provider::Codex),
        (HarnessId::Antigravity, Provider::Antigravity),
    ]
    .into_iter()
    .enumerate()
    {
        fixture.reading(provider, 0.10);
        let attempt = format!("unverifiable-{index}");
        let held = gate
            .claim(plain_attempt(&attempt), harness_id, None, None, None, None)
            .await;
        assert!(
            matches!(held, Err(EngineError::QuotaHeld(_))),
            "{harness_id:?}"
        );
        let receipt = fixture.receipt(&attempt);
        assert_ne!(receipt["admission"]["verdict"], "provider_untracked");
        assert_ne!(receipt["verdict"], "provider_untracked");
        assert!(held_attempts(&fixture));
    }
    assert_eq!(fixture.broker.reservations_issued(), 0);
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn a_mid_turn_steer_is_marked_processed_before_it_is_delivered() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    fixture.reading(Provider::ClaudeCode, 0.30);
    let steer_seen = Arc::new(Notify::new());
    let proceed = Arc::new(Notify::new());
    fixture.core.registry.register(Arc::new(SteeringHarness {
        id: HarnessId::ClaudeCode,
        steer_seen: steer_seen.clone(),
        proceed: proceed.clone(),
    }));
    let chat = fixture
        .create(&Fixture::args("steer-base", "quota fixture steer base"))
        .await
        .unwrap()
        .chat_id;
    fixture.drain(&chat).await;
    let steer = fixture
        .core
        .doc_host
        .queue_command(
            &chat,
            mast_doc::SessionCommandPayload::Steer {
                prompt: "quota fixture steer".into(),
                message_id: None,
            },
        )
        .unwrap();
    fixture.drain(&chat).await;
    tokio::time::timeout(Duration::from_secs(10), steer_seen.notified())
        .await
        .expect("the live turn receives the steer");
    // The harness has the steer and is paused on it: a crash here replays
    // nothing, because the command was already recorded.
    let store = fixture.core.doc_host.quota_store();
    assert!(store.is_processed(&steer).unwrap());
    proceed.notify_one();
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn retiring_a_held_queue_row_drops_its_hold() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    fixture.reading(Provider::ClaudeCode, 0.30);
    let prompt = "quota fixture retire base";
    let chat = fixture
        .create(&Fixture::args("retire-base", prompt))
        .await
        .unwrap()
        .chat_id;
    fixture.wait_for_start(prompt).await;
    fixture.wait_for_first_completion(&chat).await;
    fixture.reading(Provider::ClaudeCode, 0.96);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();

    let row = fixture
        .core
        .doc_host
        .queue_message(&chat, "quota fixture retired row", Vec::new())
        .unwrap();
    let held = fixture
        .gate()
        .claim(
            SubmissionAttempt {
                attempt_id: &row,
                operation_id: &row,
                chat_id: &chat,
                command_id: None,
                origin: mast_proto::TurnOrigin::Agent,
                job: crate::quota_costs::TurnKind::Worker,
            },
            HarnessId::ClaudeCode,
            None,
            None,
            None,
            None,
        )
        .await;
    assert!(matches!(held, Err(EngineError::QuotaHeld(_))));
    let store = fixture.core.doc_host.quota_store();
    let holds = |store: &mast_sync::DocsStore| {
        store
            .quota_held_attempts()
            .unwrap()
            .into_iter()
            .any(|(attempt, _)| attempt == row)
    };
    assert!(holds(&store));

    let handle = fixture.core.doc_host.open(&chat).unwrap();
    // A delivery attempt may hold the row for a moment; retire it once it is back.
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fixture
            .core
            .doc_host
            .retire_queued_wake_row(&handle, &row)
            .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the queued row is retired");
    assert!(!holds(&store), "the retired row left its hold behind");
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn emptying_a_held_queued_message_drops_its_hold() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    fixture.reading(Provider::ClaudeCode, 0.30);
    let prompt = "quota fixture empty base";
    let chat = fixture
        .create(&Fixture::args("empty-base", prompt))
        .await
        .unwrap()
        .chat_id;
    fixture.wait_for_start(prompt).await;
    fixture.wait_for_first_completion(&chat).await;
    fixture.reading(Provider::ClaudeCode, 0.96);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();

    let row = fixture
        .core
        .doc_host
        .queue_message(&chat, "quota fixture emptied row", Vec::new())
        .unwrap();
    let held = fixture
        .gate()
        .claim(
            SubmissionAttempt {
                attempt_id: &row,
                operation_id: &row,
                chat_id: &chat,
                command_id: None,
                origin: mast_proto::TurnOrigin::Agent,
                job: crate::quota_costs::TurnKind::Worker,
            },
            HarnessId::ClaudeCode,
            None,
            None,
            None,
            None,
        )
        .await;
    assert!(matches!(held, Err(EngineError::QuotaHeld(_))));
    let store = fixture.core.doc_host.quota_store();
    assert!(store.has_held_quota_attempts().unwrap());

    let handle = fixture.core.doc_host.open(&chat).unwrap();
    let _drain = handle.drain_lock.lock().await;
    assert!(
        fixture
            .core
            .doc_host
            .update_queued_message_locked(&handle, &row, "  ")
            .unwrap()
    );
    assert!(
        !store.has_held_quota_attempts().unwrap(),
        "the emptied message left its hold behind"
    );
    drop(_drain);
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn finishing_a_queue_edit_with_blank_text_or_discard_drops_the_hold() {
    use crate::doc_host::{BeginQueueEditOutcome, FinishQueueEditAction, queue_text_hash};
    for discard in [false, true] {
        let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
        fixture.reading(Provider::ClaudeCode, 0.30);
        let prompt = "quota fixture finish base";
        let chat = fixture
            .create(&Fixture::args("finish-base", prompt))
            .await
            .unwrap()
            .chat_id;
        fixture.wait_for_start(prompt).await;
        fixture.wait_for_first_completion(&chat).await;
        fixture.reading(Provider::ClaudeCode, 0.96);
        fixture.clock.advance(Duration::from_secs(90));
        fixture.poll();

        let row = fixture
            .core
            .doc_host
            .queue_message(&chat, "quota fixture finished row", Vec::new())
            .unwrap();
        let held = fixture
            .gate()
            .claim(
                SubmissionAttempt {
                    attempt_id: &row,
                    operation_id: &row,
                    chat_id: &chat,
                    command_id: None,
                    origin: mast_proto::TurnOrigin::Agent,
                    job: crate::quota_costs::TurnKind::Worker,
                },
                HarnessId::ClaudeCode,
                None,
                None,
                None,
                None,
            )
            .await;
        assert!(matches!(held, Err(EngineError::QuotaHeld(_))));
        let store = fixture.core.doc_host.quota_store();
        assert!(store.has_held_quota_attempts().unwrap());

        let BeginQueueEditOutcome::Acquired { lease_id, .. } = fixture
            .core
            .doc_host
            .begin_queued_message_edit(&chat, &row, "device", "view")
            .await
            .unwrap()
        else {
            panic!("edit must be acquired");
        };
        let hash = queue_text_hash("quota fixture finished row");
        let (action, text) = if discard {
            (FinishQueueEditAction::Discard, None)
        } else {
            (FinishQueueEditAction::Commit, Some("  "))
        };
        fixture
            .core
            .doc_host
            .finish_queued_message_edit(&chat, &row, &lease_id, action, text, Some(&hash))
            .await
            .unwrap();
        assert!(
            !store.has_held_quota_attempts().unwrap(),
            "finishing the edit (discard: {discard}) left the hold behind"
        );
        fixture.core.shutdown().await;
    }
}

fn agy_group_reading(gemini_used: f32, claude_gpt_used: f32) -> ProbeReading {
    use mast_proto::UsageWindowScope;
    ProbeReading {
        windows: vec![
            ScopedUsageWindow {
                label: "Gemini Models · 5h".into(),
                used_fraction: gemini_used,
                resets_at: None,
                scope: UsageWindowScope::ModelFamily("Gemini Models".into()),
                credit_budget_fraction: None,
                models: vec![
                    "Gemini 4 Neon".into(),
                    "Gemini 4 Carbon".into(),
                    "Gemini 4 Hydrogen".into(),
                ],
            },
            ScopedUsageWindow {
                label: "Claude and GPT models · 5h".into(),
                used_fraction: claude_gpt_used,
                resets_at: None,
                scope: UsageWindowScope::ModelFamily("Claude and GPT models".into()),
                credit_budget_fraction: None,
                models: vec!["Claude Opus 5.5".into(), "Claude Sonnet 5.5".into()],
            },
        ],
        credit_budget_fraction: None,
    }
}

#[tokio::test]
async fn antigravity_model_group_gating_wakes_reset_group_without_starvation_or_spin() {
    use crate::credit_fallback::{AccountRef, Headroom as _};

    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    fixture.core.registry.register(Arc::new(RecordingHarness {
        id: HarnessId::Antigravity,
        submissions: fixture.submissions.clone(),
    }));

    // Both groups start capped (>= 85%).
    lock(&fixture.readings)[Provider::Antigravity as usize] = Ok(agy_group_reading(0.95, 0.95));
    fixture.poll();

    let gemini_prompt = "agy gemini held turn";
    let mut gemini_args = Fixture::args("agy-gemini-held", gemini_prompt);
    gemini_args["config"]["harness"] = json!("antigravity");
    gemini_args["config"]["model"] = json!("gemini-4-neon");
    let gemini_reply = fixture.create(&gemini_args).await.unwrap();
    fixture.drain(&gemini_reply.chat_id).await;
    fixture
        .wait_for_verdict(&gemini_reply.command_id, "capped")
        .await;

    let claude_prompt = "agy claude held turn";
    let mut claude_args = Fixture::args("agy-claude-held", claude_prompt);
    claude_args["config"]["harness"] = json!("antigravity");
    claude_args["config"]["model"] = json!("claude-sonnet-5-5");
    let claude_reply = fixture.create(&claude_args).await.unwrap();
    fixture.drain(&claude_reply.chat_id).await;
    fixture
        .wait_for_verdict(&claude_reply.command_id, "capped")
        .await;

    // Both receipts persist $.provider, $.source, and $.model in DocsStore.
    let store = fixture.core.doc_host.quota_store();
    let targets = store.quota_held_targets().unwrap();
    assert!(targets.contains(&("agy".into(), "default".into(), Some("gemini-4-neon".into()))));
    assert!(targets.contains(&("agy".into(), "default".into(), Some("claude-sonnet-5-5".into()))));
    assert_eq!(fixture.broker.reservations_issued(), 0);

    // Group B (Claude and GPT models) resets to 10%, while Group A (Gemini Models) stays capped at 95%.
    lock(&fixture.readings)[Provider::Antigravity as usize] = Ok(agy_group_reading(0.95, 0.10));
    fixture.clock.advance(Duration::from_secs(180));
    fixture.poll();

    // Group B wakes and starts despite sibling Group A being capped!
    fixture.wait_for_start(claude_prompt).await;
    assert_eq!(fixture.starts(claude_prompt), [HarnessId::Antigravity]);
    // Group A stays held and does NOT start or leak a reservation.
    assert!(fixture.starts(gemini_prompt).is_empty());
    assert_eq!(fixture.broker.reservations_issued(), 1);

    // QuotaView::headroom is model-scoped: Group B has room (~0.73), Group A is over cap (-0.10).
    let view = QuotaView::new(fixture._quota.clone());
    let agy_default = AccountRef {
        harness: HarnessId::Antigravity,
        account_id: None,
    };
    let claude_headroom = view.headroom(agy_default, Some("claude-sonnet-5-5")).unwrap();
    let gemini_headroom = view.headroom(agy_default, Some("gemini-4-neon")).unwrap();
    assert!(claude_headroom > 0.70, "expected claude group headroom, got {claude_headroom}");
    assert!(gemini_headroom < 0.0, "expected gemini group over cap, got {gemini_headroom}");

    // Another poll with only Group A still held and capped must NOT spin or issue new reservations.
    fixture.clock.advance(Duration::from_secs(180));
    fixture.poll();
    assert!(fixture.starts(gemini_prompt).is_empty());
    assert_eq!(fixture.broker.reservations_issued(), 1);

    // Cold restart simulation: fresh broker with no reading yet holds until a fresh probe arrives.
    let targets_after = store.quota_held_targets().unwrap();
    assert_eq!(
        targets_after,
        vec![("agy".into(), "default".into(), Some("gemini-4-neon".into()))]
    );
    fixture.core.shutdown().await;
}

/// The hard-cap drain moves a worker only under failover. Pinned work freezes
/// on its own provider, so there the drain has no cap to act on.
#[tokio::test]
async fn the_hard_cap_drain_leaves_pinned_work_on_its_provider() {
    use crate::worker_swap::DrainQuota;
    for (policy, drains) in [
        (ProviderQuotaPolicy::BalancedFailover, true),
        (ProviderQuotaPolicy::PinnedFreeze, false),
    ] {
        let fixture = Fixture::new(policy).await;
        fixture.windows(Provider::ClaudeCode, &[("Session", 0.96, None), ("Week", 0.10, None)]);
        fixture.poll();
        let reading = QuotaView::new(fixture._quota.clone()).used_and_cap(HarnessId::ClaudeCode);
        assert_eq!(reading.is_some_and(|(used, _)| used.is_some()), drains, "{policy:?}: {reading:?}");
        fixture.core.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_queued_message_delivers_across_transient_rate_limit_within_max_age() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    lock(&fixture.readings)[Provider::ClaudeCode as usize] = Ok(ProbeReading {
        windows: vec![
            ScopedUsageWindow {
                label: "Session".into(),
                used_fraction: 0.0,
                resets_at: None,
                scope: mast_proto::UsageWindowScope::AccountWide,
                credit_budget_fraction: None,
                models: Vec::new(),
            },
            ScopedUsageWindow {
                label: "Week".into(),
                used_fraction: 0.09,
                resets_at: None,
                scope: mast_proto::UsageWindowScope::AccountWide,
                credit_budget_fraction: None,
                models: Vec::new(),
            },
        ],
        credit_budget_fraction: None,
    });
    fixture.poll();

    // Subsequent probe hits Anthropic 429 rate-limit; recent reading is still within max_age.
    lock(&fixture.readings)[Provider::ClaudeCode as usize] = Err(ProbeError::ClaudeUsageRateLimited([5; 32]));
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();

    let prompt = "claude turn during transient 429";
    let mut args = Fixture::args("claude-429-delivery", prompt);
    args["config"]["harness"] = json!("claude-code");
    let reply = fixture.create(&args).await.unwrap();
    fixture.drain(&reply.chat_id).await;
    fixture.wait_for_start(prompt).await;
    assert_eq!(fixture.starts(prompt), [HarnessId::ClaudeCode]);
    assert_eq!(fixture.broker.reservations_issued(), 1);
    fixture.core.shutdown().await;
}

#[tokio::test]
#[cfg(not(target_os = "macos"))]
async fn real_default_claude_lookup_errors_do_not_masquerade_as_signout() {
    for kind in ["parse", "read", "null", "array", "scalar", "bad-oauth", "bad-token",
        "keychain-timeout", "keychain-error", "keychain-absent"] {
        let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
        fixture.reading(Provider::ClaudeCode, 0.09);
        fixture.poll();
        let before = fixture.broker.probe_outcome(Provider::ClaudeCode);
        *lock(&fixture._quota.0.test_accounts) = None;
        let gate = fixture.gate();
        let dir = fixture._dir.path().join("gate-claude");
        std::fs::create_dir_all(&dir).unwrap();
        match kind {
            "parse" => std::fs::write(dir.join(".credentials.json"), "{").unwrap(),
            "read" => std::fs::create_dir(dir.join(".credentials.json")).unwrap(),
            "null" => std::fs::write(dir.join(".credentials.json"), "null").unwrap(),
            "array" => std::fs::write(dir.join(".credentials.json"), "[]").unwrap(),
            "scalar" => std::fs::write(dir.join(".credentials.json"), "42").unwrap(),
            "bad-oauth" => std::fs::write(dir.join(".credentials.json"), r#"{"claudeAiOauth": []}"#).unwrap(),
            "bad-token" => std::fs::write(dir.join(".credentials.json"), r#"{"claudeAiOauth": {"accessToken": 42}}"#).unwrap(),
            "keychain-timeout" => gate.accounts.set_keychain_lookup_result(None),
            "keychain-error" => gate.accounts.set_keychain_lookup_result(Some(1)),
            "keychain-absent" => gate.accounts.set_keychain_lookup_result(Some(44)),
            _ => unreachable!(),
        }
        let route = gate.route(Provider::ClaudeCode, None, None, None).await;
        let absent = kind == "keychain-absent";
        assert_eq!(route.unverified_because, Some(if absent {
            AdmissionVerdict::NeedsSignIn
        } else {
            AdmissionVerdict::KeychainUnreadable
        }), "{kind}");
        gate.repoll_if_changed(&fixture.broker, Provider::ClaudeCode, &route).await;
        assert_eq!(fixture.broker.probe_outcome(Provider::ClaudeCode), before);
        assert_eq!(fixture.broker.headroom().providers[Provider::ClaudeCode as usize].windows.is_empty(),
            absent, "{kind}");
        if !absent {
            let recovery = route.unverified_because.unwrap().recovery().unwrap();
            assert!(recovery.contains("credential store"));
            assert!(!recovery.contains("Keychain"));
        }
        fixture.core.shutdown().await;
    }
}

#[tokio::test]
#[cfg(not(target_os = "macos"))]
async fn real_default_claude_signout_invalidates_before_the_next_poll() {
    // Missing-file semantics are tested on the file-backed platform, so this
    // test never consults a developer's macOS Keychain.
    for (credentials, signed_out) in [
        (None, true),
        (Some(json!({})), true),
        (Some(json!({"claudeAiOauth": {}})), true),
        (Some(json!({"claudeAiOauth": {"accessToken": ""}})), true),
        (Some(json!({"claudeAiOauth": {"accessToken": "synthetic-default-token"}})), false),
    ] {
        let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
        fixture.reading(Provider::ClaudeCode, 0.09);
        fixture.poll();
        let before = fixture.broker.probe_outcome(Provider::ClaudeCode);
        *lock(&fixture._quota.0.test_accounts) = None;
        let gate = fixture.gate();
        if let Some(credentials) = credentials {
            let dir = fixture._dir.path().join("gate-claude");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(".credentials.json"), credentials.to_string()).unwrap();
        }
        let route = gate.route(Provider::ClaudeCode, None, None, None).await;
        assert!(route.account.is_none());
        assert_eq!(route.unverified_because, signed_out.then_some(AdmissionVerdict::NeedsSignIn));
        gate.repoll_if_changed(&fixture.broker, Provider::ClaudeCode, &route).await;
        assert_eq!(fixture.broker.probe_outcome(Provider::ClaudeCode), before,
            "the verifier must invalidate sign-out without waiting for a poll");
        assert_eq!(fixture.broker.headroom().providers[Provider::ClaudeCode as usize].windows.is_empty(),
            signed_out);
        fixture.core.shutdown().await;
    }
}

#[tokio::test]
async fn stale_chat_routes_do_not_erase_shared_usage_during_throttling() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    fixture.reading(Provider::ClaudeCode, 0.09);
    fixture.poll();
    let gate = fixture.gate();
    for refusal in [AdmissionVerdict::PinCleared, AdmissionVerdict::AccountMismatch] {
        gate.repoll_if_changed(&fixture.broker, Provider::ClaudeCode, &AccountRoute {
            source: Source::Default, account: None, unverified_because: Some(refusal), login: None,
        }).await;
    }
    lock(&fixture.readings)[Provider::ClaudeCode as usize] =
        Err(ProbeError::ClaudeUsageRateLimited([5; 32]));
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    assert!(fixture.broker.has_bound_headroom(Provider::ClaudeCode, &Source::Default, 0.02));
    let healthy_prompt = "healthy second chat during usage throttle";
    let healthy = fixture.create(&Fixture::args("healthy-second", healthy_prompt)).await.unwrap();
    fixture.wait_for_start(healthy_prompt).await;
    assert_eq!(fixture.starts(healthy_prompt), [HarnessId::ClaudeCode]);
    fixture.wait_for_first_completion(&healthy.chat_id).await;
    gate.repoll_if_changed(&fixture.broker, Provider::ClaudeCode, &AccountRoute {
        source: Source::Default, account: None,
        unverified_because: Some(AdmissionVerdict::NeedsSignIn), login: None,
    }).await;
    assert!(!fixture.broker.has_bound_headroom(Provider::ClaudeCode, &Source::Default, 0.02));
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn claude_already_held_row_recovers_once_after_usage_throttling() {
    for cancel in [false, true] {
        let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
        lock(&fixture.readings)[Provider::ClaudeCode as usize] =
            Err(ProbeError::ClaudeUsageRateLimited([5; 32]));
        let prompt = "claude held before any usage sample";
        let reply = fixture.create(&Fixture::args("claude-cold-throttle", prompt)).await.unwrap();
        fixture.drain(&reply.chat_id).await;
        fixture.wait_for_verdict(&reply.command_id, "reading_missing").await;
        fixture.wait_for_held_unwind(&reply.chat_id).await;
        assert!(fixture.starts(prompt).is_empty());

        // Populate a valid observation without notifying the held-row waker.
        // Only the subsequent throttled poll's retained headroom may wake it.
        fixture.reading(Provider::ClaudeCode, 0.09);
        fixture.clock.advance(Duration::from_secs(90));
        fixture.broker.poll_due();
        if cancel {
            fixture.core.doc_host.open(&reply.chat_id).unwrap().doc()
                .set_command_status(&reply.command_id, SessionCommandStatus::Cancelled, None).unwrap();
            assert_polling_stops_after_hold(&fixture).await;
        }
        lock(&fixture.readings)[Provider::ClaudeCode as usize] =
            Err(ProbeError::ClaudeUsageRateLimited([5; 32]));
        fixture.clock.advance(Duration::from_secs(90));
        fixture.poll();
        if !cancel {
            fixture.wait_for_start(prompt).await;
            fixture.wait_for_first_completion(&reply.chat_id).await;
        }
        fixture.poll();
        fixture.drain(&reply.chat_id).await;
        assert_eq!(fixture.starts(prompt).len(), usize::from(!cancel));
        assert_eq!(fixture.broker.reservations_issued(), u64::from(!cancel));
        fixture.core.shutdown().await;
    }
}

#[tokio::test]
async fn balanced_failover_moves_to_claude_with_more_headroom_and_accurate_note() {
    let fixture = Fixture::new(ProviderQuotaPolicy::BalancedFailover).await;
    let acct_window = |label: &str, used: f32| ScopedUsageWindow {
        label: label.into(),
        used_fraction: used,
        resets_at: None,
        scope: mast_proto::UsageWindowScope::AccountWide,
        credit_budget_fraction: None,
        models: Vec::new(),
    };
    // Warm balanced failover so Codex becomes `current` while below soft cap.
    lock(&fixture.readings)[Provider::Codex as usize] = Ok(ProbeReading {
        windows: vec![acct_window("Session", 0.50)],
        credit_budget_fraction: None,
    });
    lock(&fixture.readings)[Provider::ClaudeCode as usize] = Ok(ProbeReading {
        windows: vec![acct_window("Session", 0.12), acct_window("Week", 0.78)],
        credit_budget_fraction: None,
    });
    fixture.poll();
    let warm_prompt = "warm codex as current";
    let mut warm_args = Fixture::args("warm-codex", warm_prompt);
    warm_args["config"]["harness"] = json!("codex");
    fixture.create(&warm_args).await.unwrap();
    fixture.wait_for_start(warm_prompt).await;
    assert_eq!(fixture.starts(warm_prompt), [HarnessId::Codex]);

    // Codex moves to 80% (over 78% soft cap, headroom 5%), while Claude is at
    // Session 12% / Week 78% + 2 in-flight launches (78.4% effective, headroom 6.6%).
    lock(&fixture.readings)[Provider::Codex as usize] = Ok(ProbeReading {
        windows: vec![acct_window("Session", 0.80)],
        credit_budget_fraction: None,
    });
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    fixture.broker.reserve(Provider::ClaudeCode, 0.02);
    fixture.broker.reserve(Provider::ClaudeCode, 0.02);

    let prompt = "failover to claude with more headroom";
    let mut args = Fixture::args("claude-headroom-failover", prompt);
    args["config"]["harness"] = json!("codex");
    let reply = fixture.create(&args).await.unwrap();
    fixture.wait_for_start(prompt).await;
    assert_eq!(fixture.starts(prompt), [HarnessId::ClaudeCode]);
    // No model named, and Codex has no built-in default: the tier is that of
    // the default its catalog lists first (Sol, top tier), so Opus.
    assert_eq!(reply.failover.as_ref().and_then(|f| f.actual_model.as_deref()), Some("claude-opus-5-5"));
    let detail = reply.detail.as_deref().unwrap_or_default();
    assert!(
        detail.contains("Balanced failover preferred Claude Code") && detail.contains("Claude Code Session 12% / Week 78%")
            && detail.contains("soft cap") && detail.contains("most headroom"),
        "unexpected launch note: {detail}"
    );
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn claude_reviewer_starts_during_rate_limit_and_ignores_worker_current_provider() {
    let fixture = Fixture::new(ProviderQuotaPolicy::BalancedFailover).await;
    let acct_window = |label: &str, used: f32| ScopedUsageWindow {
        label: label.into(),
        used_fraction: used,
        resets_at: None,
        scope: mast_proto::UsageWindowScope::AccountWide,
        credit_budget_fraction: None,
        models: Vec::new(),
    };
    let claude_reading = ProbeReading {
        windows: vec![acct_window("Session", 0.12), acct_window("Week", 0.78)],
        credit_budget_fraction: None,
    };
    // Codex is active and below soft cap (`current = Codex`), while Claude's usage
    // endpoint returns 429 with a 180s-old verified cached reading on a cold source.
    lock(&fixture.readings)[Provider::Codex as usize] = Ok(ProbeReading {
        windows: vec![acct_window("Session", 0.40)],
        credit_budget_fraction: None,
    });
    lock(&fixture.readings)[Provider::ClaudeCode as usize] =
        Err(ProbeError::ClaudeUsageRateLimitedCached {
            login_generation: [5; 32],
            reading: claude_reading,
            account: Some(fixture_account(Provider::ClaudeCode as usize)),
            observed_age: Duration::from_secs(180),
        });
    fixture.poll();
    let worker_prompt = "codex worker sets current";
    let mut worker_args = Fixture::args("worker-sets-codex", worker_prompt);
    worker_args["config"]["harness"] = json!("codex");
    fixture.create(&worker_args).await.unwrap();
    fixture.wait_for_start(worker_prompt).await;
    assert_eq!(fixture.starts(worker_prompt), [HarnessId::Codex]);

    // Advance 120s so the cached Claude reading is 300s old (past 270s, within 600s).
    fixture.clock.advance(Duration::from_secs(120));
    fixture.poll();

    // Automatic reviewer dispatch on Claude must not be blocked by Codex being
    // `current` or by the verified Claude usage rate-limit fallback.
    let review_prompt = "review commit on claude during rate limit";
    let mut review_args = Fixture::args("claude-reviewer-rate-limited", review_prompt);
    review_args["config"]["harness"] = json!("claude-code");
    review_args["launchRole"] = json!("reviewer");
    let reply = fixture.create(&review_args).await.unwrap();
    fixture.drain(&reply.chat_id).await;
    fixture.wait_for_start(review_prompt).await;
    assert_eq!(fixture.starts(review_prompt), [HarnessId::ClaudeCode]);
    fixture.core.shutdown().await;
}

/// A chat whose first turn finished, then the quota reading rises to `used`.
async fn chat_at(fixture: &Fixture, operation: &str, used: f32) -> String {
    fixture.reading(Provider::ClaudeCode, 0.30);
    let chat = fixture
        .create(&Fixture::args(operation, &format!("quota fixture {operation} first")))
        .await
        .unwrap()
        .chat_id;
    fixture.wait_for_first_completion(&chat).await;
    fixture.reading(Provider::ClaudeCode, used);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    chat
}

fn hold_notices(fixture: &Fixture, chat: &str) -> Vec<String> {
    fixture
        .core
        .doc_host
        .open(chat)
        .unwrap()
        .doc()
        .read_entries()
        .unwrap()
        .into_iter()
        .map(|entry| entry.id)
        .filter(|id| id.starts_with("provider-quota-hold:"))
        .collect()
}

#[tokio::test]
async fn a_user_typed_queue_row_goes_out_at_the_hard_cap_and_the_freeze_cap() {
    for (used, operation) in [(1.0, "user-at-hard"), (1.5, "user-at-freeze")] {
        let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
        let chat = chat_at(&fixture, operation, used).await;
        let text = format!("quota fixture user row {operation}");
        let host = &fixture.core.doc_host;
        host.queue_message_from(
            &chat, Some("u1"), &text, Vec::new(), true, None, mast_proto::TurnOrigin::User,
        )
        .await
        .unwrap();
        let handle = host.open(&chat).unwrap();
        host.drain_queue(&handle).await;
        fixture.wait_for_start(&text).await;
        // On the chat's own route, never rerouted, never held.
        assert_eq!(fixture.starts(&text), [HarnessId::ClaudeCode]);
        assert!(hold_notices(&fixture, &chat).is_empty());
        assert!(handle.doc().read_queue().unwrap().is_empty());
        fixture.core.shutdown().await;
    }
}

#[tokio::test]
async fn a_user_turn_relayed_from_the_composer_goes_out_at_the_cap() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let chat = chat_at(&fixture, "user-relay", 1.0).await;
    let prompt = "quota fixture composer run at the cap";
    let mut entry = fixture.relayed_run("composer-run", prompt);
    if let mast_doc::SessionCommandPayload::Run { request, .. } = &mut entry.payload {
        request.origin = mast_proto::TurnOrigin::User;
    }
    assert_ne!(fixture.relay(&chat, &entry).await["outcome"], "held");
    fixture.wait_for_start(prompt).await;
    assert_eq!(fixture.starts(prompt), [HarnessId::ClaudeCode]);
    assert!(hold_notices(&fixture, &chat).is_empty());
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn a_reply_continuing_an_idle_chat_goes_out_at_the_cap_only_when_the_user_wrote_it() {
    for origin in [Some("user"), None] {
        let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
        let label = origin.unwrap_or("agent");
        let chat = chat_at(&fixture, &format!("continue-{label}"), 1.0).await;
        let prompt = format!("quota fixture continued reply from {label}");
        let mut params = json!({
            "chatId": chat.as_str(),
            "prompt": {"text": prompt.as_str()},
            "operationId": format!("continue-{label}-reply"),
        });
        if let Some(origin) = origin {
            params["origin"] = json!(origin);
        }
        let reply = fixture
            .client
            .call(methods::CONTINUE_CHAT_FOR_WORK_ITEM, params)
            .await
            .unwrap();
        if origin.is_some() {
            // Required Actions "Reply & resolve" and plan answers to an idle
            // chat: the user's own turn, on the chat's own route.
            fixture.wait_for_start(&prompt).await;
            assert_eq!(fixture.starts(&prompt), [HarnessId::ClaudeCode]);
            assert!(hold_notices(&fixture, &chat).is_empty());
        } else {
            fixture
                .wait_for_verdict(reply["commandId"].as_str().unwrap(), "capped")
                .await;
            assert!(fixture.starts(&prompt).is_empty(), "agent continuation held");
        }
        fixture.core.shutdown().await;
    }
}

#[tokio::test]
async fn a_user_turn_without_quota_authority_goes_out_with_a_note() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    // The offline fixture reports no authority for a harness past its cap.
    let offline_root = tempfile::tempdir().unwrap();
    let offline = OfflineQuotaFixture::new(offline_root.path());
    offline.set_reading(HarnessId::ClaudeCode, 1.0, 0.95);
    let gate = TurnGate { service: offline.0.clone(), ..fixture.gate() };
    let attempt = |id, origin| SubmissionAttempt {
        attempt_id: id,
        operation_id: id,
        chat_id: "no-authority-chat",
        command_id: None,
        origin,
        job: crate::quota_costs::TurnKind::Worker,
    };
    let held = gate
        .claim(attempt("agent-turn", mast_proto::TurnOrigin::Agent), HarnessId::ClaudeCode, None, None, None, None)
        .await;
    assert!(matches!(held, Err(EngineError::QuotaHeld(_))));
    assert!(gate.take_user_warning("agent-turn").is_none());
    let sent = gate
        .claim(attempt("user-turn", mast_proto::TurnOrigin::User), HarnessId::ClaudeCode, None, None, None, None)
        .await;
    assert!(matches!(sent, Ok(None)));
    let note = gate.take_user_warning("user-turn").expect("a non-blocking note");
    assert!(note.contains("could not check claude-code's quota"), "{note}");
    assert!(note.contains("sent anyway"), "{note}");
    assert!(gate.take_user_warning("user-turn").is_none(), "written once");
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn an_agent_send_message_at_the_cap_is_still_held_even_if_it_claims_user() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let chat = chat_at(&fixture, "agent-note", 1.0).await;
    let text = "quota fixture note from another chat";
    // A sender chat makes the row agent-led, whatever the caller says.
    fixture
        .core
        .doc_host
        .queue_message_from(
            &chat, Some("a1"), text, Vec::new(), true, Some("mgr".into()),
            mast_proto::TurnOrigin::User,
        )
        .await
        .unwrap();
    let handle = fixture.core.doc_host.open(&chat).unwrap();
    for _ in 0..50 {
        fixture.core.doc_host.drain_queue(&handle).await;
        if !hold_notices(&fixture, &chat).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(hold_notices(&fixture, &chat), ["provider-quota-hold:a1"]);
    assert!(fixture.starts(text).is_empty());

    // The same for a relayed command that carries a sender chat.
    let prompt = "quota fixture relayed agent run";
    let mut entry = fixture.relayed_run("agent-run", prompt);
    entry.source_chat_id = Some("mgr".into());
    if let mast_doc::SessionCommandPayload::Run { request, .. } = &mut entry.payload {
        request.origin = mast_proto::TurnOrigin::User;
    }
    assert_eq!(fixture.relay(&chat, &entry).await["outcome"], "held");
    assert!(fixture.starts(prompt).is_empty());
    fixture.core.shutdown().await;
}

#[tokio::test]
async fn a_wake_message_at_the_cap_is_still_held() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let chat = chat_at(&fixture, "wake-held", 1.0).await;
    let text = "quota fixture worker updates wake";
    fixture.core.doc_host.queue_event_message(&chat, text, "wake1").unwrap();
    let handle = fixture.core.doc_host.open(&chat).unwrap();
    for _ in 0..50 {
        fixture.core.doc_host.drain_queue(&handle).await;
        if !hold_notices(&fixture, &chat).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(hold_notices(&fixture, &chat), ["provider-quota-hold:wake1"]);
    assert!(fixture.starts(text).is_empty());
    fixture.core.shutdown().await;
}

#[test]
fn an_auto_continue_message_is_agent_led_even_if_its_request_says_user() {
    let fixture_entry = |payload| mast_doc::SessionCommandEntry {
        id: "e".into(),
        payload,
        issued_by: "dev".into(),
        issued_at: 0,
        based_on: None,
        expires_at: None,
        status: SessionCommandStatus::Pending,
        resolution: None,
        source_chat_id: None,
    };
    let user_request = || {
        RunRequest {
            origin: mast_proto::TurnOrigin::User,
            scheduled_task: None,
            scheduled_notion_writes: None,
            approval_rules: false,
            prompt: "p".into(),
            harness: Some(HarnessId::ClaudeCode),
            model: None,
            reasoning: None,
            model_options: Default::default(),
            cwd: "/tmp".into(),
            sandbox: SandboxLevel::WorkspaceWrite,
            auto_approve: false,
            attachments: Vec::new(),
            worktree: None,
            resume: None,
            fork_from: None,
            instructions: None,
        }
    };
    let auto = fixture_entry(mast_doc::SessionCommandPayload::AutoMessage {
        request: user_request(),
        message_id: "m".into(),
        instructions: None,
    });
    let forced = crate::doc_host::agent_led_entry(&auto).expect("auto messages are forced");
    assert!(matches!(&forced.payload, mast_doc::SessionCommandPayload::AutoMessage { request, .. } if request.origin.is_agent()));
    // A composer run with no sender stays a user turn; one with a sender does not.
    let mut run = fixture_entry(mast_doc::SessionCommandPayload::Run { request: user_request(), message_id: "m".into() });
    assert!(crate::doc_host::agent_led_entry(&run).is_none());
    run.source_chat_id = Some("mgr".into());
    assert!(crate::doc_host::agent_led_entry(&run).is_some());
}

fn user_run_request(prompt: &str) -> RunRequest {
    RunRequest {
        origin: mast_proto::TurnOrigin::User,
        scheduled_task: None,
        scheduled_notion_writes: None,
        approval_rules: false,
        prompt: prompt.into(),
        harness: Some(HarnessId::ClaudeCode),
        model: None,
        reasoning: None,
        model_options: Default::default(),
        cwd: "/tmp".into(),
        sandbox: SandboxLevel::WorkspaceWrite,
        auto_approve: false,
        attachments: Vec::new(),
        worktree: None,
        resume: None,
        fork_from: None,
        instructions: None,
    }
}

fn command_entry(payload: mast_doc::SessionCommandPayload, source: Option<&str>) -> mast_doc::SessionCommandEntry {
    mast_doc::SessionCommandEntry {
        id: "e".into(),
        payload,
        issued_by: "dev".into(),
        issued_at: 0,
        based_on: None,
        expires_at: None,
        status: SessionCommandStatus::Pending,
        resolution: None,
        source_chat_id: source.map(str::to_owned),
    }
}

#[test]
fn an_answer_to_a_question_is_the_users_only_from_the_question_ui() {
    let respond = |origin| mast_doc::SessionCommandPayload::RespondInput {
        request_id: "q".into(),
        answers: Vec::new(),
        origin,
    };
    // An agent's respond_to_input (no origin on the wire) is agent-led.
    let wire: mast_doc::SessionCommandPayload =
        serde_json::from_value(json!({"kind": "respondInput", "requestId": "q", "answers": []})).unwrap();
    assert_eq!(wire, respond(mast_proto::TurnOrigin::Agent));
    // The question UI's answer says User and keeps it without a sender chat.
    let user = command_entry(respond(mast_proto::TurnOrigin::User), None);
    assert!(crate::doc_host::agent_led_entry(&user).is_none());
    // A sender chat claiming User is forced back to agent-led.
    let relayed = command_entry(respond(mast_proto::TurnOrigin::User), Some("mgr"));
    let forced = crate::doc_host::agent_led_entry(&relayed).expect("a sender chat is agent-led");
    assert_eq!(forced.payload, respond(mast_proto::TurnOrigin::Agent));
}

#[test]
fn a_requeued_run_keeps_its_origin_unless_another_chat_sent_it() {
    let request = user_run_request("requeue");
    let payload = || mast_doc::SessionCommandPayload::Run { request: request.clone(), message_id: "m".into() };
    let user = command_entry(payload(), None);
    assert_eq!(crate::doc_host::queued_origin(&user, &request), mast_proto::TurnOrigin::User);
    let sent = command_entry(payload(), Some("mgr"));
    assert_eq!(crate::doc_host::queued_origin(&sent, &request), mast_proto::TurnOrigin::Agent);
}

#[tokio::test]
async fn a_user_run_requeued_while_the_turn_was_busy_goes_out_at_the_cap() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let chat = chat_at(&fixture, "user-busy-requeue", 1.0).await;
    let text = "quota fixture user run requeued while busy";
    // The row the busy-turn and revision-change paths write for a user Run.
    let request = user_run_request(text);
    let entry = command_entry(
        mast_doc::SessionCommandPayload::Run { request: request.clone(), message_id: "u-busy".into() },
        None,
    );
    let handle = fixture.core.doc_host.open(&chat).unwrap();
    handle
        .doc()
        .push_queued(&mast_doc::QueuedMessage {
            origin: crate::doc_host::queued_origin(&entry, &request),
            ..mast_doc::QueuedMessage::new("u-busy", text, "dev")
        })
        .unwrap();
    fixture.core.doc_host.drain_queue(&handle).await;
    fixture.wait_for_start(text).await;
    assert_eq!(fixture.starts(text), [HarnessId::ClaudeCode]);
    assert!(hold_notices(&fixture, &chat).is_empty());
    fixture.core.shutdown().await;
}

#[test]
fn the_user_warning_names_a_cap_only_when_it_is_one() {
    let admission = |verdict| AccountAdmission {
        verdict,
        checked_at: Utc::now(),
        polled_at: None,
        probe_outcome: None,
        account_matched: true,
        estimated_attempt_fraction: 0.0,
        usage_fraction: None,
        limiting_source: None,
        limiting_reset_at: None,
        pending_fraction: None,
        policy: ProviderQuotaPolicy::PinnedFreeze,
        cap: 1.0,
        reservation: None,
        reading_detail: None,
    };
    let capped = crate::quota_probes::user_warning("claude-code", &admission(AdmissionVerdict::Capped));
    assert!(capped.contains("past Mast's 100% quota cap"), "{capped}");
    for verdict in [AdmissionVerdict::NeedsSignIn, AdmissionVerdict::TokenExpired, AdmissionVerdict::ReadingStale] {
        let text = crate::quota_probes::user_warning("claude-code", &admission(verdict));
        assert!(!text.contains("cap"), "{text}");
        assert!(text.contains("could not check") && text.contains("sent anyway"), "{text}");
    }
}

fn agent_attempt<'a>(id: &'a str, chat: &'a str) -> SubmissionAttempt<'a> {
    SubmissionAttempt {
        attempt_id: id,
        operation_id: id,
        chat_id: chat,
        command_id: None,
        origin: mast_proto::TurnOrigin::Agent,
        job: crate::quota_costs::TurnKind::Worker,
    }
}

#[tokio::test]
async fn an_active_override_lets_an_agent_turn_through_at_the_cap_and_enforces_again_without_it() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    let chat = chat_at(&fixture, "override-agent", 0.97).await;
    let claim = |id: &'static str, overridden: bool| {
        let gate = fixture.gate();
        let chat = chat.clone();
        async move {
            gate.claim_scoped(
                agent_attempt(id, &chat),
                HarnessId::ClaudeCode,
                None,
                None,
                None,
                None,
                overridden,
            )
            .await
        }
    };
    // No override: the agent turn is held past the cap.
    assert!(matches!(claim("agent-no-override", false).await, Err(EngineError::QuotaHeld(_))));
    // An active override: the same agent turn proceeds, and nothing is reserved.
    let permit = claim("agent-override", true).await.expect("override admits an agent turn");
    drop(permit);
    // The override expires: enforcement resumes for the next agent turn.
    assert!(matches!(claim("agent-expired", false).await, Err(EngineError::QuotaHeld(_))));
    fixture.core.shutdown().await;
}

#[test]
fn an_override_is_active_only_until_its_expiry() {
    use crate::quota_settings::{OverrideScope, QuotaOverride};
    let now = Utc::now();
    let scope = OverrideScope::Space { space_id: "space".into() };
    let mut settings = QuotaSettings::default();
    settings.overrides.push(QuotaOverride {
        scope: scope.clone(),
        until: Some(now + chrono::Duration::minutes(30)),
    });
    let resolve = |at| crate::quota_override::for_chat(&settings, "space", "chat", || unreachable!(), at);
    assert!(resolve(now).is_some(), "active before its expiry");
    assert!(resolve(now + chrono::Duration::minutes(31)).is_none(), "enforced again once expired");
    assert!(
        crate::quota_override::for_chat(&settings, "other-space", "chat", || unreachable!(), now).is_none(),
        "another Space is not covered"
    );
}

/// A queued row held at the cap, on a chat the user then archives: room
/// returning does not bring the chat back, and the row takes no new hold. It
/// runs once when the chat is un-archived.
#[tokio::test]
async fn a_queued_row_held_when_the_chat_is_archived_runs_once_when_it_is_unarchived() {
    let fixture = Fixture::new(ProviderQuotaPolicy::PinnedFreeze).await;
    fixture.reading(Provider::ClaudeCode, 0.30);
    let chat = fixture
        .create(&Fixture::args("archive-row-chat", "quota fixture archived row base"))
        .await
        .unwrap()
        .chat_id;
    fixture.wait_for_first_completion(&chat).await;
    fixture.reading(Provider::ClaudeCode, 0.85);
    fixture.clock.advance(Duration::from_secs(90));
    fixture.poll();
    let host = &fixture.core.doc_host;
    let text = "quota fixture row paused by the archive";
    host.queue_user_message(&chat, Some("archived-row"), text, Vec::new(), true, None)
        .await
        .unwrap();
    let handle = host.open(&chat).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while handle.doc().read_entries().unwrap().iter().all(|entry| entry.id != "provider-quota-hold:archived-row") {
            host.drain_queue(&handle).await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the capped queue head records a hold notice");

    fixture.core.workspace.set_chat_archived(&chat, true).unwrap();
    let activity = fixture.core.sessions.quota_activity(host.quota_store());
    wait_for_no_activity(&activity).await;
    assert!(!held_attempts(&fixture), "the archive dropped the row's hold");

    // Room, the quota waker and plain drains leave the row queued and the chat archived.
    fixture.reading(Provider::ClaudeCode, 0.10);
    fixture.poll();
    fixture.core.doc_host.kick_drains();
    for _ in 0..3 {
        host.drain_queue(&handle).await;
    }
    let queued = || handle.doc().read_queue().unwrap().into_iter().map(|row| row.id).collect::<Vec<_>>();
    assert_eq!(queued(), ["archived-row"], "the row waits");
    assert!(chat_archived(&fixture, &chat), "the archive stands");
    assert!(fixture.starts(text).is_empty());
    assert!(!held_attempts(&fixture), "a waiting row takes no quota hold");

    // Un-archiving runs it, once.
    fixture.core.workspace.set_chat_archived(&chat, false).unwrap();
    fixture.poll_until_start(text).await;
    host.drain_queue(&handle).await;
    fixture.core.doc_host.kick_drains();
    host.drain_queue(&handle).await;
    assert_eq!(fixture.starts(text).len(), 1);
    assert!(queued().is_empty());
    fixture.core.shutdown().await;
}
