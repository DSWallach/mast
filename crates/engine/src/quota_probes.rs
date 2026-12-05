//! The quota broker's production edges and the read-only service behind
//! `quota_status` and `GetQuotaHeadroom`.
//!
//! Probes go through [`AgentAccounts::quota_probe`], which reads the live
//! sign-in and never refreshes it. When a probe fails, usage is estimated from
//! `token-usage.sqlite3`. The ledger records tokens but no plan budget, so the
//! estimate is the last good probe scaled by how much the provider's token
//! total has grown since; with no recent good probe, usage is unknown.
//!
//! A background loop polls on the broker's schedule, but only while
//! orchestration is active (a Manager or worker has a turn running, or work was
//! dispatched through the broker recently). Reads return the cached payload;
//! only a cold broker, never polled, polls once on the first read. The launch
//! gate ([`QuotaLaunchGate`]) is what dispatches worker launches through the
//! broker.

#![allow(clippy::result_large_err)] // ProbeError is returned by value across the probe/broker APIs; boxing it reshapes every caller

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use mast_proto::{HarnessId, ScopedUsageWindow};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::EngineError;
use crate::agent_accounts::{AgentAccounts, lock};
use crate::quota_admission::{AccountRoute, SubmissionAttempt, SubmissionQuota, claim_submission};
use crate::quota_costs::{LaunchCost, TurnKind};
use crate::quota_broker::{
    AccountAdmission, AdmissionVerdict, BrokerConfig, Clock, Decision, LocalUsageFallback,
    ProbeAccount, ProbeError, ProbeReading, Provider, QuotaBroker, Source, SystemClock,
    UsageProbe,
};
use crate::quota_settings::{self, QuotaSettings};
use crate::token_usage::TokenUsage;

/// How far back the token total behind an estimate reaches, and how long a
/// good probe can anchor one. Matches the shortest plan window (5 hours).
const ESTIMATE_WINDOW_HOURS: i64 = 5;

fn harness(provider: Provider) -> HarnessId {
    match provider {
        Provider::Antigravity => HarnessId::Antigravity,
        Provider::ClaudeCode => HarnessId::ClaudeCode,
        Provider::Codex => HarnessId::Codex,
    }
}

/// A provider's recorded token total since a time, on this device.
trait TokenTotals: Send + Sync {
    fn total_since(&self, provider: Provider, since: DateTime<Utc>) -> Option<u64>;
}

impl TokenTotals for TokenUsage {
    fn total_since(&self, provider: Provider, since: DateTime<Utc>) -> Option<u64> {
        self.harness_tokens_since(
            &format!("{:?}", harness(provider)),
            since.timestamp_millis(),
        )
        .inspect_err(|error| tracing::debug!(target: "usage", %error, "token total unavailable"))
        .ok()
    }
}

#[derive(Debug, Clone, Copy)]
struct Anchor {
    fraction: f32,
    at: DateTime<Utc>,
    tokens: u64,
}

/// The last good probe per provider, and the estimate scaled from it.
struct Estimator {
    clock: Box<dyn Clock>,
    /// Replaced by each caller that has a ledger, so no caller's handle is
    /// pinned for the life of the service.
    totals: Mutex<Option<Arc<dyn TokenTotals>>>,
    anchors: Mutex<[Option<Anchor>; 3]>,
    /// Serializes file writes, so `anchors` is never held across disk I/O and
    /// the file always ends with the newest state.
    saving: Mutex<()>,
    /// Where the anchors survive a restart; `None` keeps them in memory only.
    path: Option<PathBuf>,
}

const ESTIMATE_FILE: &str = "quota-estimate.json";

impl Estimator {
    fn new(clock: Box<dyn Clock>, path: Option<PathBuf>) -> Self {
        let anchors = path.as_deref().map(load_anchors).unwrap_or_default();
        Self {
            clock,
            totals: Mutex::new(None),
            anchors: Mutex::new(anchors),
            saving: Mutex::new(()),
            path,
        }
    }

    fn totals(&self) -> Option<Arc<dyn TokenTotals>> {
        lock(&self.totals).clone()
    }

    /// Write the current anchors. Takes the anchors lock only to copy them.
    fn save(&self) {
        let Some(path) = &self.path else { return };
        let _saving = lock(&self.saving);
        let anchors = *lock(&self.anchors);
        let rows: Vec<Option<(f32, i64, u64)>> = anchors
            .iter()
            .map(|a| a.map(|a| (a.fraction, a.at.timestamp_millis(), a.tokens)))
            .collect();
        let write = || -> std::io::Result<()> {
            let tmp = path.with_extension("json.tmp");
            std::fs::write(&tmp, serde_json::to_vec(&rows)?)?;
            std::fs::rename(&tmp, path)
        };
        if let Err(error) = write() {
            tracing::debug!(target: "usage", %error, "could not save the quota estimate");
        }
    }

    fn window() -> chrono::Duration {
        chrono::Duration::hours(ESTIMATE_WINDOW_HOURS)
    }

    fn record(&self, provider: Provider, reading: &ProbeReading) {
        let at = self.clock.now();
        let fraction = reading
            .windows
            .iter()
            .flat_map(|w| std::iter::once(w.used_fraction).chain(w.credit_budget_fraction))
            .chain(reading.credit_budget_fraction)
            .filter(|f| f.is_finite())
            .reduce(f32::max);
        let tokens = self
            .totals()
            .and_then(|t| t.total_since(provider, at - Self::window()));
        lock(&self.anchors)[provider as usize] =
            fraction.zip(tokens).map(|(fraction, tokens)| Anchor {
                fraction,
                at,
                tokens,
            });
        self.save();
    }

    /// `None` (unknown) without a good probe in the last five hours, or when
    /// it had no recorded tokens to scale from.
    fn estimate(&self, provider: Provider) -> Option<f32> {
        let anchor = lock(&self.anchors)[provider as usize]?;
        if self.clock.now() - anchor.at >= Self::window() || anchor.tokens == 0 {
            return None;
        }
        let tokens = self
            .totals()?
            .total_since(provider, anchor.at - Self::window())?;
        // Never below the last real reading, even if ledger rows were deleted.
        let growth = (tokens as f64 / anchor.tokens as f64).max(1.0);
        Some((f64::from(anchor.fraction) * growth).min(1.0) as f32)
    }
}

/// The anchors a previous run saved; anything unreadable is dropped.
fn load_anchors(path: &Path) -> [Option<Anchor>; 3] {
    let rows: Vec<Option<(f32, i64, u64)>> = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let mut anchors = [None; 3];
    for (slot, row) in anchors.iter_mut().zip(rows) {
        *slot = row.and_then(|(fraction, at, tokens)| {
            Some(Anchor {
                fraction: fraction.is_finite().then_some(fraction)?,
                at: DateTime::from_timestamp_millis(at)?,
                tokens,
            })
        });
    }
    anchors
}

struct LiveProbe {
    accounts: AgentAccounts,
    /// The runtime of the latest caller; see [`Inner::runtime`].
    runtime: Arc<Mutex<Option<tokio::runtime::Handle>>>,
    estimator: Arc<Estimator>,
    offline: Arc<OnceLock<OfflineReadings>>,
    /// Set when the engine wires per-project accounts; without it a managed
    /// source cannot be probed and holds.
    managed: Arc<OnceLock<crate::managed_accounts::ManagedAccounts>>,
}

impl UsageProbe for LiveProbe {
    fn probe(&self, provider: Provider) -> Result<ProbeReading, ProbeError> {
        self.probe_bound(provider).map(|(reading, _)| reading)
    }

    fn probe_bound(
        &self,
        provider: Provider,
    ) -> Result<(ProbeReading, Option<ProbeAccount>), ProbeError> {
        self.probe_observed(provider, &Source::Default).map(|(sample, _)| sample)
    }

    fn probe_source(
        &self,
        provider: Provider,
        source: &Source,
    ) -> Result<(ProbeReading, Option<ProbeAccount>), ProbeError> {
        self.probe_observed(provider, source).map(|(sample, _)| sample)
    }

    /// Blocks on the read-only account probe, retaining the age of a reused
    /// observation rather than giving it a new broker freshness budget.
    fn probe_observed(
        &self,
        provider: Provider,
        source: &Source,
    ) -> Result<((ProbeReading, Option<ProbeAccount>), Duration), ProbeError> {
        if self.offline.get().is_some() {
            return Err(ProbeError::Unavailable("offline quota fixture".into()));
        }
        let runtime = lock(&self.runtime)
            .clone()
            .ok_or_else(|| ProbeError::Unavailable("no runtime".into()))?;
        let (windows, account, age) = match source {
            Source::Default => runtime.block_on(self.accounts.quota_probe_sample(harness(provider)))?,
            Source::Managed(account_id) => {
                let managed = self.managed.get().ok_or_else(|| {
                    ProbeError::Unavailable("per-project accounts are not available".into())
                })?;
                runtime.block_on(self.accounts.quota_probe_managed_sample(
                    managed, harness(provider), account_id,
                ))?
            }
        };
        let reading = ProbeReading { windows, credit_budget_fraction: None };
        if matches!(source, Source::Default) {
            self.estimator.record(provider, &reading);
        }
        Ok(((reading, account), age))
    }
}

struct LedgerFallback(Arc<Estimator>);

