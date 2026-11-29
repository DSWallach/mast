//! Provider quota broker: decides where work may run given each provider's
//! plan usage, in-flight reservations and the project's cap mode.
//!
//! The broker is pure state plus injected edges (clock, probe, local-usage
//! fallback) so it is unit-testable on a mock clock. It never refreshes
//! OAuth tokens: probes are read-only, and a probe that finds a single-use
//! token expired marks the provider `needs_sign_in` instead of refreshing it.
//!
//! - `BalancedFailover`: dispatch is weighted by headroom below `hard_cap`;
//!   stay on the current provider until it reaches `soft_cap` and another one
//!   below `soft_cap` has room; pause when no provider is eligible.
//! - `PinnedFreeze`: never fail over; answer `Freeze` when the work would
//!   pass `freeze_cap`. Checkpointing and notifying are the caller's job.
//!
//! Unknown usage is never read as 0%: a provider that was never polled, or
//! whose probe failed with no local estimate, is ineligible, and so is one
//! that needs sign-in (even with a local estimate).

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError, RwLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use mast_proto::{ProviderQuotaPolicy, ScopedUsageWindow};
use serde_json::{json, Value};

use crate::quota_probes::{ProviderHeadroom, QuotaHeadroom};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Provider {
    Antigravity,
    ClaudeCode,
    Codex,
}

impl Provider {
    pub const ALL: [Provider; 3] = [Provider::Antigravity, Provider::ClaudeCode, Provider::Codex];

    pub fn slug(self) -> &'static str {
        match self {
            Provider::Antigravity => "agy",
            Provider::ClaudeCode => "claude",
            Provider::Codex => "codex",
        }
    }

    /// The harness id that keys per-provider settings.
    pub fn harness_id(self) -> &'static str {
        match self {
            Provider::Antigravity => "antigravity",
            Provider::ClaudeCode => "claude-code",
            Provider::Codex => "codex",
        }
    }
}

pub trait Clock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

pub struct SystemClock;
impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// Test clock advanced by hand.
pub struct MockClock(Mutex<DateTime<Utc>>);
impl MockClock {
    pub fn new(start: DateTime<Utc>) -> Self {
        Self(Mutex::new(start))
    }
    pub fn advance(&self, by: Duration) {
        let mut now = self.0.lock().unwrap();
        *now += chrono::Duration::from_std(by).unwrap();
    }
}
impl Clock for MockClock {
    fn now(&self) -> DateTime<Utc> {
        *self.0.lock().unwrap()
    }
}

#[derive(Debug, Clone, Default)]
pub struct ProbeReading {
    pub windows: Vec<ScopedUsageWindow>,
    pub credit_budget_fraction: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeError {
    /// The single-use token needs a refresh; the broker must not do it.
    NeedsSignIn,
    Unavailable(String),
}

/// Read-only provider usage probe. Implementations must never refresh or
/// rotate OAuth tokens.
pub trait UsageProbe: Send + Sync {
    fn probe(&self, provider: Provider) -> Result<ProbeReading, ProbeError>;
}

/// Local fallback (token-usage.sqlite3) used when a probe fails: the used
/// fraction of the provider's budget estimated from recorded token usage.
pub trait LocalUsageFallback: Send + Sync {
    fn local_fraction(&self, provider: Provider) -> Option<f32>;
}

#[derive(Debug, Clone, Copy)]
pub struct BrokerConfig {
    pub hard_cap: f32,
    pub soft_cap: f32,
    pub freeze_cap: f32,
    /// Per-provider hard caps, indexed by `Provider as usize`; `None` uses
    /// `hard_cap`. Read through [`BrokerConfig::hard_cap_for`].
    pub provider_hard_caps: [Option<f32>; 3],
    pub poll_interval: Duration,
    pub agy_poll_interval: Duration,
    /// Longest any reservation counts, whether or not probes succeed. Must
    /// exceed both poll intervals and be at most [`MAX_RESERVATION_TTL`].
    pub reservation_ttl: Duration,
}

impl Default for BrokerConfig {
    fn default() -> Self {
        Self {
            hard_cap: 0.85,
            soft_cap: 0.78,
            freeze_cap: 0.90,
            provider_hard_caps: [None; 3],
            poll_interval: Duration::from_secs(90),
            agy_poll_interval: Duration::from_secs(180),
            reservation_ttl: Duration::from_secs(600),
        }
    }
}

/// Longest allowed poll interval.
pub const MAX_POLL_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// Longest allowed reservation TTL.
pub const MAX_RESERVATION_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// A reading older than this many poll intervals takes no new work.
const STALE_AFTER_INTERVALS: i32 = 3;

impl BrokerConfig {
    /// Caps must satisfy `0 < soft_cap < hard_cap < freeze_cap <= 1`, each
    /// per-provider hard cap included. Poll intervals must be non-zero and at
    /// most [`MAX_POLL_INTERVAL`]; `reservation_ttl` must be longer than both
    /// and at most [`MAX_RESERVATION_TTL`]. The bounds keep every time sum in
    /// the broker in range.
    pub fn validate(&self) -> Result<(), InvalidBrokerConfig> {
        let ordered = |hard: f32| {
            0.0 < self.soft_cap
                && self.soft_cap < hard
                && hard < self.freeze_cap
                && self.freeze_cap <= 1.0
        };
        let hard_caps =
            std::iter::once(self.hard_cap).chain(self.provider_hard_caps.into_iter().flatten());
        for hard_cap in hard_caps {
            if !ordered(hard_cap) {
                return Err(InvalidBrokerConfig::Caps {
                    soft_cap: self.soft_cap,
                    hard_cap,
                    freeze_cap: self.freeze_cap,
                });
            }
        }
        let intervals = [self.poll_interval, self.agy_poll_interval];
        for interval in intervals {
            if interval.is_zero() || interval > MAX_POLL_INTERVAL {
                return Err(InvalidBrokerConfig::PollInterval { interval });
            }
        }
        let ttl = self.reservation_ttl;
        if intervals.iter().any(|interval| ttl <= *interval) || ttl > MAX_RESERVATION_TTL {
            return Err(InvalidBrokerConfig::ReservationTtl { ttl });
        }
        Ok(())
    }

    /// The hard cap a provider is held to under balanced failover.
    pub fn hard_cap_for(&self, provider: Provider) -> f32 {
        self.provider_hard_caps[provider as usize].unwrap_or(self.hard_cap)
    }

    /// Where pinned freeze stops: the provider's own hard cap when the user
    /// set one, else `freeze_cap`.
    pub fn pinned_cap_for(&self, provider: Provider) -> f32 {
        self.provider_hard_caps[provider as usize].unwrap_or(self.freeze_cap)
    }

    fn interval(&self, provider: Provider) -> Duration {
        match provider {
            Provider::Antigravity => self.agy_poll_interval,
            _ => self.poll_interval,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InvalidBrokerConfig {
    Caps {
        soft_cap: f32,
        hard_cap: f32,
        freeze_cap: f32,
    },
    PollInterval {
        interval: Duration,
    },
    ReservationTtl {
        ttl: Duration,
    },
}

impl std::fmt::Display for InvalidBrokerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Caps {
                soft_cap,
                hard_cap,
                freeze_cap,
            } => write!(
                f,
                "quota caps must satisfy 0 < soft < hard < freeze <= 1 (soft {soft_cap}, hard {hard_cap}, freeze {freeze_cap})"
            ),
            Self::PollInterval { interval } => write!(
                f,
                "quota poll intervals must be above zero and at most {MAX_POLL_INTERVAL:?} (got {interval:?})"
            ),
            Self::ReservationTtl { ttl } => write!(
                f,
                "the reservation TTL must be longer than both poll intervals and at most {MAX_RESERVATION_TTL:?} (got {ttl:?})"
            ),
        }
    }
}

impl std::error::Error for InvalidBrokerConfig {}

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    Dispatch(Provider),
    /// No provider can take the work now. `resume_at` says what to do next.
    /// It is a hint to decide again, never a promise of room.
    ///
    /// - `Some(later)`: the earliest time that may change: a window reset, a
    ///   reservation ageing out or expiring, or the next poll for usage that
    ///   is unknown or has no known reset.
    /// - `Some(now)`: a poll is due (never polled, reading gone stale, just
    ///   reactivated, or overdue). Run `poll_due`, then decide again, with a
    ///   minimum delay between attempts: `poll_due` does nothing while
    ///   orchestration is inactive, so retrying at once could spin.
    /// - `None`: waiting alone cannot help. Every provider needs sign-in, or
    ///   the cost is more than any of their caps. Not permanent: a sign-in
    ///   (seen by a later poll) or a smaller cost changes the answer, so keep
    ///   polling rather than park the work for good.
    PauseAll {
        resume_at: Option<DateTime<Utc>>,
    },
    /// PinnedFreeze cannot continue: the work would pass the pinned cap
    /// ([`BrokerConfig::pinned_cap_for`]), or the provider needs sign-in or
    /// its usage is unknown or stale. `fraction` is the last usage before this
    /// work (it can be under the cap when the cost is what does not fit);
    /// `None` when unknown.
    Freeze {
        provider: Provider,
        fraction: Option<f32>,
    },
}

#[derive(Debug, Default)]
struct ProviderState {
    reading: Option<ProbeReading>,
    last_polled: Option<DateTime<Utc>>,
    needs_sign_in: bool,
    fallback_fraction: Option<f32>,
    /// Smooth weighted round-robin credit.
    wrr: f32,
}

#[derive(Debug, Clone, Copy)]
struct Reservation {
    provider: Provider,
    fraction: f32,
    taken_at: DateTime<Utc>,
}

#[derive(Default)]
struct State {
    active: bool,
    providers: BTreeMap<Provider, ProviderState>,
    /// Dispatched work that probes may not reflect yet.
    reservations: BTreeMap<u64, Reservation>,
    next_reservation: u64,
    current: Option<Provider>,
    /// Providers with a probe in flight, indexed by `Provider as usize`.
    polling: [bool; 3],
}

impl State {
    fn inflight(&self, provider: Provider) -> f32 {
        self.reservations
            .values()
            .filter(|r| r.provider == provider)
            .map(|r| r.fraction)
            .sum()
    }

    /// Used fraction including reservations; `None` when unknown.
    fn effective(&self, provider: Provider) -> Option<f32> {
        let used = self.providers.get(&provider).and_then(used_fraction)?;
        Some(used + self.inflight(provider))
    }

    /// `effective`, withheld from providers that must not take new work.
    fn dispatchable(&self, provider: Provider) -> Option<f32> {
        let needs_sign_in = self
            .providers
            .get(&provider)
            .is_some_and(|p| p.needs_sign_in);
        self.effective(provider).filter(|_| !needs_sign_in)
    }
}

/// Clears a provider's in-flight mark, also when its probe panics.
struct Flight<'a> {
    broker: &'a QuotaBroker,
    provider: Provider,
}

impl Drop for Flight<'_> {
    fn drop(&mut self) {
        let mut state = self
            .broker
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.polling[self.provider as usize] = false;
    }
}

pub struct QuotaBroker {
    /// Written only with the state lock held, so one decision sees one config.
    config: RwLock<BrokerConfig>,
    clock: Box<dyn Clock>,
    probe: Box<dyn UsageProbe>,
    fallback: Box<dyn LocalUsageFallback>,
    state: Mutex<State>,
}

/// Every usage figure behind a provider, with the reset that clears it when
/// one is known. Empty when usage is unknown.
///
/// Account-wide figures (account-wide windows, per-window credit budgets and
/// the reading's own `credit_budget_fraction`) cap the provider for any work.
/// Window scope is deliberately ignored: a dispatch does not say which model
/// the work will use, so an exhausted model-family window caps the whole
/// provider too. This can hold back work another model could have taken, but never
/// sends work into an exhausted window.
fn usage_sources(p: &ProviderState) -> Vec<(f32, Option<DateTime<Utc>>)> {
    let Some(reading) = &p.reading else {
        return p.fallback_fraction.map(|f| (f, None)).into_iter().collect();
    };
    let windows = reading.windows.iter().flat_map(|w| {
        std::iter::once(w.used_fraction)
            .chain(w.credit_budget_fraction)
            .map(|f| (f, w.resets_at))
    });
    windows
        .chain(reading.credit_budget_fraction.map(|f| (f, None)))
        .collect()
}

/// The highest usage figure. A reading with no figures, or with a non-finite
/// one, is unknown rather than 0%.
fn used_fraction(p: &ProviderState) -> Option<f32> {
    let sources = usage_sources(p);
    if sources.iter().any(|(f, _)| !f.is_finite()) {
        return None;
    }
    sources.into_iter().map(|(f, _)| f).reduce(f32::max)
}

/// Two decimals, widened to f64 first so `0.85` does not print as
/// `0.8500000238418579`.
fn percent(fraction: f32) -> Value {
    json!((f64::from(fraction) * 100.0).round() / 100.0)
}

/// Whether a provider at `fraction` can take `cost` under `cap`.
fn fits(fraction: f32, cost: f32, cap: f32) -> bool {
    // The second test matters at zero cost: a provider exactly at the cap
    // passes `fraction + cost <= cap` but has no headroom, so it is capped.
    fraction + cost <= cap && fraction < cap
}

impl QuotaBroker {
    pub fn new(
        config: BrokerConfig,
        clock: Box<dyn Clock>,
        probe: Box<dyn UsageProbe>,
        fallback: Box<dyn LocalUsageFallback>,
    ) -> Result<Self, InvalidBrokerConfig> {
        config.validate()?;
        Ok(Self {
            config: RwLock::new(config),
            clock,
            probe,
            fallback,
            state: Mutex::new(State::default()),
        })
    }

    pub fn config(&self) -> BrokerConfig {
        *self.config.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Change caps or timing in place. Readings, poll times and reservations
    /// are kept, so a settings save does not probe early.
    pub fn set_config(&self, config: BrokerConfig) -> Result<(), InvalidBrokerConfig> {
        config.validate()?;
        let _state = self.lock_state();
        *self.config.write().unwrap_or_else(PoisonError::into_inner) = config;
        Ok(())
    }

    fn interval(&self, provider: Provider) -> chrono::Duration {
        chrono::Duration::from_std(self.config().interval(provider)).unwrap()
    }

    fn reservation_ttl(&self) -> chrono::Duration {
        chrono::Duration::from_std(self.config().reservation_ttl).unwrap()
    }

    /// The state with expired reservations already dropped. Every access goes
    /// through here, so the TTL holds even when nothing is polling.
    fn lock_state(&self) -> MutexGuard<'_, State> {
        let mut state = self.state.lock().unwrap();
        let now = self.clock.now();
        let ttl = self.reservation_ttl();
        state.reservations.retain(|_, r| now - r.taken_at < ttl);
        state
    }

    /// Polling happens only while orchestration is active. Reactivating makes
    /// every provider due and its old reading stale, so nothing is dispatched
    /// until `poll_due` has read it again.
    pub fn set_orchestration_active(&self, active: bool) {
        let mut state = self.lock_state();
        if active && !state.active {
            for provider in state.providers.values_mut() {
                provider.last_polled = None;
            }
        }
        state.active = active;
    }

    /// Whether orchestration is active, so `poll_due` probes.
    pub fn is_active(&self) -> bool {
        self.lock_state().active
    }

    /// Whether any provider has been polled yet. A cold broker has nothing
    /// to show, so the first read polls once even when orchestration is idle.
    pub fn has_polled(&self) -> bool {
        self.lock_state()
            .providers
            .values()
            .any(|p| p.last_polled.is_some())
    }

    /// Whether a provider has no reading recent enough to dispatch on.
    fn is_stale(&self, state: &State, provider: Provider, now: DateTime<Utc>) -> bool {
        let max_age = self.interval(provider) * STALE_AFTER_INTERVALS;
        state
            .providers
            .get(&provider)
            .and_then(|p| p.last_polled)
            .is_none_or(|at| now - at > max_age)
    }

    /// The usage new work is judged on: `None` unless the provider is signed
    /// in with a known, fresh reading.
    fn dispatchable(&self, state: &State, provider: Provider, now: DateTime<Utc>) -> Option<f32> {
        state
            .dispatchable(provider)
            .filter(|_| !self.is_stale(state, provider, now))
    }