impl LocalUsageFallback for LedgerFallback {
    fn local_fraction(&self, provider: Provider) -> Option<f32> {
        self.0.estimate(provider)
    }
}

/// What `GetQuotaHeadroom` returns: the broker's view of each provider.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaHeadroom {
    pub providers: Vec<ProviderHeadroom>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderHeadroom {
    /// `claude-code`, `codex` or `antigravity`.
    pub harness: String,
    /// The last successful probe's windows; empty when that probe failed.
    pub windows: Vec<ScopedUsageWindow>,
    /// The local estimate, only while probes fail.
    pub estimated: Option<f32>,
    pub needs_sign_in: bool,
    /// The first probe is still in flight, so there is nothing to show yet.
    #[serde(default)]
    pub pending: bool,
}

/// What a `quota_status` reply adds to the account caches.
pub(crate) struct BrokerStatus {
    pub payload: Value,
    pub wake: Option<String>,
}

#[derive(Clone, Default)]
pub(crate) struct QuotaService(Arc<Inner>);

/// Whether a Manager or worker is running, asked every [`ACTIVITY_CHECK`].
/// Blocking; the loop runs it off the async threads.
pub(crate) type Activity = Arc<dyn Fn() -> bool + Send + Sync>;
pub(crate) type WakeHeld = Arc<dyn Fn(Option<&str>) + Send + Sync>;
/// The `(provider slug, source key)` of every held attempt. Blocking.
pub(crate) type HeldSources = Arc<dyn Fn() -> Vec<(String, String)> + Send + Sync>;
/// The `(provider slug, source key, model)` of every held attempt. Blocking.
pub(crate) type HeldTargets = Arc<dyn Fn() -> Vec<(String, String, Option<String>)> + Send + Sync>;

/// How often the background loop decides whether to poll.
const ACTIVITY_CHECK: Duration = Duration::from_secs(15);
/// Work dispatched through the broker keeps polling on for this long, before
/// its turn shows as running.
const DISPATCH_GRACE: Duration = Duration::from_secs(5 * 60);

#[derive(Default)]
struct Inner {
    estimator: OnceLock<Arc<Estimator>>,
    /// The latest caller's runtime, shared with the probe. It is replaced on
    /// every pickup, so the broker does not hold the first caller's.
    runtime: Arc<Mutex<Option<tokio::runtime::Handle>>>,
    /// Locked only to pick up the broker, never while probing: the broker
    /// itself keeps one probe per provider in flight.
    broker: Mutex<Option<(QuotaSettings, Arc<QuotaBroker>)>>,
    /// Without it (bare surfaces) the broker stays active and reads poll.
    activity: OnceLock<Activity>,
    wake_held: OnceLock<WakeHeld>,
    held_sources: OnceLock<HeldSources>,
    held_targets: OnceLock<HeldTargets>,
    last_dispatch: Mutex<Option<Instant>>,
    /// Non-blocking cap warnings for user-typed turns that went out anyway,
    /// by attempt id, until the session writes them to the chat.
    user_warnings: Mutex<HashMap<String, String>>,
    offline: Arc<OnceLock<OfflineReadings>>,
    /// Per-project accounts, shared with the probe.
    managed: Arc<OnceLock<crate::managed_accounts::ManagedAccounts>>,
    #[cfg(test)]
    test_accounts: Mutex<Option<[ProbeAccount; 3]>>,
    /// A flat share every turn reserves instead of its sized cost, for
    /// tests whose cap arithmetic was written for the old flat 2%.
    #[cfg(test)]
    test_flat_cost: Mutex<Option<f32>>,
    /// Scripted login checks for managed accounts, by account id.
    #[cfg(test)]
    test_managed: Mutex<std::collections::BTreeMap<String, Result<ProbeAccount, ProbeError>>>,
    /// A scripted failure of the Default login check.
    #[cfg(test)]
    test_default_error: Mutex<Option<ProbeError>>,
}

/// An engine builds one RPC surface per transport (in-app, relay, peers), so
/// the service is shared per profile store: otherwise each surface would probe
/// on its own schedule. Weak, so it goes when the last surface does.
static SERVICES: LazyLock<Mutex<HashMap<PathBuf, Weak<Inner>>>> = LazyLock::new(Mutex::default);

impl QuotaService {
    pub(crate) fn shared(store_root: &Path) -> Self {
        let mut services = lock(&SERVICES);
        services.retain(|_, service| service.strong_count() > 0);
        if let Some(inner) = services.get(store_root).and_then(Weak::upgrade) {
            return Self(inner);
        }
        let service = Self::default();
        services.insert(store_root.to_path_buf(), Arc::downgrade(&service.0));
        service
    }

    /// Say how to tell that orchestration is active. The first call wins; every
    /// surface of a profile passes an equivalent one.
    pub(crate) fn set_activity(&self, activity: Activity) {
        let _ = self.0.activity.set(activity);
    }

    /// What a `kind` turn on `provider` running `model` reserves, as a share of
    /// the provider's 5-hour window (see [`crate::quota_costs`]).
    fn turn_cost(&self, provider: Provider, kind: TurnKind, model: Option<&str>) -> f32 {
        self.launch_cost(kind).on(provider, model)
    }

    /// [`Self::turn_cost`] for a launch whose provider is not chosen yet.
    fn launch_cost(&self, kind: TurnKind) -> LaunchCost {
        #[cfg(test)]
        if let Some(flat) = *lock(&self.0.test_flat_cost) {
            return LaunchCost::Share(flat);
        }
        LaunchCost::Turn(kind)
    }