    /// Poll every provider whose interval has elapsed, in parallel, and block
    /// until those probes finish. Returns the providers polled. A no-op while
    /// orchestration is inactive.
    ///
    /// Each provider has at most one probe in flight: a concurrent call skips
    /// it and returns without waiting. The lock is not held while probing, so
    /// reads see the last data, and each result as soon as it arrives.
    ///
    /// A successful probe drops that provider's reservations that are at least
    /// one poll interval old: the reading has had time to include their usage,
    /// so keeping them would count it twice. Younger ones are kept. A failed
    /// probe drops none; `reservation_ttl` bounds how long a reservation that
    /// is never released can hold headroom while probes keep failing.
    pub fn poll_due(&self) -> Vec<Provider> {
        let now = self.clock.now();
        let due: Vec<Provider> = {
            let mut state = self.lock_state();
            if !state.active {
                return Vec::new();
            }
            let due: Vec<Provider> = Provider::ALL
                .into_iter()
                .filter(|p| !state.polling[*p as usize])
                .filter(|p| {
                    state
                        .providers
                        .get(p)
                        .and_then(|s| s.last_polled)
                        .is_none_or(|at| now - at >= self.interval(*p))
                })
                .collect();
            for provider in &due {
                state.polling[*provider as usize] = true;
            }
            due
        };
        std::thread::scope(|scope| {
            for provider in &due {
                scope.spawn(move || self.poll_one(*provider, now));
            }
        });
        due
    }

    /// Probe one provider outside the lock and apply its result at once.
    fn poll_one(&self, provider: Provider, now: DateTime<Utc>) {
        let _flight = Flight {
            broker: self,
            provider,
        };
        let result = self.probe.probe(provider);
        let fallback = match result {
            Ok(_) => None,
            Err(_) => self.fallback.local_fraction(provider),
        };
        let mut state = self.lock_state();
        if result.is_ok() {
            let max_age = self.interval(provider);
            state
                .reservations
                .retain(|_, r| r.provider != provider || now - r.taken_at < max_age);
        }
        let entry = state.providers.entry(provider).or_default();
        entry.last_polled = Some(now);
        match result {
            Ok(reading) => {
                entry.reading = Some(reading);
                entry.needs_sign_in = false;
                entry.fallback_fraction = None;
            }
            Err(error) => {
                entry.reading = None;
                entry.needs_sign_in = error == ProbeError::NeedsSignIn;
                entry.fallback_fraction = fallback;
            }
        }
    }

    /// Reserve `fraction` of a provider for work in flight, so concurrent
    /// dispatches see it before the next poll. Returns a reservation id.
    pub fn reserve(&self, provider: Provider, fraction: f32) -> u64 {
        let now = self.clock.now();
        let mut state = self.lock_state();
        Self::reserve_locked(&mut state, provider, fraction, now)
    }

    fn reserve_locked(
        state: &mut State,
        provider: Provider,
        fraction: f32,
        now: DateTime<Utc>,
    ) -> u64 {
        state.next_reservation += 1;
        let id = state.next_reservation;
        state.reservations.insert(
            id,
            Reservation {
                provider,
                fraction,
                taken_at: now,
            },
        );
        id
    }

    /// A no-op for a reservation already released, aged out or expired.
    pub fn release(&self, id: u64) {
        self.lock_state().reservations.remove(&id);
    }

    /// Used fraction including in-flight reservations; `None` when unknown.
    pub fn effective_fraction(&self, provider: Provider) -> Option<f32> {
        self.lock_state().effective(provider)
    }

    /// Choose where the next unit of work runs, without reserving anything.
    pub fn decide(&self, policy: ProviderQuotaPolicy, pinned: Provider) -> Decision {
        let now = self.clock.now();
        let mut state = self.lock_state();
        self.decide_locked(&mut state, policy, pinned, 0.0, now, |_| true)
    }

    /// Decide and, on dispatch, reserve `cost` under one lock, so a burst of
    /// spawns sees each other's reservations. Under either policy, work that
    /// would pass the cap (`hard_cap` balanced, `freeze_cap` pinned) is not
    /// dispatched. Returns the decision and the reservation id when one was
    /// taken.
    pub fn dispatch(
        &self,
        policy: ProviderQuotaPolicy,
        pinned: Provider,
        cost: f32,
    ) -> (Decision, Option<u64>) {
        self.dispatch_where(policy, pinned, cost, |_| true)
    }

    pub(crate) fn dispatch_where(
        &self,
        policy: ProviderQuotaPolicy,
        pinned: Provider,
        cost: f32,
        allowed: impl Fn(Provider) -> bool,
    ) -> (Decision, Option<u64>) {
        let now = self.clock.now();
        let mut state = self.lock_state();
        let decision = self.decide_locked(&mut state, policy, pinned, cost, now, allowed);
        let id = match decision {
            Decision::Dispatch(provider) => {
                Some(Self::reserve_locked(&mut state, provider, cost, now))
            }
            _ => None,
        };
        (decision, id)
    }

    fn decide_locked(
        &self,
        state: &mut State,
        policy: ProviderQuotaPolicy,
        pinned: Provider,
        cost: f32,
        now: DateTime<Utc>,
        allowed: impl Fn(Provider) -> bool,
    ) -> Decision {
        match policy {
            ProviderQuotaPolicy::PinnedFreeze => match self.dispatchable(state, pinned, now) {
                Some(fraction) if allowed(pinned) && fits(fraction, cost, self.config().pinned_cap_for(pinned)) => {
                    Decision::Dispatch(pinned)
                }
                _ => Decision::Freeze {
                    provider: pinned,
                    fraction: state.effective(pinned),
                },
            },
            ProviderQuotaPolicy::BalancedFailover => self.decide_balanced(state, cost, now, allowed),
        }
    }

    fn decide_balanced(
        &self, state: &mut State, cost: f32, now: DateTime<Utc>, allowed: impl Fn(Provider) -> bool,
    ) -> Decision {
        let cfg = self.config();
        let mut headroom: Vec<(Provider, f32)> = Provider::ALL
            .into_iter()
            .filter(|p| allowed(*p))
            .filter_map(|p| self.dispatchable(state, p, now).map(|f| (p, f)))
            .filter(|(p, f)| fits(*f, cost, cfg.hard_cap_for(*p)))
            .map(|(p, f)| (p, cfg.hard_cap_for(p) - f))
            .collect();
        if headroom.is_empty() {
            let resume_at = Provider::ALL
                .into_iter()
                .filter(|p| allowed(*p))
                .filter_map(|p| self.room_again_at(state, p, cost, now))
                .min();
            return Decision::PauseAll { resume_at };
        }
        // Sticky: leave the current provider only once it is at or past the
        // soft cap and another one with room is still below it, and then pick
        // among those. When every provider with room is past the soft cap,
        // stay put; moving between them would only alternate.
        let current = state
            .current
            .filter(|c| headroom.iter().any(|(p, _)| p == c));
        if let Some(current) = current {
            let below_soft = |p: Provider| state.effective(p).is_some_and(|f| f < cfg.soft_cap);
            if below_soft(current) || !headroom.iter().any(|(p, _)| below_soft(*p)) {
                return Decision::Dispatch(current);
            }
            headroom.retain(|(p, _)| below_soft(*p));
        }
        // Smooth weighted round-robin over headroom.
        let total: f32 = headroom.iter().map(|(_, h)| h).sum();
        for (provider, weight) in &headroom {
            state.providers.entry(*provider).or_default().wrr += weight;
        }
        let chosen = headroom
            .iter()
            .max_by(|a, b| {
                let wa = state.providers[&a.0].wrr;
                let wb = state.providers[&b.0].wrr;
                wa.total_cmp(&wb).then(b.0.cmp(&a.0))
            })
            .map(|(p, _)| *p)
            .expect("headroom is non-empty");
        state.providers.entry(chosen).or_default().wrr -= total;
        state.current = Some(chosen);
        Decision::Dispatch(chosen)
    }

    /// The earliest time a provider capped for `cost` may fit it. Every capped
    /// window must have reset (so the latest of those resets governs) and
    /// enough reservations must have aged out or expired. Usage with no future reset
    /// (credit budget, local estimate, stale window) can next change at the
    /// next poll, as can unknown usage; a stale provider is due now. `None` if
    /// waiting cannot help: it needs sign-in or the cost is above its cap.
    fn room_again_at(
        &self,
        state: &State,
        provider: Provider,
        cost: f32,
        now: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        let cap = self.config().hard_cap_for(provider);
        let entry = state.providers.get(&provider);
        if entry.is_some_and(|p| p.needs_sign_in) || !fits(0.0, cost, cap) {
            return None;
        }
        let Some(entry) = entry.filter(|_| !self.is_stale(state, provider, now)) else {
            return Some(now);
        };
        let interval = self.interval(provider);
        let next_poll = entry.last_polled.map_or(now, |at| at + interval).max(now);
        if used_fraction(entry).is_none() {
            return Some(next_poll);
        }
        let usage: Vec<(f32, DateTime<Utc>)> = usage_sources(entry)
            .into_iter()
            .map(|(f, reset)| (f, reset.filter(|at| *at > now).unwrap_or(next_poll)))
            .collect();
        let reserved: Vec<(f32, DateTime<Utc>)> = state
            .reservations
            .values()
            .filter(|r| r.provider == provider)
            .map(|r| {
                // The first successful poll at that age, or the TTL if sooner.
                let aged_out = (r.taken_at + interval).max(next_poll);
                (
                    r.fraction,
                    aged_out.min(r.taken_at + self.reservation_ttl()),
                )
            })
            .collect();
        let mut times: Vec<DateTime<Utc>> =
            usage.iter().chain(&reserved).map(|(_, at)| *at).collect();
        times.sort();
        times.into_iter().find(|t| {
            let used = usage
                .iter()
                .filter(|(_, at)| at > t)
                .fold(0.0, |max, (f, _)| f32::max(max, *f));
            let inflight: f32 = reserved
                .iter()
                .filter(|(_, at)| at > t)
                .map(|(f, _)| f)
                .sum();
            fits(used + inflight, cost, cap)
        })
    }