    /// The one broker, holding the saved caps. Changed caps are applied to it
    /// in place, keeping its readings and poll times.
    fn broker(
        &self,
        accounts: &AgentAccounts,
        usage: Option<TokenUsage>,
        store_root: &Path,
    ) -> Result<Arc<QuotaBroker>, String> {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            *lock(&self.0.runtime) = Some(handle);
        }
        let estimator = self.0.estimator.get_or_init(|| {
            Arc::new(Estimator::new(
                Box::new(SystemClock),
                Some(store_root.join(ESTIMATE_FILE)),
            ))
        });
        if let Some(usage) = usage {
            *lock(&estimator.totals) = Some(Arc::new(usage));
        }
        let mut slot = lock(&self.0.broker);
        let settings = quota_settings::load(store_root);
        let mut config = BrokerConfig::default();
        settings.apply_to(&mut config);
        if let Some((saved, broker)) = slot.as_mut() {
            if *saved != settings {
                broker
                    .set_config(config)
                    .map_err(|error| error.to_string())?;
                *saved = settings;
            }
            return Ok(broker.clone());
        }
        let probe = LiveProbe {
            accounts: accounts.clone(),
            runtime: self.0.runtime.clone(),
            estimator: estimator.clone(),
            offline: self.0.offline.clone(),
            managed: self.0.managed.clone(),
        };
        let broker = QuotaBroker::new(
            config,
            Box::new(SystemClock),
            Box::new(probe),
            Box::new(LedgerFallback(estimator.clone())),
        )
        .map_err(|error| error.to_string())?;
        broker.set_orchestration_active(true);
        let broker = Arc::new(broker);
        *slot = Some((settings, broker.clone()));
        self.spawn_poll_loop(&broker);
        Ok(broker)
    }

    fn dispatched_recently(&self) -> bool {
        lock(&self.0.last_dispatch).is_some_and(|at| at.elapsed() < DISPATCH_GRACE)
    }

    /// Poll on the broker's schedule while orchestration is active. Ends with
    /// the broker. Needs a runtime and an activity check, else reads poll.
    fn spawn_poll_loop(&self, broker: &Arc<QuotaBroker>) {
        let (Some(activity), Ok(runtime)) = (
            self.0.activity.get().cloned(),
            tokio::runtime::Handle::try_current(),
        ) else {
            return;
        };
        let (broker, inner) = (Arc::downgrade(broker), Arc::downgrade(&self.0));
        runtime.spawn(async move {
            let mut tick = tokio::time::interval_at(
                tokio::time::Instant::now() + ACTIVITY_CHECK,
                ACTIVITY_CHECK,
            );
            loop {
                tick.tick().await;
                let (Some(broker), Some(inner)) = (broker.upgrade(), inner.upgrade()) else {
                    return;
                };
                let service = Self(inner);
                let activity = activity.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let active = activity() || service.dispatched_recently();
                    // Going idle -> active makes every provider due at once.
                    broker.set_orchestration_active(active);
                    let polled = service.poll_sources(&broker);
                    service.notify_fresh_headroom(&broker, polled);
                })
                .await;
            }
        });
    }

    /// Poll every due source. Sources with held work are named to the broker,
    /// which keeps probing them however long the hold lasts. Blocking.
    pub(crate) fn poll_sources(&self, broker: &QuotaBroker) -> Vec<(Provider, Source)> {
        let held: Vec<(Provider, Source)> = self
            .0
            .held_sources
            .get()
            .map(|held| held())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(provider, source)| {
                Some((Provider::from_slug(&provider)?, Source::from_key(&source)?))
            })
            .collect();
        broker.poll_due_sources_holding(&held)
    }

    /// Wake held work on a provider once any of its sources has a fresh,
    /// account-bound reading with room for at least one held model/group on
    /// that source. Checking held targets prevents both sibling-capped wake
    /// starvation (group A capped while group B resets) and wake spin (waking
    /// a capped group because an unrelated group has room).
    fn notify_fresh_headroom(&self, broker: &QuotaBroker, polled: Vec<(Provider, Source)>) {
        let Some(wake) = self.0.wake_held.get() else {
            return;
        };
        let held_targets: Option<Vec<(Provider, Source, Option<String>)>> =
            self.0.held_targets.get().map(|held| {
                held()
                    .into_iter()
                    .filter_map(|(provider, source, model)| {
                        Some((
                            Provider::from_slug(&provider)?,
                            Source::from_key(&source)?,
                            model,
                        ))
                    })
                    .collect()
            });
        let mut woken = BTreeSet::new();
        for (provider, source) in polled {
            let has_room = match &held_targets {
                Some(targets) => targets
                    .iter()
                    .filter(|(p, s, _)| *p == provider && *s == source)
                    .any(|(_, _, model)| {
                        broker.has_bound_headroom_for_model(
                            provider,
                            &source,
                            model.as_deref(),
                            self.turn_cost(provider, TurnKind::Worker, model.as_deref()),
                        )
                    }),
                None => broker.has_bound_headroom_for_model(
                    provider,
                    &source,
                    None,
                    self.turn_cost(provider, TurnKind::Worker, None),
                ),
            };
            if has_room && woken.insert(provider) {
                wake(Some(provider.slug()));
            }
        }
    }

    async fn default_account(
        &self,
        accounts: &AgentAccounts,
        provider: Provider,
    ) -> Result<ProbeAccount, ProbeError> {
        #[cfg(test)]
        if let Some(error) = lock(&self.0.test_default_error).clone() {
            return Err(error);
        }
        #[cfg(test)]
        if let Some(accounts) = *lock(&self.0.test_accounts) {
            return Ok(accounts[provider as usize]);
        }
        accounts.quota_default_account(harness(provider)).await
    }

    /// Poll what is due. A claim names its source, which is registered first
    /// so the poll (and the background loop after it) reads that login too.
    async fn poll_for_dispatch(
        &self,
        broker: &Arc<QuotaBroker>,
        source: Option<(Provider, &Source)>,
    ) -> Result<(), EngineError> {
        *lock(&self.0.last_dispatch) = Some(Instant::now());
        broker.set_orchestration_active(true);
        if let Some((provider, source)) = source {
            broker.register_source(provider, source);
        }
        let (service, polling) = (self.clone(), broker.clone());
        let polled = tokio::task::spawn_blocking(move || service.poll_sources(&polling))
            .await
            .map_err(|error| EngineError::Other(format!("quota poll: {error}")))?;
        self.notify_fresh_headroom(broker, polled);
        Ok(())
    }

    /// The broker for a read. Polls only a cold broker (nothing read yet) or,
    /// on a surface with no activity check, whatever is due; otherwise the
    /// cached readings are returned at once and the loop keeps them fresh.
    async fn cached(
        &self,
        accounts: &AgentAccounts,
        usage: Option<TokenUsage>,
        store_root: PathBuf,
    ) -> Result<Arc<QuotaBroker>, String> {
        let broker = self.broker(accounts, usage, &store_root)?;
        if self.0.activity.get().is_none() || !broker.has_polled() {
            let polling = broker.clone();
            tokio::task::spawn_blocking(move || polling.poll_due())
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok(broker)
    }

    pub(crate) async fn status(
        &self,
        accounts: &AgentAccounts,
        usage: Option<TokenUsage>,
        store_root: PathBuf,
    ) -> Result<BrokerStatus, String> {
        let broker = self.cached(accounts, usage, store_root).await?;
        Ok(BrokerStatus {
            payload: broker.status_payload(),
            wake: broker.wake_header(),
        })
    }

    pub(crate) async fn headroom(
        &self,
        accounts: &AgentAccounts,
        usage: Option<TokenUsage>,
        store_root: PathBuf,
    ) -> Result<QuotaHeadroom, String> {
        let broker = self.cached(accounts, usage, store_root).await?;
        Ok(broker.headroom())
    }

    /// Select a launch route before creating its chat. The send-time gate
    /// makes the reservation when the command actually reaches the harness.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn admit_launch(
        &self,
        accounts: &AgentAccounts,
        usage: Option<TokenUsage>,
        store_root: PathBuf,
        pinned: HarnessId,
        model: Option<&str>,
        allow_reroute: bool,
        eligible: &[Provider],
        overridden: bool,
    ) -> (LaunchQuota, Option<LaunchReservation>) {
        let Some(pinned) = provider_of(pinned) else {
            return (LaunchQuota::Proceed, None);
        };
        if overridden || !allow_reroute {
            return (LaunchQuota::Proceed, None);
        }
        let Ok(broker) = self.broker(accounts, usage, &store_root) else {
            return (LaunchQuota::Proceed, None);
        };
        if self.poll_for_dispatch(&broker, None).await.is_err() {
            return (LaunchQuota::Proceed, None);
        }
        let mut matched = Vec::new();
        for &provider in eligible {
            if let Ok(account) = self.default_account(accounts, provider).await
                && broker.matches_account(provider, account)
            {
                matched.push(provider);
            }
        }
        match broker.preview_launch_explained(pinned, model, self.launch_cost(TurnKind::Worker), &matched) {
            (Decision::Dispatch(provider), Some(why)) if provider != pinned => {
                (LaunchQuota::Reroute(harness(provider), why), None)
            }
            _ => (LaunchQuota::Proceed, None),
        }
    }
}

#[derive(Clone)]
pub(crate) struct TurnGate {
    service: QuotaService,
    accounts: AgentAccounts,
    store_root: PathBuf,
    store: Arc<mast_sync::DocsStore>,
    /// Per-project accounts, when wired; the pin and the login are read here.
    managed: Option<crate::managed_accounts::ManagedAccounts>,
}

pub(crate) struct TurnPermit {
    broker: Arc<QuotaBroker>,
    /// The reservation this permit releases. An override creates no permit,
    /// so a permit always comes from an admitted check that reserved.
    reservation: Option<u64>,
    pub(crate) account: ProbeAccount,
}

impl TurnPermit {
    pub(crate) fn release(self) {
        if let Some(reservation) = self.reservation {
            self.broker.release(reservation);
        }
    }
}

impl TurnGate {
    pub(crate) fn store_root(&self) -> &Path {
        &self.store_root
    }

    /// The source a submission is judged on and the login behind it. A
    /// managed login is verified from its own home; the Default login from
    /// the live sign-in. When `chat_id` is given the chat's pin is read again
    /// here, so a pin that changed after the run resolved it holds instead of
    /// spending on the wrong login. A warm run keeps its pool, not its token
    /// generation: a live CLI refreshes tokens mid-run.
    async fn route(
        &self,
        provider: Provider,
        chat_id: Option<&str>,
        account_id: Option<&str>,
        warm_account: Option<ProbeAccount>,
    ) -> AccountRoute {
        let harness_id = harness(provider);
        let source = account_id.map_or(Source::Default, |id| Source::Managed(id.to_owned()));
        let login = match (account_id, &self.managed) {
            (None, _) => Some("Default login".to_owned()),
            (Some(id), Some(managed)) => Some(
                managed
                    .label_of(id)
                    .unwrap_or_else(|| "a removed login".into()),
            ),
            (Some(_), None) => None,
        };
        let held = |because: AdmissionVerdict| AccountRoute {
            source: source.clone(),
            account: None,
            unverified_because: Some(because),
            login: login.clone(),
        };
        if let (Some(chat_id), Some(managed)) = (chat_id, &self.managed) {
            let pinned = managed
                .chat_pin(chat_id, harness_id)
                .filter(|pin| !pin.is_empty());
            if pinned.as_deref() != account_id {
                return held(AdmissionVerdict::PinCleared);
            }
        }
        let verified = match account_id {
            None => self.service.default_account(&self.accounts, provider).await,
            Some(id) => self.managed_account(harness_id, id).await,
        };
        let account = match verified {
            Ok(account) => account,
            Err(ProbeError::AccountRemoved) => return held(AdmissionVerdict::AccountRemoved),
            Err(ProbeError::KeychainUnreadable) => {
                return held(AdmissionVerdict::KeychainUnreadable);
            }
            Err(ProbeError::NeedsSignIn) => return held(AdmissionVerdict::NeedsSignIn),
            Err(_) => {
                return AccountRoute {
                    source,
                    account: None,
                    unverified_because: None,
                    login,
                };
            }
        };
        if warm_account.is_some_and(|original| !account.same_pool(&original)) {
            return held(AdmissionVerdict::AccountMismatch);
        }
        AccountRoute {
            source,
            account: Some(account),
            unverified_because: None,
            login,
        }
    }

    async fn managed_account(
        &self,
        harness_id: HarnessId,
        account_id: &str,
    ) -> Result<ProbeAccount, ProbeError> {
        #[cfg(test)]
        if let Some(scripted) = lock(&self.service.0.test_managed).get(account_id) {
            return scripted.clone();
        }
        let managed = self.managed.as_ref().ok_or_else(|| {
            ProbeError::Unavailable("per-project accounts are not available".into())
        })?;
        self.accounts
            .quota_managed_account(managed, harness_id, account_id)
            .await
    }