    /// One-line wake header, present only when a provider is above the soft cap.
    pub fn wake_header(&self) -> Option<String> {
        let state = self.lock_state();
        let parts: Vec<String> = Provider::ALL
            .into_iter()
            .filter_map(|p| {
                let f = state.effective(p)?;
                (f >= self.config().soft_cap).then(|| format!("{} {:.0}%", p.slug(), f * 100.0))
            })
            .collect();
        (!parts.is_empty()).then(|| {
            format!(
                "quota: {} (soft cap {:.0}%)",
                parts.join(", "),
                self.config().soft_cap * 100.0
            )
        })
    }

    /// Each provider's last windows or estimate, for the headroom bars.
    pub fn headroom(&self) -> QuotaHeadroom {
        let state = self.lock_state();
        let providers = Provider::ALL
            .into_iter()
            .map(|p| {
                let entry = state.providers.get(&p);
                ProviderHeadroom {
                    harness: p.harness_id().into(),
                    windows: entry
                        .and_then(|e| e.reading.as_ref())
                        .map(|r| r.windows.clone())
                        .unwrap_or_default(),
                    estimated: entry.and_then(|e| e.fallback_fraction),
                    needs_sign_in: entry.is_some_and(|e| e.needs_sign_in),
                    pending: state.polling[p as usize]
                        && entry
                            .is_none_or(|e| e.reading.is_none() && e.fallback_fraction.is_none())
                        && !entry.is_some_and(|e| e.needs_sign_in),
                }
            })
            .collect();
        QuotaHeadroom { providers }
    }