    /// One re-poll of the source when its last reading came from another
    /// login, so a login change is read before the claim decides.
    async fn repoll_if_changed(
        &self,
        broker: &Arc<QuotaBroker>,
        provider: Provider,
        route: &AccountRoute,
    ) {
        let Some(account) = route.account else {
            // A stale chat pin or warm-session pool mismatch is local to that
            // chat. Only a source-wide credential failure invalidates its data.
            if matches!(route.unverified_because,
                Some(AdmissionVerdict::NeedsSignIn | AdmissionVerdict::TokenExpired
                    | AdmissionVerdict::AccountRemoved))
            {
                broker.invalidate_reading(provider, &route.source);
            }
            return;
        };
        if !broker.account_changed(provider, &route.source, account) {
            return;
        }
        let (polling, source) = (broker.clone(), route.source.clone());
        let _ =
            tokio::task::spawn_blocking(move || polling.poll_source_now(provider, &source)).await;
    }

    /// Admit a provider submission on its own source. `account_id` is the
    /// managed login the chat resolved to (`None` is the Default login).
    #[cfg(test)]
    pub(crate) async fn claim(
        &self,
        attempt: SubmissionAttempt<'_>,
        harness_id: HarnessId,
        model: Option<&str>,
        account_id: Option<&str>,
        warm_account: Option<ProbeAccount>,
        usage: Option<TokenUsage>,
    ) -> Result<Option<TurnPermit>, EngineError> {
        self.claim_scoped(attempt, harness_id, model, account_id, warm_account, usage, false)
            .await
    }

    /// [`Self::claim`] under a quota override when `overridden`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn claim_scoped(
        &self,
        attempt: SubmissionAttempt<'_>,
        harness_id: HarnessId,
        model: Option<&str>,
        account_id: Option<&str>,
        warm_account: Option<ProbeAccount>,
        usage: Option<TokenUsage>,
        overridden: bool,
    ) -> Result<Option<TurnPermit>, EngineError> {
        if harness_id == HarnessId::Mock {
            return Ok(None);
        }
        if self.store.quota_attempt_state(attempt.attempt_id)?
            == Some(mast_sync::QuotaAttemptState::Claimed)
        {
            return Err(EngineError::QuotaAlreadyClaimed);
        }
        if provider_untracked(harness_id) {
            return self.record_untracked(&attempt, harness_id);
        }
        let Some(provider) = provider_of(harness_id) else {
            return self.unavailable(&attempt, harness_id, None);
        };
        if overridden {
            // "Ignore quota limits" turns quota management off for this scope:
            // no probe, no reading, no login check, never a hold. A Codex turn
            // still counts against the reading it spends from (C15).
            let permit = self.record_overridden(&attempt, harness_id, provider)?;
            let kind = match attempt.origin {
                mast_proto::TurnOrigin::User => TurnKind::UserMessage,
                _ => attempt.job,
            };
            self.count_unadmitted_turn(provider, account_id, None, model, usage, kind);
            return Ok(permit);
        }
        if let Some(readings) = self.service.0.offline.get() {
            // The offline fixture stands in for the broker: a turn is admitted
            // while its harness reads under the cap, and held otherwise.
            let room = lock(readings).get(&harness_id).is_some_and(|&(used, cap)| used < cap);
            return if room {
                self.record_untracked(&attempt, harness_id)
            } else {
                self.unavailable(&attempt, harness_id, Some(provider))
            };
        }
        let Ok(broker) = self.service.broker(&self.accounts, usage, &self.store_root) else {
            return self.unavailable(&attempt, harness_id, Some(provider));
        };
        let source = account_id.map_or(Source::Default, |id| Source::Managed(id.to_owned()));
        if self
            .service
            .poll_for_dispatch(&broker, Some((provider, &source)))
            .await
            .is_err()
        {
            return self.unavailable(&attempt, harness_id, Some(provider));
        }
        let route = self
            .route(provider, Some(attempt.chat_id), account_id, warm_account)
            .await;
        self.repoll_if_changed(&broker, provider, &route).await;
        let kind = match attempt.origin {
            mast_proto::TurnOrigin::User => TurnKind::UserMessage,
            _ => attempt.job,
        };
        match claim_submission(
            &broker,
            &self.store,
            &attempt,
            provider,
            &route,
            model,
            self.service.turn_cost(provider, kind, model),
        )? {
            SubmissionQuota::Proceed { reservation } => {
                let account = route
                    .account
                    .expect("broker reserves only for a verified account");
                Ok(Some(TurnPermit {
                    broker,
                    reservation,
                    account,
                }))
            }
            SubmissionQuota::Hold(admission) => {
                let reason = hold_reason(&admission);
                let recovery = admission.verdict.recovery().map(|step| {
                    format!(
                        " Login: {}. {step}",
                        route.login.as_deref().unwrap_or("unknown")
                    )
                });
                Err(EngineError::QuotaHeld(format!(
                    "Provider request held for {}. {} cap: {reason}.{} The queued turn will stay on its assigned route.",
                    provider.harness_id(),
                    format_args!("{:.0}%", admission.cap * 100.0),
                    recovery.unwrap_or_default(),
                )))
            }
            SubmissionQuota::UserOverride(admission) => {
                // The user's own message goes out on the chat's own route. The
                // cap only earns a warning; the provider refuses if it must.
                lock(&self.service.0.user_warnings).insert(
                    attempt.attempt_id.to_owned(),
                    user_warning(provider.harness_id(), &admission),
                );
                self.count_unadmitted_turn(provider, account_id, route.account, model, None, kind);
                Ok(None)
            }
            SubmissionQuota::AlreadyClaimed => Err(EngineError::QuotaAlreadyClaimed),
        }
    }

    /// A Codex turn that goes out without admission (a user-typed turn past
    /// the cap, a quota override) is still spend the next admission must see:
    /// reserve it unchecked and count it for the measured turn cost (C15).
    /// Never polls, never holds; a source with no reading yet is skipped.
    fn count_unadmitted_turn(
        &self,
        provider: Provider,
        account_id: Option<&str>,
        account: Option<ProbeAccount>,
        model: Option<&str>,
        usage: Option<TokenUsage>,
        kind: TurnKind,
    ) {
        if provider != Provider::Codex || self.service.0.offline.get().is_some() {
            return;
        }
        let Ok(broker) = self.service.broker(&self.accounts, usage, &self.store_root) else { return };
        let source = account_id.map_or(Source::Default, |id| Source::Managed(id.to_owned()));
        broker.reserve_turn_unchecked(provider, &source, account, model, self.service.turn_cost(provider, kind, model));
    }

    /// Reserve a steer's cost on the chat's route, charged to `run_account`
    /// (the account the live run was admitted on) when known. A steer goes into a turn
    /// that was already admitted, so it is never held; the reservation keeps
    /// the next admission from missing its spend until a reading covers it.
    pub(crate) fn reserve_steer(
        &self,
        harness_id: HarnessId,
        model: Option<&str>,
        account_id: Option<&str>,
        run_account: Option<ProbeAccount>,
        usage: Option<TokenUsage>,
    ) -> Option<u64> {
        if harness_id == HarnessId::Mock || self.service.0.offline.get().is_some() {
            return None;
        }
        let provider = provider_of(harness_id)?;
        let broker = self.service.broker(&self.accounts, usage, &self.store_root).ok()?;
        let source = account_id.map_or(Source::Default, |id| Source::Managed(id.to_owned()));
        Some(broker.reserve_unchecked(
            provider,
            &source,
            run_account,
            model,
            self.service.turn_cost(provider, TurnKind::Steer, model),
        ))
    }

    /// The warning for a user-typed turn that went out past a cap, once.
    pub(crate) fn take_user_warning(&self, attempt_id: &str) -> Option<String> {
        lock(&self.service.0.user_warnings).remove(attempt_id)
    }

    /// No quota authority for this route. An agent-led turn is held; a turn
    /// the user typed is sent, recorded as unchecked, with a non-blocking note.
    fn unavailable(
        &self,
        attempt: &SubmissionAttempt<'_>,
        harness: HarnessId,
        provider: Option<Provider>,
    ) -> Result<Option<TurnPermit>, EngineError> {
        if attempt.origin == mast_proto::TurnOrigin::User {
            let permit = self.record_untracked(attempt, harness)?;
            let name = provider.map_or_else(|| format!("{harness:?}"), |p| p.harness_id().to_owned());
            lock(&self.service.0.user_warnings).insert(
                attempt.attempt_id.to_owned(),
                format!(
                    "Mast could not check {name}'s quota (no quota authority is available). Your message was sent anyway; the provider refuses it if its own limit is reached."
                ),
            );
            return Ok(permit);
        }
        self.hold_unavailable(attempt, harness, provider)
    }

    /// Admission for optional provider work such as title generation. A
    /// refusal is only a deferral: nothing is persisted, so it never keeps a
    /// hold open or wakes a queue. The caller releases the permit when done.
    pub(crate) async fn admit_optional(
        &self,
        harness_id: HarnessId,
        model: Option<&str>,
        account_id: Option<&str>,
        usage: Option<TokenUsage>,
    ) -> Result<Option<TurnPermit>, String> {
        if harness_id == HarnessId::Mock {
            return Ok(None);
        }
        if provider_untracked(harness_id) {
            return Ok(None);
        }
        let provider = provider_of(harness_id)
            .ok_or_else(|| format!("the route {harness_id:?} has no verified quota authority"))?;
        let broker = self
            .service
            .broker(&self.accounts, usage, &self.store_root)?;
        let source = account_id.map_or(Source::Default, |id| Source::Managed(id.to_owned()));
        if self
            .service
            .poll_for_dispatch(&broker, Some((provider, &source)))
            .await
            .is_err()
        {
            return Err("no quota reading is available".into());
        }
        let route = self.route(provider, None, account_id, None).await;
        self.repoll_if_changed(&broker, provider, &route).await;
        let checked = broker.dispatch_on_source_for_model(
            provider,
            &route.source,
            route.account,
            route.unverified_because,
            model,
            self.service.turn_cost(provider, TurnKind::Optional, model),
        );
        match (checked.reservation, route.account) {
            (Some(reservation), Some(account)) => Ok(Some(TurnPermit {
                broker,
                reservation: Some(reservation),
                account,
            })),
            (Some(reservation), None) => {
                broker.release(reservation);
                Err("the account could not be verified".into())
            }
            (None, _) => Err(format!("{:?}", checked.verdict)),
        }
    }

    /// A harness with no quota provider starts without a cap check. The claim
    /// and its receipt are still written, so a replay is free and the turn is
    /// on record as untracked rather than silently unchecked.
    fn record_untracked(
        &self,
        attempt: &SubmissionAttempt<'_>,
        harness: HarnessId,
    ) -> Result<Option<TurnPermit>, EngineError> {
        let receipt = serde_json::json!({
            "provider": null,
            "harness": harness,
            "verdict": "provider_untracked",
        });
        let operation = self
            .store
            .quota_operation(attempt.chat_id, attempt.operation_id)?;
        let claimed = self.store.claim_quota_attempt_checked(
            &mast_sync::QuotaAttemptRecord {
                attempt_id: attempt.attempt_id,
                operation_id: operation.as_deref().unwrap_or(attempt.operation_id),
                chat_id: attempt.chat_id,
                receipt: &receipt.to_string(),
            },
            attempt.command_id,
        )?;
        match claimed {
            mast_sync::QuotaWrite::Written => Ok(None),
            mast_sync::QuotaWrite::AlreadyClaimed => Err(EngineError::QuotaAlreadyClaimed),
            mast_sync::QuotaWrite::Mismatch => Err(EngineError::QuotaMismatch),
        }
    }

    /// A turn under a quota override starts with no quota check at all. The
    /// claim and its receipt are still written so a replay is free.
    fn record_overridden(
        &self,
        attempt: &SubmissionAttempt<'_>,
        harness: HarnessId,
        provider: Provider,
    ) -> Result<Option<TurnPermit>, EngineError> {
        let receipt = serde_json::json!({
            "provider": provider.slug(),
            "harness": harness,
            "verdict": "overridden",
        });
        let operation = self
            .store
            .quota_operation(attempt.chat_id, attempt.operation_id)?;
        let claimed = self.store.claim_quota_attempt_checked(
            &mast_sync::QuotaAttemptRecord {
                attempt_id: attempt.attempt_id,
                operation_id: operation.as_deref().unwrap_or(attempt.operation_id),
                chat_id: attempt.chat_id,
                receipt: &receipt.to_string(),
            },
            attempt.command_id,
        )?;
        match claimed {
            mast_sync::QuotaWrite::Written => Ok(None),
            mast_sync::QuotaWrite::AlreadyClaimed => Err(EngineError::QuotaAlreadyClaimed),
            mast_sync::QuotaWrite::Mismatch => Err(EngineError::QuotaMismatch),
        }
    }

    fn hold_unavailable(
        &self,
        attempt: &SubmissionAttempt<'_>,
        harness: HarnessId,
        provider: Option<Provider>,
    ) -> Result<Option<TurnPermit>, EngineError> {
        let receipt = serde_json::json!({
            "provider": provider.map(Provider::slug),
            "harness": harness,
            "verdict": "authority_unavailable",
        });
        let operation = self
            .store
            .quota_operation(attempt.chat_id, attempt.operation_id)?;
        let held = self
            .store
            .save_quota_hold_checked(&mast_sync::QuotaAttemptRecord {
                attempt_id: attempt.attempt_id,
                operation_id: operation.as_deref().unwrap_or(attempt.operation_id),
                chat_id: attempt.chat_id,
                receipt: &receipt.to_string(),
            })?;
        Err(match held {
            mast_sync::QuotaWrite::Written => EngineError::QuotaHeld(format!(
                "Provider request held. The route {harness:?} has no verified quota authority.",
            )),
            mast_sync::QuotaWrite::AlreadyClaimed => EngineError::QuotaAlreadyClaimed,
            mast_sync::QuotaWrite::Mismatch => EngineError::QuotaMismatch,
        })
    }
}

/// The non-blocking notice for a user turn that went out although an agent
/// turn would have been held. Only a cap is a cap; a login or reading problem
/// says what it is.
pub(crate) fn user_warning(harness: &str, admission: &AccountAdmission) -> String {
    let reason = hold_reason(admission);
    match admission.verdict {
        AdmissionVerdict::Capped | AdmissionVerdict::Reserved => format!(
            "{harness} is past Mast's {:.0}% quota cap ({reason}). Your message was sent anyway.",
            admission.cap * 100.0,
        ),
        _ => format!(
            "Mast could not check {harness}'s quota ({reason}). Your message was sent anyway; the provider refuses it if its own limit is reached."
        ),
    }
}

/// The human reason a submission is held, or a user-typed one warned about.
fn hold_reason(admission: &AccountAdmission) -> String {
    match admission.verdict {
        AdmissionVerdict::AccountUnverified => "the account could not be verified".into(),
        AdmissionVerdict::AccountMismatch => {
            "the reading belongs to a different login".into()
        }
        AdmissionVerdict::NeedsSignIn => "sign-in is required".into(),
        AdmissionVerdict::ReadingMissing => "no quota reading is available".into(),
        AdmissionVerdict::ReadingIncomplete => {
            // The plan and the windows that did arrive say what the
            // provider sent, so a hold is diagnosable from its text.
            match admission.reading_detail.as_deref() {
                Some(detail) => {
                    format!("the quota reading lacks a required window ({detail})")
                }
                None => "the quota reading lacks a required window".into(),
            }
        }
        AdmissionVerdict::ReadingStale => "the quota reading is stale".into(),
        AdmissionVerdict::Capped => {
            "the next request would exceed the effective cap".into()
        }
        AdmissionVerdict::Reserved => "the submission could not be reserved".into(),
        AdmissionVerdict::TokenExpired => "the login's access token expired".into(),
        AdmissionVerdict::KeychainUnreadable => {
            "the login's credentials could not be read".into()
        }
        AdmissionVerdict::AccountRemoved => "the chat's login was removed".into(),
        AdmissionVerdict::PinCleared => "the chat's login changed".into(),
    }
}

/// The launch service's view of the broker.
struct LaunchGate {
    service: QuotaService,
    accounts: AgentAccounts,
    sessions: crate::sessions::SessionsEngine,
    store_root: PathBuf,
}

#[async_trait::async_trait]
impl crate::work_outline_launch::LaunchQuotaGate for LaunchGate {
    async fn admit(
        &self,
        harness: HarnessId,
        model: Option<&str>,
        allow_reroute: bool,
        read_only: bool,
        space_id: &str,
        work_items: &[String],
    ) -> (LaunchQuota, Option<LaunchReservation>) {
        let overridden = self.override_for(space_id, work_items).is_some();
        let eligible: Vec<_> = self
            .sessions
            .enabled_harnesses()
            .into_iter()
            .filter(|id| !read_only || mast_harness::capabilities(*id).read_only)
            .filter_map(provider_of)
            .collect();
        self.service
            .admit_launch(
                &self.accounts,
                self.sessions.token_usage(),
                self.store_root.clone(),
                harness,
                model,
                allow_reroute,
                &eligible,
                overridden,
            )
            .await
    }

    fn override_for(
        &self,
        space_id: &str,
        work_items: &[String],
    ) -> Option<crate::quota_settings::QuotaOverride> {
        quota_settings::load(&self.store_root)
            .override_for(space_id, work_items, chrono::Utc::now())
            .cloned()
    }
}

/// Dispatch worker launches through the broker, and poll in the background
/// while a Manager or worker has a turn running.
pub(crate) fn wire_launch_quota(
    service: &QuotaService,
    launch: &crate::work_outline_launch::WorkItemLaunchService,
    accounts: &AgentAccounts,
    sessions: &crate::sessions::SessionsEngine,
    doc_host: &crate::doc_host::DocHost,
    workspace: &crate::workspace_host::WorkspaceHost,
) {
    let store = doc_host.quota_store();
    if let Some(managed) = sessions.managed_accounts() {
        let _ = service.0.managed.set(managed);
    }
    service.set_activity(sessions.quota_activity(store.clone()));
    let _ = service.0.wake_held.set(doc_host.quota_waker());
    // Weak, like the waker: a retired engine must be able to drop its store.
    let held_store = Arc::downgrade(&store);
    let _ = service.0.held_sources.set(Arc::new(move || {
        held_store
            .upgrade()
            .and_then(|store| store.quota_held_sources().ok())
            .unwrap_or_default()
    }));
    let held_targets_store = Arc::downgrade(&store);
    let _ = service.0.held_targets.set(Arc::new(move || {
        held_targets_store
            .upgrade()
            .and_then(|store| store.quota_held_targets().ok())
            .unwrap_or_default()
    }));
    sessions.set_turn_quota(TurnGate {
        service: service.clone(),
        accounts: accounts.clone(),
        store_root: workspace.store_root().to_path_buf(),
        store,
        managed: sessions.managed_accounts(),
    });
    launch.set_quota_gate(Arc::new(LaunchGate {
        service: service.clone(),
        accounts: accounts.clone(),
        sessions: sessions.clone(),
        store_root: workspace.store_root().to_path_buf(),
    }));
}