    /// Read-only `quota_status` payload, kept under 550 bytes.
    pub fn status_payload(&self) -> Value {
        let now = self.clock.now();
        let state = self.lock_state();
        let mut providers = serde_json::Map::new();
        for p in Provider::ALL {
            let entry = state.providers.get(&p);
            let used = entry.and_then(used_fraction);
            let mut obj = serde_json::Map::new();
            obj.insert("used".into(), used.map_or(Value::Null, percent));
            obj.insert("inflight".into(), percent(state.inflight(p)));
            if let Some(c) = entry
                .and_then(|e| e.reading.as_ref())
                .and_then(|r| r.credit_budget_fraction)
            {
                obj.insert("credit".into(), percent(c));
            }
            if self.config().provider_hard_caps[p as usize].is_some() {
                let cap = self.config().hard_cap_for(p);
                obj.insert("cap".into(), percent(cap));
            }
            if used.is_some() && self.is_stale(&state, p, now) {
                obj.insert("stale".into(), json!(true));
            }
            if entry.is_some_and(|e| e.needs_sign_in) {
                obj.insert("signIn".into(), json!(true));
            }
            if entry.is_some_and(|e| e.reading.is_none() && e.fallback_fraction.is_some()) {
                obj.insert("estimated".into(), json!(true));
            }
            providers.insert(p.slug().into(), Value::Object(obj));
        }
        json!({
            "active": state.active,
            "hard": percent(self.config().hard_cap),
            "soft": percent(self.config().soft_cap),
            "providers": providers,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    struct FakeProbe(
        Arc<Mutex<BTreeMap<Provider, Result<ProbeReading, ProbeError>>>>,
        Arc<Mutex<Vec<Provider>>>,
    );
    impl UsageProbe for FakeProbe {
        fn probe(&self, p: Provider) -> Result<ProbeReading, ProbeError> {
            self.1.lock().unwrap().push(p);
            self.0
                .lock()
                .unwrap()
                .get(&p)
                .cloned()
                .unwrap_or(Err(ProbeError::Unavailable("none".into())))
        }
    }
    struct FakeFallback(Option<f32>);
    impl LocalUsageFallback for FakeFallback {
        fn local_fraction(&self, _: Provider) -> Option<f32> {
            self.0
        }
    }
    struct SharedClock(Arc<MockClock>);
    impl Clock for SharedClock {
        fn now(&self) -> DateTime<Utc> {
            self.0.now()
        }
    }

    type Readings = Arc<Mutex<BTreeMap<Provider, Result<ProbeReading, ProbeError>>>>;

    fn reading(used: f32) -> Result<ProbeReading, ProbeError> {
        Ok(ProbeReading {
            windows: vec![ScopedUsageWindow {
                label: "5h".into(),
                used_fraction: used,
                ..Default::default()
            }],
            credit_budget_fraction: None,
        })
    }

    fn rig_with(config: BrokerConfig) -> (QuotaBroker, Arc<MockClock>, Readings) {
        let clock = Arc::new(MockClock::new(Utc::now()));
        let readings: Readings = Arc::default();
        let broker = QuotaBroker::new(
            config,
            Box::new(SharedClock(clock.clone())),
            Box::new(FakeProbe(readings.clone(), Arc::default())),
            Box::new(FakeFallback(None)),
        );
        (broker.unwrap(), clock, readings)
    }

    fn rig(
        fallback: Option<f32>,
    ) -> (
        QuotaBroker,
        Arc<MockClock>,
        Readings,
        Arc<Mutex<Vec<Provider>>>,
    ) {
        let clock = Arc::new(MockClock::new(Utc::now()));
        let readings: Readings = Arc::default();
        let calls = Arc::default();
        let broker = QuotaBroker::new(
            BrokerConfig::default(),
            Box::new(SharedClock(clock.clone())),
            Box::new(FakeProbe(readings.clone(), Arc::clone(&calls))),
            Box::new(FakeFallback(fallback)),
        );
        (broker.unwrap(), clock, readings, calls)
    }

    fn set(readings: &Readings, a: f32, c: f32, x: f32) {
        let mut r = readings.lock().unwrap();
        r.insert(Provider::Antigravity, reading(a));
        r.insert(Provider::ClaudeCode, reading(c));
        r.insert(Provider::Codex, reading(x));
    }

    #[test]
    fn polls_only_while_active_and_on_interval() {
        let (b, clock, readings, calls) = rig(None);
        set(&readings, 0.1, 0.1, 0.1);
        assert!(b.poll_due().is_empty());
        assert!(calls.lock().unwrap().is_empty());
        b.set_orchestration_active(true);
        assert_eq!(b.poll_due().len(), 3);
        clock.advance(Duration::from_secs(89));
        assert!(b.poll_due().is_empty());
        clock.advance(Duration::from_secs(1));
        assert_eq!(b.poll_due(), vec![Provider::ClaudeCode, Provider::Codex]);
        clock.advance(Duration::from_secs(90));
        assert_eq!(b.poll_due().len(), 3, "agy due at 180s");
    }

    #[test]
    fn inflight_reservations_count_until_released() {
        let (b, _c, readings, _) = rig(None);
        set(&readings, 0.5, 0.1, 0.1);
        b.set_orchestration_active(true);
        b.poll_due();
        let id = b.reserve(Provider::Antigravity, 0.2);
        assert!((b.effective_fraction(Provider::Antigravity).unwrap() - 0.7).abs() < 1e-6);
        b.release(id);
        assert!((b.effective_fraction(Provider::Antigravity).unwrap() - 0.5).abs() < 1e-6);
    }

    /// Holds claude's probe until released; the others answer at once.
    struct SlowClaude {
        started: std::sync::mpsc::Sender<()>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }
    impl UsageProbe for SlowClaude {
        fn probe(&self, p: Provider) -> Result<ProbeReading, ProbeError> {
            if p == Provider::ClaudeCode {
                self.started.send(()).unwrap();
                let release = self.release.lock().unwrap();
                release.recv_timeout(Duration::from_secs(20)).unwrap();
            }
            reading(0.25)
        }
    }

    #[test]
    fn a_slow_probe_blocks_neither_readers_nor_other_providers() {
        let (started, has_started) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let b = QuotaBroker::new(
            BrokerConfig::default(),
            Box::new(SystemClock),
            Box::new(SlowClaude {
                started,
                release: Mutex::new(released),
            }),
            Box::new(FakeFallback(None)),
        )
        .unwrap();
        b.set_orchestration_active(true);
        std::thread::scope(|scope| {
            let first = scope.spawn(|| b.poll_due());
            has_started.recv_timeout(Duration::from_secs(10)).unwrap();
            // The others finish while claude is still in flight.
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while b.effective_fraction(Provider::Codex).is_none()
                || b.effective_fraction(Provider::Antigravity).is_none()
            {
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
            // A second poll neither waits nor probes claude again.
            assert!(b.poll_due().is_empty());
            assert!(b.status_payload()["providers"]["claude"]["used"].is_null());
            let pending: Vec<_> = b.headroom().providers.iter().map(|p| p.pending).collect();
            assert_eq!(pending, [false, true, false]);
            assert!(!first.is_finished());
            release.send(()).unwrap();
            assert_eq!(first.join().unwrap().len(), 3);
        });
        assert_eq!(b.effective_fraction(Provider::ClaudeCode), Some(0.25));
        assert!(b.headroom().providers.iter().all(|p| !p.pending));
    }

    #[test]
    fn leaked_reservation_ages_out_on_a_successful_poll() {
        let (b, clock, readings, _) = rig(None);
        set(&readings, 0.5, 0.5, 0.5);
        b.set_orchestration_active(true);
        b.poll_due();
        let leaked = b.reserve(Provider::ClaudeCode, 0.25);
        clock.advance(Duration::from_secs(60));
        b.reserve(Provider::ClaudeCode, 0.125);
        clock.advance(Duration::from_secs(30));
        b.poll_due();
        // The 90 s old one is gone; the 30 s old one is not yet reflected.
        assert_eq!(b.effective_fraction(Provider::ClaudeCode), Some(0.625));
        b.release(leaked);
        assert_eq!(b.effective_fraction(Provider::ClaudeCode), Some(0.625));
        clock.advance(Duration::from_secs(90));
        b.poll_due();
        assert_eq!(b.effective_fraction(Provider::ClaudeCode), Some(0.5));
    }

    #[test]
    fn failed_poll_keeps_reservations() {
        let (b, clock, readings, _) = rig(Some(0.5));
        set(&readings, 0.5, 0.5, 0.5);
        b.set_orchestration_active(true);
        b.poll_due();
        b.reserve(Provider::Codex, 0.25);
        readings.lock().unwrap().remove(&Provider::Codex);
        clock.advance(Duration::from_secs(180));
        b.poll_due();
        assert_eq!(b.effective_fraction(Provider::Codex), Some(0.75));
    }

    #[test]
    fn leaked_reservation_expires_during_a_probe_outage() {
        let (b, clock, readings, _) = rig(Some(0.5));
        b.set_orchestration_active(true);
        b.poll_due();
        b.reserve(Provider::Codex, 0.45);
        let pinned = || b.decide(ProviderQuotaPolicy::PinnedFreeze, Provider::Codex);
        clock.advance(Duration::from_secs(599));
        b.poll_due();
        assert!(matches!(pinned(), Decision::Freeze { .. }));
        // The TTL applies without another poll, even while inactive.
        b.set_orchestration_active(false);
        clock.advance(Duration::from_secs(1));
        assert_eq!(pinned(), Decision::Dispatch(Provider::Codex));
        assert_eq!(b.effective_fraction(Provider::Codex), Some(0.5));
        assert!(readings.lock().unwrap().is_empty(), "every probe failed");
    }

    #[test]
    fn resume_uses_the_reservation_ttl_when_it_comes_before_the_next_poll() {
        let (b, clock, readings, _) = rig(Some(0.0));
        let t = clock.now();
        let later = Some(t + chrono::Duration::minutes(60));
        put(
            &readings,
            Provider::Antigravity,
            vec![window(0.9, later)],
            None,
        );
        put(
            &readings,
            Provider::ClaudeCode,
            vec![window(0.9, later)],
            None,
        );
        b.set_orchestration_active(true);
        b.poll_due();
        b.reserve(Provider::Codex, 0.875);
        clock.advance(Duration::from_secs(540));
        b.poll_due();
        clock.advance(Duration::from_secs(50));
        // Next codex poll is at 630 s; the reservation expires at 600 s.
        assert_eq!(resume_at(&b, 0.0), Some(t + chrono::Duration::seconds(600)));
    }

    #[test]
    fn per_window_credit_budget_counts_towards_usage() {
        let (b, clock, readings, _) = rig(None);
        let t = clock.now();
        let at = |mins| Some(t + chrono::Duration::minutes(mins));
        put(
            &readings,
            Provider::Antigravity,
            vec![window(0.9, at(60))],
            None,
        );
        put(
            &readings,
            Provider::ClaudeCode,
            vec![window(0.9, at(60))],
            None,
        );
        let credit_capped = ScopedUsageWindow {
            credit_budget_fraction: Some(0.875),
            ..window(0.1, at(30))
        };
        put(&readings, Provider::Codex, vec![credit_capped], None);
        b.set_orchestration_active(true);
        b.poll_due();
        assert_eq!(b.effective_fraction(Provider::Codex), Some(0.875));
        assert_eq!(resume_at(&b, 0.0), at(30));
    }

    #[test]
    fn never_polled_providers_are_not_dispatched() {
        let (b, _c, _r, _) = rig(None);
        assert_eq!(
            b.decide(ProviderQuotaPolicy::BalancedFailover, Provider::Codex),
            Decision::PauseAll {
                resume_at: Some(_c.now())
            },
            "a poll is due now"
        );
        assert_eq!(
            b.dispatch(ProviderQuotaPolicy::PinnedFreeze, Provider::Codex, 0.0),
            (
                Decision::Freeze {
                    provider: Provider::Codex,
                    fraction: None
                },
                None
            )
        );
    }

    #[test]
    fn unknown_usage_is_never_read_as_zero() {
        let (b, _c, readings, _) = rig(None);
        set(&readings, 0.5, 0.0, 0.0);
        {
            let mut r = readings.lock().unwrap();
            // A failed probe with no local estimate, and an empty reading.
            r.insert(
                Provider::ClaudeCode,
                Err(ProbeError::Unavailable("down".into())),
            );
            r.insert(Provider::Codex, Ok(ProbeReading::default()));
        }
        b.set_orchestration_active(true);
        b.poll_due();
        for p in [Provider::ClaudeCode, Provider::Codex] {
            assert_eq!(b.effective_fraction(p), None);
            assert_eq!(
                b.decide(ProviderQuotaPolicy::PinnedFreeze, p),
                Decision::Freeze {
                    provider: p,
                    fraction: None
                }
            );
        }
        for _ in 0..5 {
            assert_eq!(
                b.decide(ProviderQuotaPolicy::BalancedFailover, Provider::Codex),
                Decision::Dispatch(Provider::Antigravity)
            );
        }
    }

    #[test]
    fn non_finite_reading_is_unknown() {
        let (b, _c, readings, _) = rig(None);
        set(&readings, f32::NAN, f32::INFINITY, 0.5);
        b.set_orchestration_active(true);
        b.poll_due();
        assert_eq!(b.effective_fraction(Provider::Antigravity), None);
        assert_eq!(b.effective_fraction(Provider::ClaudeCode), None);
    }

    #[test]
    fn needs_sign_in_is_never_dispatched() {
        for fallback in [None, Some(0.1)] {
            let (b, _c, readings, _) = rig(fallback);
            set(&readings, 0.5, 0.5, 0.0);
            readings
                .lock()
                .unwrap()
                .insert(Provider::Codex, Err(ProbeError::NeedsSignIn));
            b.set_orchestration_active(true);
            b.poll_due();
            for _ in 0..20 {
                assert_ne!(
                    b.dispatch(ProviderQuotaPolicy::BalancedFailover, Provider::Codex, 0.0)
                        .0,
                    Decision::Dispatch(Provider::Codex)
                );
            }
            assert_eq!(
                b.dispatch(ProviderQuotaPolicy::PinnedFreeze, Provider::Codex, 0.0),
                (
                    Decision::Freeze {
                        provider: Provider::Codex,
                        fraction: fallback
                    },
                    None
                )
            );
        }
    }

    #[test]
    fn credit_budget_raises_effective_fraction() {
        let (b, _c, readings, _) = rig(None);
        readings.lock().unwrap().insert(
            Provider::Codex,
            Ok(ProbeReading {
                windows: vec![],
                credit_budget_fraction: Some(0.6),
            }),
        );
        b.set_orchestration_active(true);
        b.poll_due();
        assert_eq!(b.effective_fraction(Provider::Codex), Some(0.6));
    }

    #[test]
    fn falls_back_to_local_usage_and_never_refreshes() {
        let (b, _c, readings, _) = rig(Some(0.4));
        readings
            .lock()
            .unwrap()
            .insert(Provider::Codex, Err(ProbeError::NeedsSignIn));
        b.set_orchestration_active(true);
        b.poll_due();
        assert_eq!(b.effective_fraction(Provider::Codex), Some(0.4));
        let payload = b.status_payload();
        assert_eq!(payload["providers"]["codex"]["signIn"], true);
        assert_eq!(payload["providers"]["codex"]["estimated"], true);
    }

    #[test]
    fn balanced_skips_providers_at_hard_cap() {
        let (b, _c, readings, _) = rig(None);
        set(&readings, 0.85, 0.9, 0.3);
        b.set_orchestration_active(true);
        b.poll_due();
        for _ in 0..5 {
            assert_eq!(
                b.decide(ProviderQuotaPolicy::BalancedFailover, Provider::ClaudeCode),
                Decision::Dispatch(Provider::Codex)
            );
        }
    }

    /// Publish new readings and poll all three providers.
    fn repoll(b: &QuotaBroker, clock: &MockClock, readings: &Readings, used: [f32; 3]) {
        set(readings, used[0], used[1], used[2]);
        clock.advance(Duration::from_secs(180));
        b.poll_due();
    }

    fn balanced(b: &QuotaBroker) -> Decision {
        b.decide(ProviderQuotaPolicy::BalancedFailover, Provider::Codex)
    }

    #[test]
    fn balanced_fails_over_past_soft_cap_to_a_provider_below_it() {
        let (b, clock, readings, _) = rig(None);
        b.set_orchestration_active(true);
        // Pick claude over codex first, which leaves claude's round-robin
        // credit negative: weighting alone would now favour agy over it.
        repoll(&b, &clock, &readings, [0.90, 0.1, 0.1]);
        assert_eq!(balanced(&b), Decision::Dispatch(Provider::ClaudeCode));
        // Then only agy is eligible.
        repoll(&b, &clock, &readings, [0.1, 0.90, 0.90]);
        assert_eq!(balanced(&b), Decision::Dispatch(Provider::Antigravity));
        // Below the soft cap it is sticky.
        repoll(&b, &clock, &readings, [0.77, 0.50, 0.90]);
        assert_eq!(balanced(&b), Decision::Dispatch(Provider::Antigravity));
        // Past it, work moves to the provider below it.
        repoll(&b, &clock, &readings, [0.79, 0.50, 0.90]);
        assert_eq!(balanced(&b), Decision::Dispatch(Provider::ClaudeCode));
    }

    #[test]
    fn balanced_failover_skips_other_providers_past_soft_cap() {
        let (b, clock, readings, _) = rig(None);
        b.set_orchestration_active(true);
        repoll(&b, &clock, &readings, [0.1, 0.90, 0.90]);
        assert_eq!(balanced(&b), Decision::Dispatch(Provider::Antigravity));
        for _ in 0..20 {
            repoll(&b, &clock, &readings, [0.79, 0.84, 0.5]);
            b.state.lock().unwrap().current = Some(Provider::Antigravity);
            assert_eq!(balanced(&b), Decision::Dispatch(Provider::Codex));
        }
    }

    #[test]
    fn balanced_stays_put_when_every_provider_with_room_is_past_soft_cap() {
        for claude in [0.84, 0.849, 0.78] {
            let (b, clock, readings, _) = rig(None);
            b.set_orchestration_active(true);
            repoll(&b, &clock, &readings, [0.1, 0.90, 0.90]);
            assert_eq!(balanced(&b), Decision::Dispatch(Provider::Antigravity));
            repoll(&b, &clock, &readings, [0.79, claude, 0.90]);
            for _ in 0..50 {
                assert_eq!(balanced(&b), Decision::Dispatch(Provider::Antigravity));
            }
            // It moves, and stays, once the current provider has no room.
            repoll(&b, &clock, &readings, [0.86, claude, 0.90]);
            assert_eq!(balanced(&b), Decision::Dispatch(Provider::ClaudeCode));
            repoll(&b, &clock, &readings, [0.79, claude, 0.90]);
            for _ in 0..50 {
                assert_eq!(balanced(&b), Decision::Dispatch(Provider::ClaudeCode));
            }
        }
    }

    fn capped(codex: f32) -> BrokerConfig {
        BrokerConfig {
            provider_hard_caps: [None, None, Some(codex)],
            ..Default::default()
        }
    }

    #[test]
    fn balanced_holds_each_provider_to_its_own_hard_cap() {
        let (b, clock, readings) = rig_with(capped(0.80));
        let t = clock.now();
        let later = Some(t + chrono::Duration::minutes(60));
        put(
            &readings,
            Provider::Antigravity,
            vec![window(0.9, later)],
            None,
        );
        put(
            &readings,
            Provider::ClaudeCode,
            vec![window(0.9, later)],
            None,
        );
        put(
            &readings,
            Provider::Codex,
            vec![window(0.81, Some(t + chrono::Duration::minutes(5)))],
            None,
        );
        b.set_orchestration_active(true);
        b.poll_due();
        // Under the global 0.85 but over codex's own 0.80.
        assert_eq!(resume_at(&b, 0.0), Some(t + chrono::Duration::minutes(5)));
        assert_eq!(resume_at(&b, 0.86), None, "above every cap");

        let (b, _c, readings) = rig_with(capped(0.89));
        set(&readings, 0.9, 0.9, 0.87);
        b.set_orchestration_active(true);
        b.poll_due();
        assert_eq!(balanced(&b), Decision::Dispatch(Provider::Codex));
    }

    #[test]
    fn pinned_freezes_at_the_providers_own_cap_when_set() {
        let (b, _c, readings) = rig_with(capped(0.80));
        set(&readings, 0.0, 0.87, 0.81);
        b.set_orchestration_active(true);
        b.poll_due();
        // 0.81 is under the 0.90 freeze cap but over codex's own 0.80.
        assert!(matches!(
            b.decide(ProviderQuotaPolicy::PinnedFreeze, Provider::Codex),
            Decision::Freeze { .. }
        ));
    }

    #[test]
    fn pinned_freezes_at_the_freeze_cap_without_a_provider_cap() {
        let (b, clock, readings) = rig_with(capped(0.80));
        set(&readings, 0.0, 0.87, 0.0);
        b.set_orchestration_active(true);
        b.poll_due();
        let claude = || b.decide(ProviderQuotaPolicy::PinnedFreeze, Provider::ClaudeCode);
        // Over the 0.85 hard cap, which pinned freeze does not use.
        assert_eq!(claude(), Decision::Dispatch(Provider::ClaudeCode));
        set(&readings, 0.0, 0.90, 0.0);
        clock.advance(Duration::from_secs(180));
        b.poll_due();
        assert!(matches!(claude(), Decision::Freeze { .. }));
    }

    #[test]
    fn reactivation_requires_a_new_poll_before_dispatch() {
        let (b, clock, readings, _) = rig(None);
        set(&readings, 0.1, 0.1, 0.1);
        b.set_orchestration_active(true);
        b.poll_due();
        b.set_orchestration_active(false);
        b.set_orchestration_active(true);
        let now = Some(clock.now());
        assert_eq!(resume_at(&b, 0.0), now);
        assert!(matches!(
            b.decide(ProviderQuotaPolicy::PinnedFreeze, Provider::Codex),
            Decision::Freeze { .. }
        ));
        assert_eq!(b.poll_due().len(), 3, "all due again");
        assert!(matches!(balanced(&b), Decision::Dispatch(_)));
        // Repeating "active" is not a reactivation.
        b.set_orchestration_active(true);
        assert!(matches!(balanced(&b), Decision::Dispatch(_)));
    }

    #[test]
    fn stale_readings_take_no_new_work() {
        let (b, clock, readings, _) = rig(None);
        set(&readings, 0.9, 0.9, 0.1);
        b.set_orchestration_active(true);
        b.poll_due();
        clock.advance(Duration::from_secs(270));
        assert_eq!(balanced(&b), Decision::Dispatch(Provider::Codex));
        clock.advance(Duration::from_secs(1));
        // Codex and claude are past three intervals; agy (180 s) is not.
        assert_eq!(resume_at(&b, 0.0), Some(clock.now()));
        assert_eq!(b.status_payload()["providers"]["codex"]["stale"], true);
    }

    #[test]
    fn unknown_usage_resumes_at_the_next_poll_and_sign_in_never_does() {
        let (b, clock, readings, _) = rig(None);
        b.set_orchestration_active(true);
        b.poll_due();
        assert_eq!(
            resume_at(&b, 0.0),
            Some(clock.now() + chrono::Duration::seconds(90))
        );
        for p in Provider::ALL {
            readings
                .lock()
                .unwrap()
                .insert(p, Err(ProbeError::NeedsSignIn));
        }
        clock.advance(Duration::from_secs(180));
        b.poll_due();
        assert_eq!(resume_at(&b, 0.0), None);
    }

    #[test]
    fn config_bounds_poll_intervals_and_the_reservation_ttl() {
        let secs = Duration::from_secs;
        let with = |poll, agy, ttl| BrokerConfig {
            poll_interval: poll,
            agy_poll_interval: agy,
            reservation_ttl: ttl,
            ..Default::default()
        };
        assert!(with(secs(90), secs(180), secs(181)).validate().is_ok());
        assert!(
            with(MAX_POLL_INTERVAL, MAX_POLL_INTERVAL, MAX_RESERVATION_TTL)
                .validate()
                .is_ok()
        );
        for ttl in [
            Duration::ZERO,
            secs(90),
            secs(180),
            MAX_RESERVATION_TTL + secs(1),
            Duration::MAX,
        ] {
            assert_eq!(
                with(secs(90), secs(180), ttl).validate(),
                Err(InvalidBrokerConfig::ReservationTtl { ttl })
            );
        }
        for interval in [Duration::ZERO, MAX_POLL_INTERVAL + secs(1), Duration::MAX] {
            for config in [
                with(interval, secs(180), secs(600)),
                with(secs(90), interval, secs(600)),
            ] {
                assert_eq!(
                    config.validate(),
                    Err(InvalidBrokerConfig::PollInterval { interval })
                );
            }
        }
        assert!(capped(0.78).validate().is_err());
        assert!(capped(0.90).validate().is_err());
    }

    #[test]
    fn config_requires_soft_below_hard_below_freeze() {
        assert!(BrokerConfig::default().validate().is_ok());
        for (soft_cap, hard_cap, freeze_cap) in [
            (0.85, 0.85, 0.90),
            (0.86, 0.85, 0.90),
            (0.78, 0.90, 0.90),
            (0.78, 0.95, 0.90),
            (0.0, 0.85, 0.90),
            (0.78, 0.85, 1.5),
            (f32::NAN, 0.85, 0.90),
        ] {
            let config = BrokerConfig {
                soft_cap,
                hard_cap,
                freeze_cap,
                ..Default::default()
            };
            assert!(config.validate().is_err(), "{config:?}");
            let built = QuotaBroker::new(
                config,
                Box::new(SystemClock),
                Box::new(FakeProbe(Arc::default(), Arc::default())),
                Box::new(FakeFallback(None)),
            );
            assert!(built.is_err(), "{config:?}");
        }
    }

    #[test]
    fn dispatch_is_headroom_weighted() {
        let (b, _c, readings, _) = rig(None);
        // headroom: agy .75, claude .25, codex 0 (at cap).
        set(&readings, 0.1, 0.6, 0.9);
        b.set_orchestration_active(true);
        b.poll_due();
        // Force non-sticky by reserving after each pick is overkill; use WRR
        // directly: clear stickiness by using soft-cap crossing reservations.
        let mut counts: BTreeMap<Provider, u32> = BTreeMap::new();
        for _ in 0..100 {
            let mut s = b.state.lock().unwrap();
            s.current = None;
            drop(s);
            if let Decision::Dispatch(p) =
                b.decide(ProviderQuotaPolicy::BalancedFailover, Provider::Codex)
            {
                *counts.entry(p).or_default() += 1;
            }
        }
        let agy = counts[&Provider::Antigravity];
        let claude = counts[&Provider::ClaudeCode];
        assert!((70..=80).contains(&agy), "agy {agy}");
        assert!((20..=30).contains(&claude), "claude {claude}");
        assert!(!counts.contains_key(&Provider::Codex));
    }

    #[test]
    fn pauses_when_all_at_cap_with_earliest_reset() {
        let (b, clock, readings, _) = rig(None);
        let t = clock.now();
        for (p, mins) in [
            (Provider::Antigravity, 50),
            (Provider::ClaudeCode, 20),
            (Provider::Codex, 90),
        ] {
            readings.lock().unwrap().insert(
                p,
                Ok(ProbeReading {
                    windows: vec![ScopedUsageWindow {
                        used_fraction: 0.9,
                        resets_at: Some(t + chrono::Duration::minutes(mins)),
                        ..Default::default()
                    }],
                    credit_budget_fraction: None,
                }),
            );
        }
        b.set_orchestration_active(true);
        b.poll_due();
        assert_eq!(
            b.decide(ProviderQuotaPolicy::BalancedFailover, Provider::Codex),
            Decision::PauseAll {
                resume_at: Some(t + chrono::Duration::minutes(20))
            }
        );
    }

    fn window(used: f32, resets_at: Option<DateTime<Utc>>) -> ScopedUsageWindow {
        ScopedUsageWindow {
            used_fraction: used,
            resets_at,
            ..Default::default()
        }
    }

    fn put(readings: &Readings, p: Provider, windows: Vec<ScopedUsageWindow>, credit: Option<f32>) {
        readings.lock().unwrap().insert(
            p,
            Ok(ProbeReading {
                windows,
                credit_budget_fraction: credit,
            }),
        );
    }

    fn resume_at(b: &QuotaBroker, cost: f32) -> Option<DateTime<Utc>> {
        match b.dispatch(ProviderQuotaPolicy::BalancedFailover, Provider::Codex, cost) {
            (Decision::PauseAll { resume_at }, None) => resume_at,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn resume_waits_for_every_capped_window_of_a_provider() {
        let (b, clock, readings, _) = rig(None);
        let t = clock.now();
        let at = |mins| Some(t + chrono::Duration::minutes(mins));
        // agy: both capped, so 300 governs, not 10. claude: only the capped
        // window matters. codex: room at 200.
        put(
            &readings,
            Provider::Antigravity,
            vec![window(0.9, at(10)), window(0.9, at(300))],
            None,
        );
        put(
            &readings,
            Provider::ClaudeCode,
            vec![window(0.9, at(120)), window(0.2, at(900))],
            None,
        );
        put(&readings, Provider::Codex, vec![window(0.9, at(200))], None);
        b.set_orchestration_active(true);
        b.poll_due();
        assert_eq!(resume_at(&b, 0.0), at(120));
    }

    #[test]
    fn resume_counts_a_window_capped_only_with_inflight() {
        let (b, clock, readings, _) = rig(None);
        let t = clock.now();
        let at = |mins| Some(t + chrono::Duration::minutes(mins));
        put(
            &readings,
            Provider::Antigravity,
            vec![window(0.9, at(60))],
            None,
        );
        put(
            &readings,
            Provider::ClaudeCode,
            vec![window(0.9, at(60))],
            None,
        );
        put(&readings, Provider::Codex, vec![window(0.5, at(1))], None);
        b.set_orchestration_active(true);
        b.poll_due();
        b.reserve(Provider::Codex, 0.5);
        // The reservation ages out at 90 s, but the window is what makes room
        // first, and the reservation still fits under the cap once it resets.
        assert_eq!(resume_at(&b, 0.0), at(1));
    }

    #[test]
    fn resume_counts_reservations_ageing_out() {
        let (b, clock, readings, _) = rig(None);
        let t = clock.now();
        let later = Some(t + chrono::Duration::minutes(60));
        put(
            &readings,
            Provider::Antigravity,
            vec![window(0.9, later)],
            None,
        );
        put(
            &readings,
            Provider::ClaudeCode,
            vec![window(0.9, later)],
            None,
        );
        put(&readings, Provider::Codex, vec![window(0.0, later)], None);
        b.set_orchestration_active(true);
        b.poll_due();
        b.reserve(Provider::Codex, 0.875);
        assert_eq!(resume_at(&b, 0.0), Some(t + chrono::Duration::seconds(90)));
    }

    #[test]
    fn resume_rechecks_credit_and_local_estimates_at_the_next_poll() {
        let (b, clock, readings, _) = rig(Some(0.9));
        let t = clock.now();
        let later = Some(t + chrono::Duration::minutes(60));
        let next_poll = Some(t + chrono::Duration::seconds(90));
        put(
            &readings,
            Provider::Antigravity,
            vec![window(0.9, later)],
            None,
        );
        put(
            &readings,
            Provider::ClaudeCode,
            vec![window(0.9, later)],
            None,
        );
        // Codex has no reading, so the 0.9 local estimate caps it.
        b.set_orchestration_active(true);
        b.poll_due();
        assert_eq!(resume_at(&b, 0.0), next_poll);

        // Same for a capped credit budget; its window reset does not clear it.
        put(
            &readings,
            Provider::Codex,
            vec![window(0.1, later)],
            Some(0.9),
        );
        clock.advance(Duration::from_secs(180));
        b.poll_due();
        assert_eq!(resume_at(&b, 0.0), Some(t + chrono::Duration::seconds(270)));
    }

    #[test]
    fn resume_is_none_when_waiting_cannot_help() {
        let (b, _c, readings, _) = rig(None);
        set(&readings, 0.5, 0.5, 0.5);
        b.set_orchestration_active(true);
        b.poll_due();
        assert_eq!(resume_at(&b, 0.9), None);
    }

    #[test]
    fn pinned_dispatch_counts_cost_against_the_freeze_cap() {
        let (b, _c, readings, _) = rig(None);
        set(&readings, 0.0, 0.75, 0.0);
        b.set_orchestration_active(true);
        b.poll_due();
        let pinned = || {
            b.dispatch(
                ProviderQuotaPolicy::PinnedFreeze,
                Provider::ClaudeCode,
                0.125,
            )
        };
        assert!(matches!(
            pinned(),
            (Decision::Dispatch(Provider::ClaudeCode), Some(_))
        ));
        assert_eq!(
            pinned(),
            (
                Decision::Freeze {
                    provider: Provider::ClaudeCode,
                    fraction: Some(0.875)
                },
                None
            )
        );
        assert_eq!(b.effective_fraction(Provider::ClaudeCode), Some(0.875));
    }

    #[test]
    fn pinned_never_fails_over_and_freezes_at_ninety() {
        let (b, _c, readings, _) = rig(None);
        set(&readings, 0.0, 0.89, 0.0);
        b.set_orchestration_active(true);
        b.poll_due();
        // 0.89 is above the balanced hard cap but pinned keeps going.
        assert_eq!(
            b.decide(ProviderQuotaPolicy::PinnedFreeze, Provider::ClaudeCode),
            Decision::Dispatch(Provider::ClaudeCode)
        );
        b.reserve(Provider::ClaudeCode, 0.02);
        assert!(matches!(
            b.decide(ProviderQuotaPolicy::PinnedFreeze, Provider::ClaudeCode),
            Decision::Freeze {
                provider: Provider::ClaudeCode,
                ..
            }
        ));
    }

    #[test]
    fn wake_header_only_above_soft_cap_and_payload_is_small() {
        let (b, clock, readings, _) = rig(None);
        set(&readings, 0.2, 0.3, 0.4);
        b.set_orchestration_active(true);
        b.poll_due();
        assert_eq!(b.wake_header(), None);
        set(&readings, 0.2, 0.3, 0.8);
        clock.advance(Duration::from_secs(180));
        b.poll_due();
        let header = b.wake_header().unwrap();
        assert!(header.contains("codex 80%") && !header.contains('\n'));
        b.reserve(Provider::ClaudeCode, 0.5);
        b.reserve(Provider::Antigravity, 0.6);
        let payload = serde_json::to_string(&b.status_payload()).unwrap();
        assert!(payload.len() < 550, "{} bytes", payload.len());
    }

    #[test]
    fn worst_case_payload_stays_under_550_bytes() {
        // Every optional field at once, with two-decimal values everywhere.
        let (b, clock, readings) = rig_with(BrokerConfig {
            provider_hard_caps: [Some(0.87); 3],
            ..Default::default()
        });
        for p in Provider::ALL {
            put(&readings, p, vec![window(0.87, None)], Some(0.87));
        }
        b.set_orchestration_active(true);
        b.poll_due();
        for p in Provider::ALL {
            b.reserve(p, 0.87);
        }
        {
            let mut state = b.state.lock().unwrap();
            for entry in state.providers.values_mut() {
                entry.needs_sign_in = true;
            }
        }
        clock.advance(Duration::from_secs(599));
        let payload = serde_json::to_string(&b.status_payload()).unwrap();
        for key in ["cap", "stale", "signIn", "credit", "inflight"] {
            assert_eq!(payload.matches(&format!("\"{key}\":")).count(), 3, "{key}");
        }
        assert!(payload.len() < 550, "{} bytes: {payload}", payload.len());

        // The other worst case: estimates instead of credit budgets.
        {
            let mut state = b.state.lock().unwrap();
            for entry in state.providers.values_mut() {
                entry.reading = None;
                entry.fallback_fraction = Some(0.87);
            }
        }
        let payload = serde_json::to_string(&b.status_payload()).unwrap();
        assert_eq!(payload.matches("\"estimated\":true").count(), 3);
        assert!(payload.len() < 550, "{} bytes: {payload}", payload.len());
    }

    #[test]
    fn burst_reservations_stop_dispatch_overshooting_hard_cap() {
        let (b, _c, readings, _) = rig(None);
        set(&readings, 0.5, 0.5, 0.5);
        b.set_orchestration_active(true);
        b.poll_due();
        // 0.125 is exact in f32, so the sums do not drift.
        let burst = || {
            b.dispatch(
                ProviderQuotaPolicy::BalancedFailover,
                Provider::Codex,
                0.125,
            )
        };
        let dispatched = (0..50).filter(|_| burst().1.is_some()).count();
        // Each provider has 0.35 of room: two 0.125 spawns each, none more.
        assert_eq!(dispatched, 6);
        for p in Provider::ALL {
            assert_eq!(b.effective_fraction(p), Some(0.75));
        }
        assert!(matches!(
            b.decide(ProviderQuotaPolicy::BalancedFailover, Provider::Codex),
            Decision::Dispatch(_)
        ));
        assert!(matches!(burst().0, Decision::PauseAll { .. }));
    }

    #[test]
    fn concurrent_dispatch_never_overshoots_the_hard_cap() {
        for _ in 0..50 {
            let (b, _c, readings, _) = rig(None);
            set(&readings, 0.5, 0.5, 0.5);
            b.set_orchestration_active(true);
            b.poll_due();
            let start = std::sync::Barrier::new(8);
            let dispatched: usize = std::thread::scope(|scope| {
                let threads: Vec<_> = (0..8)
                    .map(|_| {
                        scope.spawn(|| {
                            start.wait();
                            (0..20)
                                .filter(|_| {
                                    b.dispatch(
                                        ProviderQuotaPolicy::BalancedFailover,
                                        Provider::Codex,
                                        0.03125,
                                    )
                                    .1
                                    .is_some()
                                })
                                .count()
                        })
                    })
                    .collect();
                threads.into_iter().map(|t| t.join().unwrap()).sum()
            });
            for p in Provider::ALL {
                let fraction = b.effective_fraction(p).unwrap();
                assert!(fraction <= b.config().hard_cap, "{p:?} {fraction}");
            }
            // 11 spawns of 1/32 fit in each provider's 0.35 of room.
            assert_eq!(dispatched, 33);
        }
    }

    #[test]
    fn pauses_when_all_three_are_exactly_at_cap() {
        let (b, _c, readings, _) = rig(None);
        set(&readings, 0.85, 0.85, 0.85);
        b.set_orchestration_active(true);
        b.poll_due();
        assert!(matches!(
            b.decide(ProviderQuotaPolicy::BalancedFailover, Provider::Codex),
            Decision::PauseAll { .. }
        ));
    }

    #[test]
    fn pinned_freeze_keeps_provider_and_ignores_other_headroom() {
        let (b, _c, readings, _) = rig(None);
        set(&readings, 0.0, 0.0, 0.9);
        b.set_orchestration_active(true);
        b.poll_due();
        for _ in 0..3 {
            match b.decide(ProviderQuotaPolicy::PinnedFreeze, Provider::Codex) {
                Decision::Freeze { provider, fraction } => {
                    assert_eq!(provider, Provider::Codex);
                    assert_eq!(fraction, Some(0.9));
                }
                other => panic!("{other:?}"),
            }
        }
        // No failover side effect: the balanced cursor is untouched.
        assert_eq!(b.state.lock().unwrap().current, None);
    }
}