type OfflineReadings = Mutex<HashMap<HarnessId, (f64, f64)>>;

/// Device-local quota fixture for integration tests. It suppresses live
/// probes, and unsupplied readings stay unknown.
#[doc(hidden)]
pub struct OfflineQuotaFixture(QuotaService);

impl OfflineQuotaFixture {
    pub(crate) fn new(store_root: &Path) -> Self {
        let service = QuotaService::shared(store_root);
        let _ = service.0.offline.set(Mutex::default());
        Self(service)
    }

    pub fn set_reading(&self, harness: HarnessId, used: f64, cap: f64) {
        lock(self.0.0.offline.get().expect("offline quota fixture installed")).insert(harness, (used, cap));
    }
}

/// What credit fallback and the hard-cap drain read of the broker. It never
/// builds or polls the broker (the launch and status paths do that): with none
/// yet, or no reading for a provider, everything is unknown. Each answer is
/// an in-memory read of the broker's last readings and the reservations
/// launches hold (see [`LaunchReservation`]), so nothing here touches the disk.
pub(crate) struct QuotaView(QuotaService);

impl QuotaView {
    pub(crate) fn new(service: QuotaService) -> Self {
        Self(service)
    }

    /// The provider `harness` runs on, its used share (reservations included)
    /// and its hard cap, as fractions of the account's quota.
    fn reading(&self, harness: HarnessId, model: Option<&str>) -> Option<(Option<f64>, f64)> {
        if let Some(readings) = self.0.0.offline.get() {
            return lock(readings).get(&harness).map(|&(used, cap)| (Some(used), cap));
        }
        let provider = provider_of(harness)?;
        let broker = lock(&self.0.0.broker).as_ref().map(|(_, broker)| broker.clone())?;
        let cap = f64::from(broker.config().hard_cap_for(provider));
        Some((
            broker
                .effective_fraction_for_model(provider, model)
                .map(f64::from),
            cap,
        ))
    }
}

impl crate::credit_fallback::Headroom for QuotaView {
    /// The share left under the hard cap on a harness's Default login. The
    /// broker reads one account per provider, so a managed account is unknown.
    fn headroom(
        &self,
        account: crate::credit_fallback::AccountRef<'_>,
        model: Option<&str>,
    ) -> Option<f64> {
        if account.account_id.is_some() {
            return None;
        }
        let (used, cap) = self.reading(account.harness, model)?;
        Some(cap - used?)
    }
}

impl crate::worker_swap::DrainQuota for QuotaView {
    fn used_and_cap(&self, harness: HarnessId) -> Option<(Option<f64>, Option<f64>)> {
        // Pinned work never fails over (it freezes until its provider has
        // room), so under that policy the hard-cap drain has no cap to act on.
        let pinned = lock(&self.0.0.broker).as_ref()
            .is_some_and(|(_, broker)| broker.config().policy == mast_proto::ProviderQuotaPolicy::PinnedFreeze);
        if pinned {
            return None;
        }
        self.reading(harness, None)
            .map(|(used, cap)| (used, Some(cap)))
    }
}

/// The share of a provider a launch holds until it starts. Dropping it keeps
/// the reservation (it ages out or the next poll replaces it); [`Self::release`]
/// gives it back at once.
pub(crate) struct LaunchReservation(Box<dyn FnOnce() + Send + Sync>);

impl LaunchReservation {
    #[cfg(test)]
    pub(crate) fn new(release: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self(Box::new(release))
    }

    pub(crate) fn release(self) {
        (self.0)();
    }
}

/// What a worker launch may do, per the broker.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum LaunchQuota {
    /// Keep the requested launch route. Submission still requires admission.
    Proceed,
    /// BalancedFailover prefers this provider for the launch. The asked-for
    /// one may still fit under its hard cap (`why.pinned_fits`); a launch that
    /// must stay on its harness then proceeds.
    Reroute(HarnessId, crate::quota_broker::RerouteWhy),
    /// Do not launch; the message says why and when to retry.
    #[cfg(test)]
    Refuse(String),
}

/// A flat launch cost for tests that size windows by hand.
#[cfg(test)]
const LAUNCH_COST: f32 = 0.02;

pub(crate) fn provider_of(id: HarnessId) -> Option<Provider> {
    Provider::ALL.into_iter().find(|p| harness(*p) == id)
}

/// A harness whose turns start without a quota check: one with no quota
/// provider in the static mapping. Decided from the harness alone, never from
/// a read: a Claude Code, Codex, or Antigravity route that cannot be mapped or
/// read still holds.
pub(crate) fn provider_untracked(harness_id: HarnessId) -> bool {
    !matches!(
        harness_id,
        HarnessId::Mock | HarnessId::ClaudeCode | HarnessId::Codex | HarnessId::Antigravity
    ) && provider_of(harness_id).is_none()
}

#[cfg(test)]
fn pct(fraction: f32) -> String {
    format!("{:.0}%", fraction * 100.0)
}

#[cfg(test)]
fn launch_decision(
    broker: &QuotaBroker,
    policy: mast_proto::ProviderQuotaPolicy,
    pinned: Provider,
) -> LaunchQuota {
    broker
        .set_config(BrokerConfig {
            policy,
            ..broker.config()
        })
        .unwrap();
    launch_decision_reserved(broker, pinned, true, &Provider::ALL).0
}

/// [`LaunchQuota`] with the id of the reservation the decision took, if any.
#[cfg(test)]
fn launch_decision_reserved(
    broker: &QuotaBroker,
    pinned: Provider,
    allow_reroute: bool,
    eligible: &[Provider],
) -> (LaunchQuota, Option<u64>) {
    let (decision, reservation, cfg) = if allow_reroute {
        broker.dispatch_configured(pinned, LAUNCH_COST, eligible)
    } else {
        broker.dispatch_exact_configured(pinned, LAUNCH_COST)
    };
    let quota = match decision {
        Decision::Dispatch(provider) if provider == pinned => LaunchQuota::Proceed,
        Decision::Dispatch(provider) => LaunchQuota::Reroute(
            harness(provider),
            crate::quota_broker::RerouteWhy {
                pinned_fits: true,
                pinned_below_soft: false,
                detail: String::new(),
            },
        ),
        Decision::Freeze { provider, fraction } => LaunchQuota::Refuse(format!(
            "Launch held: {} is at {} of its quota and needs a fresh reading with room under its {} cap.",
            provider.slug(),
            fraction.map_or("an unknown share".into(), pct),
            pct(cfg.cap_for(cfg.policy, provider)),
        )),
        Decision::PauseAll { resume_at } => LaunchQuota::Refuse(format!(
            "Launch refused: no provider has quota headroom under its hard cap ({} for {}).{} \
             Retry then.",
            pct(cfg.hard_cap_for(pinned)),
            pinned.slug(),
            resume_at.map_or(String::new(), |at| format!(
                " Earliest room: {}.",
                at.format("%H:%M UTC")
            )),
        )),
    };
    (quota, reservation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota_broker::MockClock;
    use mast_proto::ProviderQuotaPolicy;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    struct Totals(Arc<AtomicU64>);
    impl TokenTotals for Totals {
        fn total_since(&self, _: Provider, _: DateTime<Utc>) -> Option<u64> {
            Some(self.0.load(Ordering::SeqCst))
        }
    }
    struct Shared(Arc<MockClock>);
    impl Clock for Shared {
        fn now(&self) -> DateTime<Utc> {
            self.0.now()
        }
    }

    fn rig() -> (Estimator, Arc<MockClock>, Arc<AtomicU64>) {
        let clock = Arc::new(MockClock::new(Utc::now()));
        let tokens = Arc::new(AtomicU64::new(1_000));
        let estimator = Estimator::new(Box::new(Shared(clock.clone())), None);
        *lock(&estimator.totals) = Some(Arc::new(Totals(tokens.clone())));
        (estimator, clock, tokens)
    }

    fn reading(used: f32) -> ProbeReading {
        ProbeReading {
            windows: vec![ScopedUsageWindow {
                used_fraction: used,
                ..Default::default()
            }],
            credit_budget_fraction: None,
        }
    }

    #[test]
    fn estimate_scales_the_last_good_probe_by_token_growth() {
        let (estimator, clock, tokens) = rig();
        assert_eq!(estimator.estimate(Provider::Codex), None, "never probed");
        estimator.record(Provider::Codex, &reading(0.25));
        assert_eq!(estimator.estimate(Provider::Codex), Some(0.25));
        tokens.store(2_000, Ordering::SeqCst);
        assert_eq!(estimator.estimate(Provider::Codex), Some(0.5));
        tokens.store(500, Ordering::SeqCst);
        assert_eq!(estimator.estimate(Provider::Codex), Some(0.25));
        tokens.store(1_000_000, Ordering::SeqCst);
        assert_eq!(estimator.estimate(Provider::Codex), Some(1.0));
        assert_eq!(estimator.estimate(Provider::ClaudeCode), None);
        clock.advance(Duration::from_secs(5 * 60 * 60));
        assert_eq!(estimator.estimate(Provider::Codex), None, "too old");
    }

    #[test]
    fn estimate_is_unknown_without_tokens_to_scale_from() {
        let (estimator, _clock, tokens) = rig();
        tokens.store(0, Ordering::SeqCst);
        estimator.record(Provider::Codex, &reading(0.25));
        tokens.store(1_000, Ordering::SeqCst);
        assert_eq!(estimator.estimate(Provider::Codex), None);
        let no_ledger = Estimator::new(Box::new(SystemClock), None);
        no_ledger.record(Provider::Codex, &reading(0.25));
        assert_eq!(no_ledger.estimate(Provider::Codex), None);
    }

    /// A local usage service answering every request with `reply`, and the
    /// request lines it saw.
    async fn fake_usage(
        reply: Arc<Mutex<(u16, &'static str)>>,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/usage", listener.local_addr().unwrap());
        let requests: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = requests.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buffer = [0u8; 4096];
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                lock(&seen).push(request.lines().next().unwrap_or_default().to_string());
                let (status, body) = *lock(&reply);
                let response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        (url, requests)
    }

    /// Never answers claude, reporting each request for it; answers codex at
    /// once.
    async fn hanging_claude() -> (String, tokio::sync::mpsc::UnboundedReceiver<()>) {
        let (asked, claude_asked) = tokio::sync::mpsc::unbounded_channel();
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buffer = [0u8; 4096];
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                if String::from_utf8_lossy(&buffer[..read]).starts_with("GET /claude") {
                    held.push(stream);
                    let _ = asked.send(());
                    continue;
                }
                let body = r#"{"rate_limit":{"primary_window":{"used_percent":25.0,"limit_window_seconds":18000},"secondary_window":{"used_percent":10.0,"limit_window_seconds":604800}}}"#;
                let response = format!(
                    "HTTP/1.1 200 X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        (url, claude_asked)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hanging_provider_does_not_block_another_status_read() {
        let root = tempfile::tempdir().unwrap();
        let (accounts, _) = signed_in(root.path());
        let (url, mut claude_asked) = hanging_claude().await;
        accounts.set_usage_urls(&format!("{url}/claude"), &format!("{url}/codex"));
        let service = QuotaService::default();
        let first = tokio::spawn({
            let (service, accounts) = (service.clone(), accounts.clone());
            let root = root.path().to_path_buf();
            async move { service.status(&accounts, None, root).await.map(|_| ()) }
        });
        // The first read now has claude's probe in flight.
        claude_asked.recv().await.unwrap();
        // Well inside the 15 s probe timeouts.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let status = service
                    .status(&accounts, None, root.path().to_path_buf())
                    .await
                    .unwrap();
                if status.payload["providers"]["codex"]["used"] == 0.25 {
                    assert!(status.payload["providers"]["claude"]["used"].is_null());
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("a read waited on the hanging provider");
        assert!(!first.is_finished(), "claude was still in flight");
        assert!(claude_asked.try_recv().is_err(), "claude was asked once");
        first.abort();
    }

    fn signed_in(root: &std::path::Path) -> (AgentAccounts, [PathBuf; 2]) {
        let claude = root.join("claude");
        let codex = root.join("codex");
        std::fs::create_dir_all(&claude).unwrap();
        std::fs::create_dir_all(&codex).unwrap();
        let files = [claude.join(".credentials.json"), codex.join("auth.json")];
        std::fs::write(
            &files[0],
            r#"{"claudeAiOauth":{"accessToken":"a","refreshToken":"single-use","expiresAt":0}}"#,
        )
        .unwrap();
        std::fs::write(
            &files[1],
            r#"{"tokens":{"access_token":"b","refresh_token":"single-use"}}"#,
        )
        .unwrap();
        let accounts = AgentAccounts::new(crate::agent_accounts::AgentAccountsConfig {
            data_dir: root.join("data"),
            claude_config_file: claude.join(".claude.json"),
            claude_config_dir: claude,
            codex_home: codex,
            cursor_sdk_auth_file: root.join("cursor.json"),
        });
        (accounts, files)
    }

    #[tokio::test]
    async fn a_rejected_sign_in_is_reported_and_never_refreshed() {
        // Without a refresh token a rejected token really needs a sign-in.
        let root = tempfile::tempdir().unwrap();
        let (accounts, files) = signed_in(root.path());
        std::fs::write(
            &files[0],
            r#"{"claudeAiOauth":{"accessToken":"a","expiresAt":0}}"#,
        )
        .unwrap();
        std::fs::write(&files[1], r#"{"tokens":{"access_token":"b"}}"#).unwrap();
        let before = files.clone().map(|f| std::fs::read(f).unwrap());
        let (url, requests) = fake_usage(Arc::new(Mutex::new((401, "{}")))).await;
        accounts.set_usage_urls(&url, &url);
        let status = QuotaService::default()
            .status(&accounts, None, root.path().to_path_buf())
            .await
            .unwrap();
        for provider in ["claude", "codex"] {
            let seen = &status.payload["providers"][provider];
            assert_eq!(seen["signIn"], true, "{seen}");
            assert!(seen["used"].is_null(), "{seen}");
        }
        let requests = lock(&requests).clone();
        assert_eq!(requests.len(), 2, "one read per provider: {requests:?}");
        assert!(
            requests.iter().all(|r| r.starts_with("GET /usage ")),
            "{requests:?}"
        );
        assert_eq!(files.map(|f| std::fs::read(f).unwrap()), before);
        assert!(
            !root.path().join("data/agent-accounts").exists(),
            "no slot is saved"
        );
    }

    #[tokio::test]
    async fn an_expired_token_the_cli_can_refresh_is_stale_not_signed_out() {
        let root = tempfile::tempdir().unwrap();
        let (accounts, _) = signed_in(root.path());
        let (url, _) = fake_usage(Arc::new(Mutex::new((401, "{}")))).await;
        accounts.set_usage_urls(&url, &url);
        let status = QuotaService::default()
            .status(&accounts, None, root.path().to_path_buf())
            .await
            .unwrap();
        for provider in ["claude", "codex"] {
            let seen = &status.payload["providers"][provider];
            assert!(seen["signIn"].is_null(), "{seen}");
            assert!(seen["used"].is_null(), "{seen}");
        }
    }

    #[test]
    fn the_estimate_anchor_survives_a_restart() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(ESTIMATE_FILE);
        let (tokens, clock) = (
            Arc::new(AtomicU64::new(1_000)),
            Arc::new(MockClock::new(Utc::now())),
        );
        let first = Estimator::new(Box::new(Shared(clock.clone())), Some(path.clone()));
        *lock(&first.totals) = Some(Arc::new(Totals(tokens.clone())));
        first.record(Provider::Codex, &reading(0.25));
        let second = Estimator::new(Box::new(Shared(clock)), Some(path));
        *lock(&second.totals) = Some(Arc::new(Totals(tokens.clone())));
        tokens.store(2_000, Ordering::SeqCst);
        assert_eq!(second.estimate(Provider::Codex), Some(0.5));
    }

    #[tokio::test]
    async fn reads_are_throttled_and_wake_only_above_the_soft_cap() {
        const CLAUDE_HIGH: &str = r#"{"five_hour":{"utilization":80.0,"resets_at":null},"seven_day":{"utilization":10.0,"resets_at":null}}"#;
        let root = tempfile::tempdir().unwrap();
        let (accounts, _) = signed_in(root.path());
        let (url, requests) = fake_usage(Arc::new(Mutex::new((200, CLAUDE_HIGH)))).await;
        accounts.set_usage_urls(&url, &url);
        let service = QuotaService::default();
        let read = || service.status(&accounts, None, root.path().to_path_buf());
        let status = read().await.unwrap();
        assert_eq!(status.payload["providers"]["claude"]["used"], 0.8);
        assert_eq!(
            status.wake.as_deref(),
            Some("quota: claude 80% (soft cap 78%)")
        );
        read().await.unwrap();
        assert_eq!(lock(&requests).len(), 2, "nothing was due the second time");
        let headroom = service
            .headroom(&accounts, None, root.path().to_path_buf())
            .await
            .unwrap();
        let claude = headroom
            .providers
            .iter()
            .find(|p| p.harness == "claude-code")
            .unwrap();
        assert_eq!(claude.windows[0].used_fraction, 0.8);

        // Changed caps take effect on the next read.
        let settings = QuotaSettings {
            soft_cap: 0.82,
            ..Default::default()
        };
        quota_settings::save(root.path(), &settings).unwrap();
        assert_eq!(read().await.unwrap().wake, None);
        assert_eq!(lock(&requests).len(), 2, "saving caps does not probe early");
    }

    struct Fixed([Option<f32>; 3]);
    impl UsageProbe for Fixed {
        fn probe(&self, provider: Provider) -> Result<ProbeReading, ProbeError> {
            self.0[provider as usize]
                .map(reading)
                .ok_or(ProbeError::NeedsSignIn)
        }
    }
    struct NoFallback;
    impl LocalUsageFallback for NoFallback {
        fn local_fraction(&self, _: Provider) -> Option<f32> {
            None
        }
    }

    /// Antigravity, Claude, Codex usage; `None` is signed out.
    fn polled(usage: [Option<f32>; 3]) -> QuotaBroker {
        let clock = Arc::new(MockClock::new(Utc::now()));
        let broker = QuotaBroker::new(
            BrokerConfig::default(),
            Box::new(Shared(clock)),
            Box::new(Fixed(usage)),
            Box::new(NoFallback),
        )
        .unwrap();
        broker.set_orchestration_active(true);
        broker.poll_due();
        broker
    }

    #[test]
    fn pinned_freeze_refuses_a_launch_past_the_cap_and_names_why() {
        let broker = polled([None, Some(0.95), Some(0.1)]);
        let verdict = launch_decision(
            &broker,
            ProviderQuotaPolicy::PinnedFreeze,
            Provider::ClaudeCode,
        );
        let LaunchQuota::Refuse(why) = verdict else {
            panic!("{verdict:?}")
        };
        assert!(
            why.contains("claude is") && why.contains("95%") && why.contains("85%"),
            "{why}"
        );
        let ok = launch_decision(&broker, ProviderQuotaPolicy::PinnedFreeze, Provider::Codex);
        assert_eq!(ok, LaunchQuota::Proceed);
    }

    fn rerouted(quota: &LaunchQuota) -> Option<HarnessId> {
        match quota {
            LaunchQuota::Reroute(to, _) => Some(*to),
            _ => None,
        }
    }

    /// Balanced failover sticks to the current provider while it is under the
    /// soft cap, so a launch pinned to a healthy Claude can still be moved.
    /// The explanation says so, with figures, and that Claude still fits.
    #[test]
    fn a_sticky_reroute_says_the_pinned_provider_still_fits() {
        let broker = polled([Some(0.3), Some(0.2), Some(0.1)]);
        broker
            .set_config(BrokerConfig {
                policy: ProviderQuotaPolicy::BalancedFailover,
                ..broker.config()
            })
            .unwrap();
        // Codex becomes the current provider.
        let (decision, _) = broker.preview_launch_explained(Provider::Codex, None, LAUNCH_COST, &Provider::ALL);
        assert_eq!(decision, Decision::Dispatch(Provider::Codex));
        assert_eq!(broker.current_provider(), Some(Provider::Codex));
        let (decision, why) =
            broker.preview_launch_explained(Provider::ClaudeCode, None, LAUNCH_COST, &Provider::ALL);
        assert_eq!(decision, Decision::Dispatch(Provider::Codex));
        let why = why.expect("the launch moved");
        assert!(why.pinned_fits, "{why:?}");
        for part in ["preferred Codex", "current provider, kept while under the 78% soft cap", "Claude Code", "20%", "Claude Code fits (usage 20% + 0% in flight + 2% launch cost = 22% vs the 85% hard cap)"] {
            assert!(why.detail.contains(part), "{part}: {}", why.detail);
        }
        assert!(!why.detail.contains("over its cap"), "{}", why.detail);
        assert_eq!(broker.status_payload()["current"], "codex");

        // Past the hard cap the explanation says that instead.
        let capped = polled([Some(0.1), Some(0.9), Some(0.3)]);
        capped
            .set_config(BrokerConfig {
                policy: ProviderQuotaPolicy::BalancedFailover,
                ..capped.config()
            })
            .unwrap();
        let (_, why) = capped.preview_launch_explained(Provider::ClaudeCode, None, LAUNCH_COST, &Provider::ALL);
        let why = why.expect("the launch moved");
        assert!(!why.pinned_fits && why.detail.contains("Claude Code is capped (usage 90%"), "{why:?}");
    }

    /// 84% fits an 85% cap with no launch cost, not with the 2% one.
    #[test]
    fn a_cost_edge_launch_is_not_held_for_being_over_the_cap() {
        let broker = polled([Some(0.5), Some(0.84), Some(0.1)]);
        broker
            .set_config(BrokerConfig {
                policy: ProviderQuotaPolicy::BalancedFailover,
                ..broker.config()
            })
            .unwrap();
        let (_, why) = broker.preview_launch_explained(Provider::ClaudeCode, None, LAUNCH_COST, &Provider::ALL);
        let why = why.expect("moved");
        assert!(!why.pinned_fits, "{why:?}");
        assert!(why.detail.contains("fits only without the launch cost"), "{}", why.detail);
        assert!(why.detail.contains("2% launch cost"), "{}", why.detail);
        let (_, free) = broker.preview_launch_explained(Provider::ClaudeCode, None, 0.0, &Provider::ALL);
        assert!(free.is_none_or(|why| why.pinned_fits));
    }

    #[test]
    fn balanced_failover_moves_a_launch_to_the_most_headroom() {
        let broker = polled([Some(0.5), Some(0.9), Some(0.1)]);
        let verdict = launch_decision(
            &broker,
            ProviderQuotaPolicy::BalancedFailover,
            Provider::ClaudeCode,
        );
        assert_eq!(rerouted(&verdict), Some(HarnessId::Codex));
        let none = polled([Some(0.9), Some(0.9), Some(0.9)]);
        assert!(matches!(
            launch_decision(
                &none,
                ProviderQuotaPolicy::BalancedFailover,
                Provider::Codex
            ),
            LaunchQuota::Refuse(_)
        ));
    }

    #[test]
    fn read_only_quota_failover_skips_unsupported_harnesses() {
        let broker = polled([Some(0.1), Some(0.9), Some(0.5)]);
        let policy = ProviderQuotaPolicy::BalancedFailover;
        assert_eq!(
            rerouted(&launch_decision(&broker, policy, Provider::ClaudeCode)),
            Some(HarnessId::Antigravity),
        );
        let read_only: Vec<_> = Provider::ALL
            .into_iter()
            .filter(|p| mast_harness::capabilities(harness(*p)).read_only)
            .collect();
        assert_eq!(
            rerouted(&launch_decision_reserved(&broker, Provider::ClaudeCode, true, &read_only).0),
            Some(HarnessId::Codex),
        );
    }

    #[test]
    fn unknown_usage_holds_a_launch_without_reserving() {
        let broker = polled([None, None, None]);
        for policy in [
            ProviderQuotaPolicy::PinnedFreeze,
            ProviderQuotaPolicy::BalancedFailover,
        ] {
            broker
                .set_config(BrokerConfig {
                    policy,
                    ..broker.config()
                })
                .unwrap();
            let (verdict, reservation) =
                launch_decision_reserved(&broker, Provider::Codex, true, &Provider::ALL);
            assert!(matches!(verdict, LaunchQuota::Refuse(_)));
            assert!(reservation.is_none());
        }
    }

    #[test]
    fn a_launch_reserves_so_the_next_one_sees_it() {
        let broker = polled([None, Some(0.80), None]);
        // Two 2-point reservations fit between the sample and the 85% cap.
        let verdicts: Vec<_> = (0..3)
            .map(|_| {
                launch_decision(
                    &broker,
                    ProviderQuotaPolicy::PinnedFreeze,
                    Provider::ClaudeCode,
                )
            })
            .collect();
        assert!(
            verdicts[..2].iter().all(|v| *v == LaunchQuota::Proceed),
            "{verdicts:?}"
        );
        assert!(
            matches!(verdicts[2], LaunchQuota::Refuse(_)),
            "{verdicts:?}"
        );
        assert!(
            broker.status_payload()["providers"]["claude"]["inflight"]
                .as_f64()
                .unwrap()
                > 0.0
        );
    }

    #[test]
    fn surfaces_of_one_profile_share_a_service() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let first = QuotaService::shared(a.path());
        assert!(Arc::ptr_eq(&first.0, &QuotaService::shared(a.path()).0));
        assert!(!Arc::ptr_eq(&first.0, &QuotaService::shared(b.path()).0));
        let weak = Arc::downgrade(&first.0);
        drop(first);
        assert!(weak.upgrade().is_none(), "the registry keeps nothing alive");
    }

    #[test]
    fn the_ledger_sum_is_per_harness_and_windowed() {
        use mast_proto::token_usage::{TokenCounts, UsageMeasurement};
        let root = tempfile::tempdir().unwrap();
        let usage = TokenUsage::open(root.path()).unwrap();
        for (chat, harness, input) in [("a", "codex", 10), ("b", "claude-code", 500)] {
            let request: mast_proto::RunRequest = serde_json::from_value(serde_json::json!({
                "prompt": "p", "cwd": root.path(), "sandbox": "read-only",
                "attachments": [], "harness": harness,
            }))
            .unwrap();
            usage.begin(chat, chat, &request, "Conversation");
            usage.observe(
                chat,
                &mast_proto::AgentEvent::UsageMeasurement {
                    measurement: UsageMeasurement {
                        id: chat.into(),
                        model: Some("m".into()),
                        scope: "turn".into(),
                        counts: TokenCounts {
                            input,
                            output: 2,
                            ..Default::default()
                        },
                    },
                },
            );
        }
        let hour_ago = Utc::now() - chrono::Duration::hours(1);
        assert_eq!(usage.total_since(Provider::Codex, hour_ago), Some(12));
        assert_eq!(usage.total_since(Provider::ClaudeCode, hour_ago), Some(502));
        assert_eq!(usage.total_since(Provider::Antigravity, hour_ago), Some(0));
        let later = Utc::now() + chrono::Duration::hours(1);
        assert_eq!(usage.total_since(Provider::Codex, later), Some(0));
    }
}

#[cfg(test)]
mod entry_point_tests;
