//! Provider quota broker: decides where work may run given each provider's
//! plan usage, in-flight reservations and the project's cap mode.
//!
//! The broker is pure state plus injected edges (clock, probe, local-usage
//! fallback) so it is unit-testable on a mock clock. It never refreshes
//! OAuth tokens: probes are read-only, and a probe that finds a single-use
//! token expired marks the provider `needs_sign_in` instead of refreshing it.
//!
//! - `BalancedFailover`: while the current provider stays below `soft_cap`, it
//!   keeps new work. Once it reaches `soft_cap` (or has no room), work moves to
//!   providers still below `soft_cap` weighted by headroom below `hard_cap`;
//!   when every provider with room is at or past `soft_cap`, work goes to the
//!   provider with the most headroom below `hard_cap`; pause when no provider
//!   is eligible.
//! - `PinnedFreeze`: never fail over; answer `Freeze` when the work would
//!   pass the lower of the hard cap and `freeze_cap`.
//!
//! Admission requires a current, authoritative reading. A local estimate is
//! available for display after a failed probe and cannot authorize work.

#![allow(clippy::result_large_err)] // ProbeError is returned by value across the probe/broker APIs; boxing it reshapes every caller

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard, PoisonError, RwLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use mast_proto::{ProviderQuotaPolicy, ScopedUsageWindow, UsageWindowScope};
use serde_json::{Value, json};

use crate::quota_costs::{self, LaunchCost};
use crate::quota_probes::{ProviderHeadroom, QuotaHeadroom};

/// The freeze setting can tighten the limit for pinned work.
pub(crate) fn effective_cap(policy: ProviderQuotaPolicy, hard: f32, freeze: f32) -> f32 {
    match policy {
        ProviderQuotaPolicy::BalancedFailover => hard,
        ProviderQuotaPolicy::PinnedFreeze => hard.min(freeze),
    }
}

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

    pub fn from_slug(slug: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|provider| provider.slug() == slug)
    }

    /// Name for people, as in notes and logs.
    pub fn display(self) -> &'static str {
        match self {
            Provider::Antigravity => "Antigravity",
            Provider::ClaudeCode => "Claude Code",
            Provider::Codex => "Codex",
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

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProbeReading {
    pub windows: Vec<ScopedUsageWindow>,
    pub credit_budget_fraction: Option<f32>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProbeError {
    /// Verified throttling of the Claude usage endpoint, not a turn limit.
    ClaudeUsageRateLimited([u8; 32]),
    /// Verified throttling of the Claude usage endpoint where the token's gate
    /// still holds a recent verified reading from an earlier probe of the same
    /// login generation. Used only to seed a cold source with its original
    /// observation age preserved.
    ClaudeUsageRateLimitedCached {
        login_generation: [u8; 32],
        reading: ProbeReading,
        account: Option<ProbeAccount>,
        observed_age: Duration,
    },
    /// The single-use token needs a refresh; the broker must not do it.
    NeedsSignIn,
    /// The reading is missing a window the provider should have sent. The
    /// text names the plan and the windows that did arrive, for the hold.
    Incomplete(Option<String>),
    Unavailable(String),
    /// The provider rejected an access token that still has a refresh token.
    /// Only a started turn would refresh it, so this is held as its own
    /// reason rather than as a generic outage.
    TokenExpired,
    /// A managed login exists but its secret could not be read.
    KeychainUnreadable,
    /// The managed login was removed.
    AccountRemoved,
}

/// What the last usage probe of a provider returned, as a fixed code. The
/// provider's text, headers and identifiers are never kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ProbeOutcome {
    Ok,
    RateLimited,
    Empty,
    Partial,
    NeedsSignIn,
    Unavailable,
    TokenExpired,
    KeychainUnreadable,
    AccountRemoved,
}

impl ProbeOutcome {
    fn of<T>(result: &Result<(ProbeReading, T), ProbeError>) -> Self {
        match result {
            Err(
                ProbeError::ClaudeUsageRateLimited(_)
                | ProbeError::ClaudeUsageRateLimitedCached { .. },
            ) => ProbeOutcome::RateLimited,
            Ok((reading, _)) if authoritative_fraction(reading).is_some() => ProbeOutcome::Ok,
            Ok(_) => ProbeOutcome::Empty,
            Err(ProbeError::NeedsSignIn) => ProbeOutcome::NeedsSignIn,
            Err(ProbeError::Incomplete(_)) => ProbeOutcome::Partial,
            Err(ProbeError::TokenExpired) => ProbeOutcome::TokenExpired,
            Err(ProbeError::KeychainUnreadable) => ProbeOutcome::KeychainUnreadable,
            Err(ProbeError::AccountRemoved) => ProbeOutcome::AccountRemoved,
            Err(ProbeError::Unavailable(reason)) if reason.contains("429") => {
                ProbeOutcome::RateLimited
            }
            Err(ProbeError::Unavailable(reason)) if reason.contains("no usage data") => {
                ProbeOutcome::Empty
            }
            Err(ProbeError::Unavailable(_)) => ProbeOutcome::Unavailable,
        }
    }
}

/// An in-memory proof of which local login a reading used. It is not an
/// account identifier suitable for persistence or cross-host authority.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ProbeAccount {
    pool: [u8; 32],
    login_generation: [u8; 32],
}

impl std::fmt::Debug for ProbeAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProbeAccount(..)")
    }
}

impl ProbeAccount {
    pub fn new(pool: [u8; 32], login_generation: [u8; 32]) -> Self {
        Self {
            pool,
            login_generation,
        }
    }

    /// Whether both belong to one quota pool, whatever their token generation.
    /// A running CLI can refresh its token, which changes the generation only.
    pub fn same_pool(&self, other: &ProbeAccount) -> bool {
        self.pool == other.pool
    }
}

/// Whose provider usage a reading describes on this host: the live Default
/// login, or one managed (per-project) login. A pool is only known after a
/// probe, so polling is keyed by source; reservations are keyed by pool.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    Default,
    Managed(String),
}

impl Source {
    /// `default` or `managed:<id>`; what holds record. Never a pool hash.
    pub fn key(&self) -> String {
        match self {
            Source::Default => "default".into(),
            Source::Managed(id) => format!("managed:{id}"),
        }
    }

    /// The source a hold receipt's [`Self::key`] names.
    pub fn from_key(key: &str) -> Option<Self> {
        match key.strip_prefix("managed:") {
            Some(id) if !id.is_empty() => Some(Source::Managed(id.into())),
            Some(_) => None,
            None => (key == "default").then_some(Source::Default),
        }
    }
}

/// Read-only provider usage probe. Implementations must never refresh or
/// rotate OAuth tokens.
pub trait UsageProbe: Send + Sync {
    fn probe(&self, provider: Provider) -> Result<ProbeReading, ProbeError>;

    /// Display-only probes may leave the account unverified. That reading
    /// cannot authorize a submission that names a verified login.
    fn probe_bound(
        &self,
        provider: Provider,
    ) -> Result<(ProbeReading, Option<ProbeAccount>), ProbeError> {
        self.probe(provider).map(|reading| (reading, None))
    }

    /// Probe one source. The Default login is [`Self::probe_bound`]; a
    /// managed login needs a probe that reads its own home, so the default
    /// fails closed.
    fn probe_source(
        &self,
        provider: Provider,
        source: &Source,
    ) -> Result<(ProbeReading, Option<ProbeAccount>), ProbeError> {
        match source {
            Source::Default => self.probe_bound(provider),
            Source::Managed(_) => Err(ProbeError::Unavailable(
                "managed logins cannot be probed here".into(),
            )),
        }
    }

    /// Age of the observation when probing began. Cached successes must not
    /// acquire a new freshness budget when another consumer reuses them.
    fn probe_observed(
        &self,
        provider: Provider,
        source: &Source,
    ) -> Result<((ProbeReading, Option<ProbeAccount>), Duration), ProbeError> {
        self.probe_source(provider, source).map(|sample| (sample, Duration::ZERO))
    }
}

/// Local fallback (token-usage.sqlite3) used when a probe fails: the used
/// fraction of the provider's budget estimated from recorded token usage.
pub trait LocalUsageFallback: Send + Sync {
    fn local_fraction(&self, provider: Provider) -> Option<f32>;
}

#[derive(Debug, Clone, Copy)]
pub struct BrokerConfig {
    pub policy: ProviderQuotaPolicy,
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
            policy: ProviderQuotaPolicy::BalancedFailover,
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
/// Upper bound on how long a verified Claude usage-endpoint rate-limited
/// reading remains usable for admission (further bounded by `reservation_ttl`
/// so every launch admitted during throttling stays reserved until expiry).
const CLAUDE_RATE_LIMITED_MAX_AGE: Duration = Duration::from_secs(15 * 60);
/// How long a reading kept across usage-endpoint rate limits can still admit
/// work after its usual max age (see [`QuotaBroker::freshness_in`]). Past this
/// it is stale whatever it says.
const STALE_GRACE_MAX_AGE: Duration = Duration::from_secs(60 * 60);
/// Measured turn spend (C15): the most recent samples kept per source, and
/// how many it takes before they set the reserve.
const MEASURED_SAMPLES: usize = 20;
const MEASURED_MIN_SAMPLES: usize = 5;

/// Spend assumed to have gone unobserved per hour of a reading's age, on top
/// of the launches Mast reserved since it. Sized for the 5-hour session like
/// the launch cost and scaled to each window by [`window_cost`] (10% of a
/// session an hour; on Claude about 1.4% of a week).
const STALE_DRIFT_PER_HOUR: f32 = 0.10;

/// How far a source's reading can be trusted for admission.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Freshness {
    Fresh,
    /// Past its usual max age while the usage endpoint rate-limits, but less
    /// than [`STALE_GRACE_MAX_AGE`] old with no window reset since. Its
    /// reservations outlive their TTL (see [`QuotaBroker::lock_state`]), and
    /// work fits only with `margin` (5h-sized, scaled per window) added.
    Aged { margin: f32 },
    Expired,
}

impl BrokerConfig {
    /// Both hard and freeze caps must be above the soft cap and at most 1.
    /// This includes each per-provider hard cap. Poll intervals must be non-zero and at
    /// most [`MAX_POLL_INTERVAL`]; `reservation_ttl` must be longer than both
    /// and at most [`MAX_RESERVATION_TTL`]. The bounds keep every time sum in
    /// the broker in range.
    pub fn validate(&self) -> Result<(), InvalidBrokerConfig> {
        let ordered = |hard: f32| {
            0.0 < self.soft_cap
                && self.soft_cap < hard
                && hard <= 1.0
                && self.soft_cap < self.freeze_cap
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

    /// A provider's configured hard cap, applicable in either mode.
    pub fn hard_cap_for(&self, provider: Provider) -> f32 {
        self.provider_hard_caps[provider as usize].unwrap_or(self.hard_cap)
    }

    pub fn cap_for(&self, policy: ProviderQuotaPolicy, provider: Provider) -> f32 {
        effective_cap(policy, self.hard_cap_for(provider), self.freeze_cap)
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
    /// A quota override with an empty id or a scope listed twice.
    Override,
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
                "quota caps require hard and freeze to be above soft and at most 1 (soft {soft_cap}, hard {hard_cap}, freeze {freeze_cap})"
            ),
            Self::PollInterval { interval } => write!(
                f,
                "quota poll intervals must be above zero and at most {MAX_POLL_INTERVAL:?} (got {interval:?})"
            ),
            Self::Override => write!(
                f,
                "a quota override needs a Space (and work item) id and may be listed once"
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
    /// PinnedFreeze cannot continue: the work would pass the effective cap
    /// ([`BrokerConfig::cap_for`]), or the provider needs sign-in or
    /// its usage is unknown or stale. `fraction` is the last usage before this
    /// work (it can be under the cap when the cost is what does not fit);
    /// `None` when unknown.
    Freeze {
        provider: Provider,
        fraction: Option<f32>,
    },
}

/// The source side of an automatic worker transfer. Both the boundary
/// watcher and the durable transfer claimant need to check this under the
/// chat's dispatch lock. A caller still has to check its destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutomaticTransferQuota {
    KeepOwner,
    WaitForReading,
    WaitForReset { reset_at: DateTime<Utc> },
    ConsiderDestination,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AdmissionVerdict {
    AccountUnverified,
    AccountMismatch,
    NeedsSignIn,
    ReadingMissing,
    ReadingIncomplete,
    ReadingStale,
    Capped,
    Reserved,
    /// The provider rejected the login's access token. Not a generic outage.
    TokenExpired,
    KeychainUnreadable,
    AccountRemoved,
    /// The chat's login pin changed after the run resolved it.
    PinCleared,
}

impl AdmissionVerdict {
    /// The recovery step a receipt names for a verdict that needs one.
    pub fn recovery(self) -> Option<&'static str> {
        match self {
            AdmissionVerdict::TokenExpired => Some(
                "Sign in to this login again in Settings; held work resumes after the next successful usage check.",
            ),
            AdmissionVerdict::KeychainUnreadable => {
                Some("Check that this login's credential store is readable and contains valid credentials, or sign in to it again.")
            }
            AdmissionVerdict::AccountRemoved => {
                Some("Start a new chat on another login; this chat's login was removed.")
            }
            AdmissionVerdict::PinCleared => {
                Some("The chat's login changed while the message was queued; send it again.")
            }
            _ => None,
        }
    }
}

/// Redacted facts from the same decision that updates reservations. The
/// limiting source is the ordinal in the sample's plan and credit windows.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct AccountAdmission {
    pub verdict: AdmissionVerdict,
    pub checked_at: DateTime<Utc>,
    pub polled_at: Option<DateTime<Utc>>,
    /// The outcome of the probe at `polled_at`, to line up with the menu.
    pub probe_outcome: Option<ProbeOutcome>,
    pub account_matched: bool,
    pub estimated_attempt_fraction: f32,
    pub usage_fraction: Option<f32>,
    pub limiting_source: Option<usize>,
    pub limiting_reset_at: Option<DateTime<Utc>>,
    pub pending_fraction: Option<f32>,
    pub policy: ProviderQuotaPolicy,
    pub cap: f32,
    pub reservation: Option<u64>,
    /// For `ReadingIncomplete`: the plan and the windows that did arrive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reading_detail: Option<String>,
}

impl AccountAdmission {
    /// Whether the submission may reach the provider: a reservation was taken.
    /// A quota override never reaches the broker (the gate skips every check).
    pub fn admitted(&self) -> bool {
        self.reservation.is_some()
    }
}

#[derive(Default)]
struct ProviderState {
    reading: Option<ProbeReading>,
    reading_at: Option<DateTime<Utc>>,
    invalidation_epoch: u64,
    account: Option<ProbeAccount>,
    last_polled: Option<DateTime<Utc>>,
    outcome: Option<ProbeOutcome>,
    needs_sign_in: bool,
    incomplete: bool,
    incomplete_detail: Option<String>,
    fallback_fraction: Option<f32>,
    /// Smooth weighted round-robin credit.
    wrr: f32,
    /// When a claim last used this source; a managed source that stays idle
    /// for [`IDLE_SOURCE_INTERVALS`] poll intervals stops being polled.
    last_claimed: Option<DateTime<Utc>>,
    /// What this source's turns really spent, from its readings.
    spend: TurnSpend,
}

/// Measured per-turn spend of one source (C15). Each new reading of the same
/// login, with no window reset since the last, gives one sample: the rise of
/// its account-wide windows, in 5-hour share, over the turns started between
/// the two readings.
#[derive(Default)]
struct TurnSpend {
    /// `(label, used, resets_at)` of the last reading's account-wide windows.
    basis: Vec<(String, f32, Option<DateTime<Utc>>)>,
    /// Turns started since the basis reading.
    turns: u32,
    samples: std::collections::VecDeque<f32>,
}

impl TurnSpend {
    fn turn_started(&mut self) {
        self.turns = self.turns.saturating_add(1);
    }

    /// Take a new reading as the basis, sampling the spend since the last one.
    /// `same_login` false starts over.
    fn observe(&mut self, provider: Provider, reading: &ProbeReading, same_login: bool) {
        let windows: Vec<_> = reading.windows.iter()
            .filter(|w| matches!(w.scope, UsageWindowScope::AccountWide))
            .map(|w| (w.label.clone(), w.used_fraction, w.resets_at))
            .collect();
        if !same_login {
            self.samples.clear();
        } else if self.turns > 0 {
            // The largest rise of any window seen in both readings, as 5-hour
            // share; a reset window (a fall or a new reset time) gives none.
            let rise = windows.iter().filter_map(|(label, used, resets_at)| {
                let (_, before, _) = self.basis.iter()
                    .find(|(l, _, r)| l == label && r == resets_at)?;
                let scale = window_cost(provider, 1.0, label, &UsageWindowScope::AccountWide);
                (*used >= *before && scale > 0.0).then(|| (used - before) / scale)
            }).fold(None, |max: Option<f32>, rise| Some(max.map_or(rise, |m| m.max(rise))));
            if let Some(rise) = rise.filter(|r| r.is_finite()) {
                if self.samples.len() == MEASURED_SAMPLES {
                    self.samples.pop_front();
                }
                self.samples.push_back(rise / self.turns as f32);
            }
        }
        self.basis = windows;
        self.turns = 0;
    }

    /// The reserve for one turn: the configured `cost`, or the 75th percentile
    /// of the measured samples when there are enough and it is higher. Only
    /// Codex turns are sized from measurement.
    fn reserve(&self, provider: Provider, cost: f32) -> f32 {
        if provider != Provider::Codex || self.samples.len() < MEASURED_MIN_SAMPLES {
            return cost;
        }
        let mut sorted: Vec<f32> = self.samples.iter().copied().collect();
        sorted.sort_by(f32::total_cmp);
        let p75 = sorted[((sorted.len() - 1) as f32 * 0.75).round() as usize];
        cost.max(p75)
    }
}

impl ProviderState {
    /// When this source's reading was observed, if it is a reading kept
    /// across failed probes that may still admit work: younger than
    /// [`STALE_GRACE_MAX_AGE`] with no window reset since. A Claude reading is
    /// kept across usage-endpoint rate limits, and any provider's across a
    /// probe that answered with no usage windows (C15).
    fn aged_reading_at(&self, provider: Provider, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let grace = chrono::Duration::from_std(STALE_GRACE_MAX_AGE).unwrap();
        let reading = self.reading.as_ref().filter(|r| !r.windows.is_empty())?;
        let reading_at = self.reading_at?;
        let kept = match self.outcome {
            Some(ProbeOutcome::RateLimited) => provider == Provider::ClaudeCode,
            Some(ProbeOutcome::Empty) => true,
            _ => false,
        };
        (kept
            && self.last_polled.is_some()
            && now - reading_at < grace
            && !reset_passed(reading, now))
        .then_some(reading_at)
    }
}

/// A managed source nobody has claimed for this many poll intervals is
/// dropped. The startup drain re-claims held work, which registers it again.
pub(crate) const IDLE_SOURCE_INTERVALS: i32 = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReservationScope {
    /// Conservative fallback (unmapped or unspecified model): counts against
    /// every window and every model group on the pool.
    All,
    /// Applies only to `AccountWide` windows (e.g. a model with no dedicated
    /// `ModelFamily` window on a provider that has `AccountWide` windows).
    AccountOnly,
    /// Applies to `AccountWide` windows plus the canonicalized `ModelFamily`
    /// names in this set.
    Families(BTreeSet<String>),
}

#[derive(Clone)]
struct Reservation {
    provider: Provider,
    pool: Option<[u8; 32]>,
    scope: ReservationScope,
    fraction: f32,
    taken_at: DateTime<Utc>,
}

impl Reservation {
    fn applies_to_window(&self, window_scope: &UsageWindowScope) -> bool {
        match window_scope {
            UsageWindowScope::AccountWide => true,
            UsageWindowScope::ModelFamily(family) => match &self.scope {
                ReservationScope::All => true,
                ReservationScope::AccountOnly => false,
                ReservationScope::Families(families) => families.contains(&canonical_family(family)),
            },
        }
    }
}

fn canonical_family(name: &str) -> String {
    name.trim().to_ascii_lowercase()
}

/// Split a model ID, display name, or group label into lowercase alphanumeric
/// tokens so comparisons never suffer from raw substring collisions (e.g.
/// `gpt-4` vs `gpt-4o`, `pro` vs `prompt`).
fn model_tokens(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .map(|tok| tok.to_ascii_lowercase())
        .collect()
}

/// Trailing tokens on a model ID that represent a dated snapshot, revision, or
/// reasoning effort rather than a distinct model tier (like `mini` or `flash`).
fn is_version_or_effort_suffix(tok: &str) -> bool {
    if tok.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    if let Some(rest) = tok.strip_prefix('v')
        && !rest.is_empty()
        && rest.chars().all(|c| c.is_ascii_digit())
    {
        return true;
    }
    matches!(
        tok,
        "latest" | "default" | "preview" | "minimal" | "low" | "medium" | "high" | "xhigh"
    )
}

/// Whether a member model label from a group's `models` list matches the
/// requested model tokens. Exact token equality matches; a longer requested ID
/// matches only when every trailing token is a version/date/effort suffix.
fn member_matches_model(member: &str, req_tokens: &[String]) -> bool {
    let mem_tokens = model_tokens(member);
    if mem_tokens.is_empty() || req_tokens.len() < mem_tokens.len() {
        return false;
    }
    if req_tokens[..mem_tokens.len()] != mem_tokens[..] {
        return false;
    }
    req_tokens[mem_tokens.len()..]
        .iter()
        .all(|tok| is_version_or_effort_suffix(tok))
}

/// Whether a `UsageWindowScope::ModelFamily(family)` name matches `req_tokens`
/// when explicit member matching did not narrow the group.
fn family_matches_model(family: &str, req_tokens: &[String]) -> bool {
    const GENERIC: &[&str] = &[
        "model", "models", "group", "family", "tier", "limit", "weekly", "week", "5h", "daily",
    ];
    const SEPARATORS: &[&str] = &["and", "or"];
    const TIER_QUALIFIERS: &[&str] = &["mini", "flash", "lite", "nano", "turbo", "pro", "ultra"];

    let mut clauses: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    for part in family.split([',', '/', '&', '+']) {
        for tok in model_tokens(part) {
            if SEPARATORS.contains(&tok.as_str()) {
                if !current.is_empty() {
                    clauses.push(std::mem::take(&mut current));
                }
            } else if !GENERIC.contains(&tok.as_str()) {
                current.push(tok);
            }
        }
        if !current.is_empty() {
            clauses.push(std::mem::take(&mut current));
        }
    }

    clauses.into_iter().any(|clause| {
        if clause.is_empty() || req_tokens.len() < clause.len() {
            return false;
        }
        if clause.len() == 1 {
            // Single-word family (e.g. "Gemini", "Claude", "GPT", "Opus", "Sonnet").
            return req_tokens.iter().any(|tok| tok == &clause[0]);
        }
        // Multi-token specific model group (e.g. "Gemini 4 Carbon", "Gemini 4 Pro"):
        // require contiguous token match and do not match a distinct tier suffix
        // (so "Gemini 4 Pro" does not match "gemini-4-pro-mini").
        req_tokens.windows(clause.len()).enumerate().any(|(start, slice)| {
            if slice != clause.as_slice() {
                return false;
            }
            let trailing = &req_tokens[start + clause.len()..];
            !trailing
                .iter()
                .any(|tok| TIER_QUALIFIERS.contains(&tok.as_str()))
        })
    })
}

/// Windows that limit work whose model is not yet known (provider-level
/// status, wake line and failover eligibility). Account-wide windows limit
/// every model. Without any, the provider has room while some model family
/// does, so the family with the most room speaks for it: one exhausted family
/// (Antigravity's "Gemini Models · Week") must not cap models of the others.
/// The submission itself names its model and is checked against that model's
/// own windows.
fn unspecified_model_indices(reading: &ProbeReading) -> Vec<usize> {
    let all: Vec<usize> = (0..reading.windows.len()).collect();
    let account_wide: Vec<usize> = all
        .iter()
        .copied()
        .filter(|&i| matches!(reading.windows[i].scope, UsageWindowScope::AccountWide))
        .collect();
    if !account_wide.is_empty() {
        return account_wide;
    }
    let mut families: BTreeMap<String, (f32, Vec<usize>)> = BTreeMap::new();
    for &i in &all {
        if let UsageWindowScope::ModelFamily(f) = &reading.windows[i].scope {
            let entry = families.entry(canonical_family(f)).or_insert((0.0, Vec::new()));
            let used = reading.windows[i].used_fraction;
            // A non-finite figure poisons its family so evaluation fails closed.
            entry.0 = if used.is_finite() && entry.0.is_finite() { entry.0.max(used) } else { f32::NAN };
            entry.1.push(i);
        }
    }
    families
        .into_values()
        .filter(|(used, _)| used.is_finite())
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, idx)| idx)
        .unwrap_or(all)
}

/// Resolve which windows in `reading` apply to `model` and what reservation
/// scope should be taken.
///
/// - When `model` is `None`/empty, falls back conservatively to all windows and
///   `ReservationScope::All`.
/// - Explicit member lists (`window.models`) take precedence when any window
///   lists a matching member, preserving multi-group union if a model appears
///   in multiple groups.
/// - Otherwise falls back to matching `UsageWindowScope::ModelFamily` names.
/// - Always includes all `AccountWide` windows.
/// - If `model` matches no `ModelFamily` window AND the reading has no
///   `AccountWide` windows (e.g. an unmapped model on Antigravity), falls back
///   conservatively to all windows and `ReservationScope::All`.
fn resolve_model_scope(reading: &ProbeReading, model: Option<&str>) -> (ReservationScope, Vec<usize>) {
    let all_indices = || (0..reading.windows.len()).collect::<Vec<_>>();
    let unspecified = || (ReservationScope::All, unspecified_model_indices(reading));
    let Some(model) = model.map(str::trim).filter(|m| !m.is_empty()) else {
        return unspecified();
    };
    let req_tokens = model_tokens(model);
    if req_tokens.is_empty() {
        return unspecified();
    }

    let mut account_wide = Vec::new();
    let mut family_windows = Vec::new();
    for (idx, w) in reading.windows.iter().enumerate() {
        match &w.scope {
            UsageWindowScope::AccountWide => account_wide.push(idx),
            UsageWindowScope::ModelFamily(fam) => family_windows.push((idx, fam.as_str(), &w.models)),
        }
    }

    let explicit_matches: Vec<(usize, &str)> = family_windows
        .iter()
        .filter(|(_, _, models)| models.iter().any(|m| member_matches_model(m, &req_tokens)))
        .map(|(idx, fam, _)| (*idx, *fam))
        .collect();

    let matched_families: Vec<(usize, &str)> = if !explicit_matches.is_empty() {
        let mut combined = explicit_matches;
        for &(idx, fam, models) in &family_windows {
            if models.is_empty() && family_matches_model(fam, &req_tokens) {
                combined.push((idx, fam));
            }
        }
        combined
    } else {
        family_windows
            .iter()
            .filter(|(_, fam, _)| family_matches_model(fam, &req_tokens))
            .map(|(idx, fam, _)| (*idx, *fam))
            .collect()
    };

    if !matched_families.is_empty() {
        let mut families = BTreeSet::new();
        let mut indices = account_wide;
        for (idx, fam) in matched_families {
            families.insert(canonical_family(fam));
            indices.push(idx);
        }
        indices.sort_unstable();
        indices.dedup();
        (ReservationScope::Families(families), indices)
    } else if !account_wide.is_empty() {
        (ReservationScope::AccountOnly, account_wide)
    } else {
        (ReservationScope::All, all_indices())
    }
}

#[derive(Default)]
struct State {
    active: bool,
    /// The Default login's reading per provider.
    providers: BTreeMap<Provider, ProviderState>,
    /// Managed logins' readings, registered at their first claim.
    managed: BTreeMap<(Provider, String), ProviderState>,
    /// Dispatched work that probes may not reflect yet.
    reservations: BTreeMap<u64, Reservation>,
    next_reservation: u64,
    current: Option<Provider>,
    /// Sources with a probe in flight.
    polling: BTreeSet<(Provider, Source)>,
}

impl State {
    fn entry(&self, provider: Provider, source: &Source) -> Option<&ProviderState> {
        match source {
            Source::Default => self.providers.get(&provider),
            Source::Managed(id) => self.managed.get(&(provider, id.clone())),
        }
    }

    fn entry_mut(&mut self, provider: Provider, source: &Source) -> &mut ProviderState {
        match source {
            Source::Default => self.providers.entry(provider).or_default(),
            Source::Managed(id) => self.managed.entry((provider, id.clone())).or_default(),
        }
    }

    /// `(provider, pool, reading_at)` for every source whose reading is kept
    /// across rate limits within the grace (see [`ProviderState::aged_reading_at`]).
    /// `reading_at` is the pool's latest reading from any source, so a fresh
    /// reading by another login on the same account covers the launches the
    /// aged one cannot.
    fn unobserved_pools(&self, now: DateTime<Utc>) -> Vec<(Provider, Option<[u8; 32]>, DateTime<Utc>)> {
        let entries = || {
            let defaults = self.providers.iter().map(|(p, e)| (*p, e));
            let managed = self.managed.iter().map(|((p, _), e)| (*p, e));
            defaults.chain(managed)
        };
        let latest = |provider: Provider, pool: Option<[u8; 32]>| {
            entries()
                .filter(|(p, e)| *p == provider && e.account.map(|a| a.pool) == pool)
                .filter_map(|(_, e)| e.reading.as_ref().and(e.reading_at))
                .max()
        };
        entries()
            .filter_map(|(provider, entry)| {
                let at = entry.aged_reading_at(provider, now)?;
                let pool = entry.account.map(|a| a.pool);
                Some((provider, pool, latest(provider, pool).map_or(at, |l| l.max(at))))
            })
            .collect()
    }

    fn pool_of(&self, provider: Provider, source: &Source) -> Option<[u8; 32]> {
        self.entry(provider, source)
            .and_then(|entry| entry.account)
            .map(|account| account.pool)
    }

    fn reservations_in(
        &self,
        provider: Provider,
        source: &Source,
    ) -> impl Iterator<Item = &Reservation> {
        let pool = self.pool_of(provider, source);
        self.reservations
            .values()
            .filter(move |r| r.provider == provider && r.pool == pool)
    }

    fn reservations_for(&self, provider: Provider) -> impl Iterator<Item = &Reservation> {
        self.reservations_in(provider, &Source::Default)
    }

    /// Reserved share of the source's own pool. A managed login on the same
    /// account as Default shares the pool, so shares its reservations too.
    fn inflight_in(&self, provider: Provider, source: &Source) -> f32 {
        self.reservations_in(provider, source)
            .map(|r| r.fraction)
            .sum()
    }

    /// Reserved share applicable to one window scope on `(provider, source)`,
    /// each reservation scaled to the window (see [`window_cost`]).
    fn inflight_for_window(
        &self,
        provider: Provider,
        source: &Source,
        window_scope: &UsageWindowScope,
        label: &str,
    ) -> f32 {
        self.reservations_in(provider, source)
            .filter(|r| r.applies_to_window(window_scope))
            .map(|r| window_cost(provider, r.fraction, label, window_scope))
            .sum()
    }

    /// Every reservation on `(provider, source)`, scaled to one window.
    fn inflight_all_for_label(
        &self,
        provider: Provider,
        source: &Source,
        window_scope: &UsageWindowScope,
        label: &str,
    ) -> f32 {
        self.reservations_in(provider, source)
            .map(|r| window_cost(provider, r.fraction, label, window_scope))
            .sum()
    }

    fn inflight(&self, provider: Provider) -> f32 {
        self.inflight_in(provider, &Source::Default)
    }

    /// Used fraction including reservations; `None` when unknown.
    fn effective(&self, provider: Provider) -> Option<f32> {
        self.effective_in_for_model(provider, &Source::Default, None)
    }

    fn effective_in_for_model(
        &self,
        provider: Provider,
        source: &Source,
        model: Option<&str>,
    ) -> Option<f32> {
        let entry = self.entry(provider, source)?;
        if let Some(reading) = entry.reading.as_ref() {
            let (_, limiting) =
                evaluate_reading_for_model(self, provider, source, reading, model, 0.0)?;
            return Some(limiting.used + limiting.pending);
        }
        let fallback = entry.fallback_fraction?;
        if !fallback.is_finite() || fallback < 0.0 {
            return None;
        }
        Some(fallback + self.inflight_in(provider, source))
    }
}

/// Clears a source's in-flight mark, also when its probe panics.
struct Flight<'a> {
    broker: &'a QuotaBroker,
    key: (Provider, Source),
}

impl Drop for Flight<'_> {
    fn drop(&mut self) {
        let mut state = self
            .broker
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.polling.remove(&self.key);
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
fn reading_sources(
    reading: &ProbeReading,
) -> impl Iterator<Item = (f32, Option<DateTime<Utc>>)> + '_ {
    let windows = reading.windows.iter().flat_map(|w| {
        std::iter::once(w.used_fraction)
            .chain(w.credit_budget_fraction)
            .map(|f| (f, w.resets_at))
    });
    windows.chain(reading.credit_budget_fraction.map(|f| (f, None)))
}

fn usage_sources(p: &ProviderState) -> impl Iterator<Item = (f32, Option<DateTime<Utc>>)> + '_ {
    p.reading
        .as_ref()
        .into_iter()
        .flat_map(reading_sources)
        .chain(
            p.fallback_fraction
                .filter(|_| p.reading.is_none())
                .map(|f| (f, None)),
        )
}

/// Missing, non-finite and negative usage figures cannot establish headroom.
fn highest_fraction(sources: impl Iterator<Item = (f32, Option<DateTime<Utc>>)>) -> Option<f32> {
    let mut highest = None::<f32>;
    for (used, _) in sources {
        if !used.is_finite() || used < 0.0 {
            return None;
        }
        highest = Some(highest.map_or(used, |previous| previous.max(used)));
    }
    highest
}

fn used_fraction(p: &ProviderState) -> Option<f32> {
    highest_fraction(usage_sources(p))
}

/// How long after a launch its usage may still be missing from a provider
/// reading. A reservation older than this at observation time is dropped.
///
/// The lag is deliberate: a launch's usage can appear in a reading up to this
/// long after it started, so a reservation taken inside the window before an
/// observation still counts (the reading may not include it yet). One older
/// than the window is assumed to be in the figure already. A reading that
/// lags longer than this undercounts briefly until the next poll.
const RESERVATION_SETTLE: Duration = Duration::from_secs(60);

/// `cost` (a share of `provider`'s 5-hour window) as a share of the window
/// labelled `label` with `scope` (see [`quota_costs::window_share`]).
fn window_cost(provider: Provider, cost: f32, label: &str, scope: &UsageWindowScope) -> f32 {
    quota_costs::window_share(provider, cost, label, scope)
}

/// A credit reading can tighten a limit, but does not establish plan headroom.
fn authoritative_fraction(reading: &ProbeReading) -> Option<f32> {
    if reading.windows.is_empty() {
        return None;
    }
    highest_fraction(reading_sources(reading))
}

#[derive(Debug, Clone, Copy)]
struct EvaluatedSource {
    ordinal: usize,
    used: f32,
    pending: f32,
    /// The launch cost as charged to this window.
    cost: f32,
    /// What one unit of 5-hour share is on this window.
    scale: f32,
    resets_at: Option<DateTime<Utc>>,
}

/// Evaluate all sources in `reading` that apply to `model`, returning the
/// reservation scope to take and the limiting source (highest
/// `used + pending + cost`, with `cost` scaled to each window's length).
/// Missing, non-finite, or negative figures fail closed (`None`).
fn evaluate_reading_for_model(
    state: &State,
    provider: Provider,
    source: &Source,
    reading: &ProbeReading,
    model: Option<&str>,
    cost: f32,
) -> Option<(ReservationScope, EvaluatedSource)> {
    let (res_scope, window_indices) = resolve_model_scope(reading, model);
    if window_indices.is_empty() && reading.credit_budget_fraction.is_none() {
        return None;
    }
    let all_inflight = state.inflight_in(provider, source);
    let conservative = res_scope == ReservationScope::All;

    let mut ordinal = 0usize;
    let mut limiting: Option<EvaluatedSource> = None;

    let mut consider = |ord: usize,
                        used: f32,
                        pending: f32,
                        cost: f32,
                        scale: f32,
                        resets_at: Option<DateTime<Utc>>|
     -> bool {
        if !used.is_finite() || used < 0.0 {
            return false;
        }
        let candidate = EvaluatedSource {
            ordinal: ord,
            used,
            pending,
            cost,
            scale,
            resets_at,
        };
        let replace = match limiting {
            None => true,
            Some(prev) => {
                let cand_eff = candidate.used + candidate.pending + candidate.cost;
                let prev_eff = prev.used + prev.pending + prev.cost;
                cand_eff > prev_eff || (cand_eff == prev_eff && candidate.used > prev.used)
            }
        };
        if replace {
            limiting = Some(candidate);
        }
        true
    };

    for (idx, w) in reading.windows.iter().enumerate() {
        let applicable = window_indices.binary_search(&idx).is_ok();
        let pending = if conservative {
            state.inflight_all_for_label(provider, source, &w.scope, &w.label)
        } else {
            state.inflight_for_window(provider, source, &w.scope, &w.label)
        };
        let scale = window_cost(provider, 1.0, &w.label, &w.scope);
        let w_cost = cost * scale;
        if applicable && !consider(ordinal, w.used_fraction, pending, w_cost, scale, w.resets_at) {
            return None;
        }
        ordinal += 1;
        if let Some(credit) = w.credit_budget_fraction {
            if applicable && !consider(ordinal, credit, pending, w_cost, scale, w.resets_at) {
                return None;
            }
            ordinal += 1;
        }
    }
    if let Some(credit) = reading.credit_budget_fraction
        && !consider(ordinal, credit, all_inflight, cost, 1.0, None)
    {
        return None;
    }

    limiting.map(|lim| (res_scope, lim))
}

/// The label of the usage source at `ordinal`, numbered as
/// `evaluate_reading_for_model` numbers them.
fn source_label(reading: &ProbeReading, ordinal: usize) -> Option<String> {
    let mut next = 0usize;
    for w in &reading.windows {
        if next == ordinal {
            return Some(w.label.clone());
        }
        next += 1;
        if w.credit_budget_fraction.is_some() {
            if next == ordinal {
                return Some(format!("{} credit", w.label));
            }
            next += 1;
        }
    }
    (next == ordinal && reading.credit_budget_fraction.is_some()).then(|| "Credit budget".to_owned())
}

/// Why a launch pinned to one provider was sent to another, in words fit for
/// a note, a refusal or a log line.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RerouteWhy {
    /// The pinned provider still fits under its hard cap with a fresh reading.
    pub pinned_fits: bool,
    /// The pinned provider fits and is under the soft cap, so balancing is
    /// the only reason to move it.
    pub pinned_below_soft: bool,
    pub detail: String,
}

fn reset_passed(reading: &ProbeReading, now: DateTime<Utc>) -> bool {
    reading
        .windows
        .iter()
        .any(|window| window.resets_at.is_some_and(|at| at <= now))
}

/// The hold reason a probe failure names, when it names one.
fn failure_verdict(outcome: Option<ProbeOutcome>) -> Option<AdmissionVerdict> {
    match outcome? {
        ProbeOutcome::TokenExpired => Some(AdmissionVerdict::TokenExpired),
        ProbeOutcome::KeychainUnreadable => Some(AdmissionVerdict::KeychainUnreadable),
        ProbeOutcome::AccountRemoved => Some(AdmissionVerdict::AccountRemoved),
        _ => None,
    }
}

/// Whole percent for words, e.g. `78%`.
fn pct(fraction: f32) -> String {
    // `+ 0.0` turns an empty sum's -0.0 into 0.0, so it never prints "-0%".
    format!("{:.0}%", (fraction + 0.0) * 100.0)
}

/// Tenths of a percent, rounded up or down, ignoring f32 noise so `0.84`
/// stays 84.0. The figures in a verdict note round the way the verdict
/// leans, so the sum shown never contradicts it.
fn tenths(fraction: f32, up: bool) -> i64 {
    let x = (f64::from(fraction + 0.0) * 1000.0 * 1e3).round() / 1e3;
    (if up { x.ceil() } else { x.floor() }) as i64
}

/// `834` tenths as `83.4%`, `840` as `84%`.
fn from_tenths(tenths: i64) -> String {
    if tenths % 10 == 0 {
        format!("{}%", tenths / 10)
    } else {
        format!("{}.{}%", tenths / 10, tenths % 10)
    }
}

/// Four decimals (0.01%), widened to f64 first so `0.85` does not print as
/// `0.8500000238418579`. A sized turn is a small share of a week, so whole
/// percents would show the in-flight share as 0.
fn percent(fraction: f32) -> Value {
    json!((f64::from(fraction) * 10_000.0).round() / 10_000.0)
}

/// What a cap judges: `(used + pending, cost)`. At a cap of 100% or more the
/// only limit left is the provider's own, so in-flight reservations and the
/// launch cost are estimates that must not hold work below real exhaustion
/// (0.94 used plus three 0.02 reservations is not a full plan).
fn admission_figures(used: f32, pending: f32, cost: f32, cap: f32) -> (f32, f32) {
    if cap >= 1.0 { (used, 0.0) } else { (used + pending, cost) }
}

/// [`evaluate_reading_for_model`] for a launch of `cost` on a reading as
/// fresh as `freshness`: an aged reading charges its staleness margin as extra
/// cost, scaled to each window like the cost, so the window it pushes closest
/// to the cap is the limiting one.
fn judge_reading(
    state: &State,
    provider: Provider,
    source: &Source,
    reading: &ProbeReading,
    model: Option<&str>,
    cost: f32,
    freshness: Freshness,
) -> Option<(ReservationScope, EvaluatedSource)> {
    let margin = match freshness {
        Freshness::Aged { margin } => margin,
        Freshness::Fresh | Freshness::Expired => 0.0,
    };
    evaluate_reading_for_model(state, provider, source, reading, model, cost + margin)
}

/// What a cap judges for `limiting` from [`judge_reading`]. A fresh reading
/// uses [`admission_figures`]. An aged one always counts its in-flight share
/// and its cost with the margin, even at a 100% cap, because the provider's
/// figure it would otherwise trust is old.
fn judged_figures(limiting: &EvaluatedSource, freshness: Freshness, cap: f32) -> (f32, f32) {
    match freshness {
        Freshness::Aged { .. } => (limiting.used + limiting.pending, limiting.cost),
        Freshness::Fresh | Freshness::Expired => {
            admission_figures(limiting.used, limiting.pending, limiting.cost, cap)
        }
    }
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
    ///
    /// A reservation outlives its TTL only while its pool's reading is kept
    /// across Claude rate limits from before the launch (so the reading cannot
    /// contain it) and is younger than [`STALE_GRACE_MAX_AGE`]. An aged reading
    /// then still counts every launch since it, and the next usable reading or
    /// the end of the grace drops them.
    fn lock_state(&self) -> MutexGuard<'_, State> {
        let mut state = self.state.lock().unwrap();
        let now = self.clock.now();
        let ttl = self.reservation_ttl();
        let unobserved = state.unobserved_pools(now);
        let settle = chrono::Duration::from_std(RESERVATION_SETTLE).unwrap();
        state.reservations.retain(|_, r| {
            now - r.taken_at < ttl
                || unobserved.iter().any(|(provider, pool, reading_at)| {
                    *provider == r.provider && *pool == r.pool && *reading_at < r.taken_at + settle
                })
        });
        state
    }

    /// Polling happens only while orchestration is active. Reactivating makes
    /// every provider due and its old reading stale, so nothing is dispatched
    /// until `poll_due` has read it again.
    pub fn set_orchestration_active(&self, active: bool) {
        let mut guard = self.lock_state();
        let state = &mut *guard;
        if active && !state.active {
            for entry in state
                .providers
                .values_mut()
                .chain(state.managed.values_mut())
            {
                entry.last_polled = None;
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

    /// A cached reading expires on age or when one of its windows resets.
    fn is_stale(&self, state: &State, provider: Provider, now: DateTime<Utc>) -> bool {
        self.is_stale_in(state, provider, &Source::Default, now)
    }

    /// Estimates have a poll timestamp, but no authoritative observation.
    /// Keep their existing diagnostic age independent of admission freshness.
    fn is_display_stale(&self, state: &State, provider: Provider, now: DateTime<Utc>) -> bool {
        match state.providers.get(&provider) {
            Some(entry) if entry.reading.is_none() => entry.last_polled
                .is_none_or(|at| now - at > self.interval(provider) * STALE_AFTER_INTERVALS),
            _ => self.is_stale(state, provider, now),
        }
    }

    /// How long a source's last good reading stays usable before expiring.
    /// Verified Claude usage-endpoint throttling extends the grace window up to
    /// `reservation_ttl` (that extension is capped at
    /// [`CLAUDE_RATE_LIMITED_MAX_AGE`]; it never shortens the base window) so backoff
    /// retries do not block launches while every in-flight reservation remains
    /// counted against the cached sample.
    fn reading_max_age(
        &self,
        provider: Provider,
        outcome: Option<ProbeOutcome>,
    ) -> chrono::Duration {
        let base = self.interval(provider) * STALE_AFTER_INTERVALS;
        if provider == Provider::ClaudeCode && outcome == Some(ProbeOutcome::RateLimited) {
            let cap = chrono::Duration::from_std(CLAUDE_RATE_LIMITED_MAX_AGE).unwrap();
            base.max(self.reservation_ttl().min(cap))
        } else {
            base
        }
    }

    /// Whether a source's reading may still admit work, and on what margin.
    /// Only a reading kept across Claude usage-endpoint rate limits or across
    /// probes with no usage windows can be [`Freshness::Aged`]; every other
    /// failure drops its reading.
    fn freshness_in(
        &self,
        state: &State,
        provider: Provider,
        source: &Source,
        now: DateTime<Utc>,
    ) -> Freshness {
        if !self.is_stale_in(state, provider, source, now) {
            return Freshness::Fresh;
        }
        match state.entry(provider, source).and_then(|entry| entry.aged_reading_at(provider, now)) {
            Some(reading_at) => {
                let hours = (now - reading_at).num_milliseconds() as f32 / 3_600_000.0;
                Freshness::Aged { margin: STALE_DRIFT_PER_HOUR * hours }
            }
            None => Freshness::Expired,
        }
    }

    /// Each source's reading ages on its own.
    fn is_stale_in(
        &self,
        state: &State,
        provider: Provider,
        source: &Source,
        now: DateTime<Utc>,
    ) -> bool {
        state.entry(provider, source).is_none_or(|entry| {
            let max_age = self.reading_max_age(provider, entry.outcome);
            entry.last_polled.is_none()
                || entry.reading_at.is_none_or(|at| now - at > max_age)
                || entry
                    .reading
                    .as_ref()
                    .is_some_and(|reading| reset_passed(reading, now))
        })
    }

    fn next_poll_at(
        &self,
        entry: &ProviderState,
        provider: Provider,
        now: DateTime<Utc>,
    ) -> DateTime<Utc> {
        let Some(last_polled) = entry.last_polled else {
            return now;
        };
        // Poll on the first reset after the sample, even if the ordinary
        // cadence is longer. If a post-reset probe still reports the expired
        // window, wait for the normal cadence before retrying.
        let ordinary = last_polled + self.interval(provider);
        entry
            .reading
            .as_ref()
            .and_then(|reading| {
                reading
                    .windows
                    .iter()
                    .filter_map(|window| window.resets_at)
                    .filter(|reset| *reset > last_polled)
                    .min()
            })
            .map_or(ordinary, |reset| reset.min(ordinary))
    }

    /// The usage new work is judged on, with the launch cost as charged to the
    /// limiting window. Fallback estimates remain visible in
    /// status, but only a fresh provider reading can authorize spend.
    fn dispatchable_in_for_model(
        &self,
        state: &State,
        provider: Provider,
        source: &Source,
        model: Option<&str>,
        cost: f32,
        now: DateTime<Utc>,
    ) -> Option<(f32, f32)> {
        let entry = state.entry(provider, source)?;
        if entry.needs_sign_in {
            return None;
        }
        let freshness = self.freshness_in(state, provider, source, now);
        if freshness == Freshness::Expired {
            return None;
        }
        let reading = entry.reading.as_ref()?;
        if reading.windows.is_empty() {
            return None;
        }
        let config = self.config();
        let cap = config.cap_for(config.policy, provider);
        let (_, limiting) = judge_reading(state, provider, source, reading, model, cost, freshness)?;
        Some(judged_figures(&limiting, freshness, cap))
    }

    /// Start tracking a managed source so polling reads it. Claims call this;
    /// a source that stops being claimed ages out of the poll set.
    pub(crate) fn register_source(&self, provider: Provider, source: &Source) {
        if *source == Source::Default {
            return;
        }
        let now = self.clock.now();
        let mut state = self.lock_state();
        state.entry_mut(provider, source).last_claimed = Some(now);
    }

    /// Whether a source's last reading came from a different login than
    /// `account`: the cue for one re-poll before a claim decides.
    pub(crate) fn account_changed(
        &self,
        provider: Provider,
        source: &Source,
        account: ProbeAccount,
    ) -> bool {
        let mut state = self.lock_state();
        let entry = state.entry_mut(provider, source);
        let changed = entry.account.is_some_and(|read| read != account);
        if changed {
            entry.reading = None;
            entry.reading_at = None;
            entry.invalidation_epoch += 1;
        }
        changed
    }

    pub(crate) fn invalidate_reading(&self, provider: Provider, source: &Source) {
        let mut state = self.lock_state();
        let entry = state.entry_mut(provider, source);
        entry.reading = None;
        entry.reading_at = None;
        entry.invalidation_epoch += 1;
    }

    /// Whether the source's last probe found its login's token expired.
    #[cfg(test)]
    pub(crate) fn source_outcome(
        &self,
        provider: Provider,
        source: &Source,
    ) -> Option<ProbeOutcome> {
        self.lock_state().entry(provider, source)?.outcome
    }

    /// Poll every provider due by interval or window reset, in parallel, and block
    /// until those probes finish. Returns the Default-login providers polled;
    /// [`Self::poll_due_sources`] also covers managed logins. A no-op while
    /// orchestration is inactive.
    ///
    /// Each source has at most one probe in flight: a concurrent call skips
    /// it and returns without waiting. The lock is not held while probing, so
    /// reads see the last data, and each result as soon as it arrives.
    ///
    /// A usable probe drops reservations for its quota pool that are at least
    /// one poll interval old: the reading has had time to include their usage,
    /// so keeping them would count it twice. Younger ones are kept. A failed
    /// or unusable probe keeps them. The reservation TTL bounds how long
    /// unreleased work can hold headroom while probes keep failing.
    pub fn poll_due(&self) -> Vec<Provider> {
        self.poll_due_sources()
            .into_iter()
            .filter(|(_, source)| *source == Source::Default)
            .map(|(provider, _)| provider)
            .collect()
    }

    /// [`Self::poll_due`] for every source: the Default login of each
    /// provider and each registered managed login. Returns what it polled.
    /// A managed source nobody has claimed for a while is dropped first.
    pub fn poll_due_sources(&self) -> Vec<(Provider, Source)> {
        self.poll_due_sources_holding(&[])
    }

    /// [`Self::poll_due_sources`] for a caller that knows which sources have
    /// held work. Such a source is never dropped for being idle, and is
    /// registered if the broker has not seen it since a restart: only its next
    /// fresh reading, after the reset, wakes the held work.
    pub fn poll_due_sources_holding(&self, held: &[(Provider, Source)]) -> Vec<(Provider, Source)> {
        let now = self.clock.now();
        let due: Vec<(Provider, Source)> = {
            let mut state = self.lock_state();
            if !state.active {
                return Vec::new();
            }
            for (provider, source) in held {
                if *source != Source::Default {
                    state.entry_mut(*provider, source).last_claimed = Some(now);
                }
            }
            let idle = self.interval(Provider::ClaudeCode) * IDLE_SOURCE_INTERVALS;
            state
                .managed
                .retain(|_, entry| entry.last_claimed.is_none_or(|at| now - at <= idle));
            let mut due: Vec<(Provider, Source)> = Provider::ALL
                .into_iter()
                .map(|p| (p, Source::Default))
                .filter(|key| !state.polling.contains(key))
                .filter(|(p, _)| {
                    state
                        .providers
                        .get(p)
                        .is_none_or(|entry| self.next_poll_at(entry, *p, now) <= now)
                })
                .collect();
            for ((provider, id), entry) in &state.managed {
                let key = (*provider, Source::Managed(id.clone()));
                if !state.polling.contains(&key) && self.next_poll_at(entry, *provider, now) <= now
                {
                    due.push(key);
                }
            }
            for key in &due {
                state.polling.insert(key.clone());
            }
            due
        };
        std::thread::scope(|scope| {
            for (provider, source) in &due {
                scope.spawn(move || self.poll_one(*provider, source, now));
            }
        });
        due
    }

    /// Probe one source now, whether or not it is due, unless a probe of it is
    /// already in flight. A claim that sees a login change uses this once.
    pub(crate) fn poll_source_now(&self, provider: Provider, source: &Source) {
        let now = self.clock.now();
        {
            let mut state = self.lock_state();
            if !state.active || !state.polling.insert((provider, source.clone())) {
                return;
            }
        }
        self.poll_one(provider, source, now);
    }

    /// Probe one source outside the lock and apply its result at once.
    fn poll_one(&self, provider: Provider, source: &Source, now: DateTime<Utc>) {
        let _flight = Flight {
            broker: self,
            key: (provider, source.clone()),
        };
        let epoch = self.lock_state().entry_mut(provider, source).invalidation_epoch;
        let (result, age) = match self.probe.probe_observed(provider, source) {
            Ok((sample, age)) => (Ok(sample), age),
            Err(error) => (Err(error), Duration::ZERO),
        };
        let observed_at = chrono::TimeDelta::from_std(age).ok()
            .and_then(|age| now.checked_sub_signed(age))
            .unwrap_or(DateTime::<Utc>::MIN_UTC);
        // Only the Default login has a local ledger to estimate from.
        let fallback = match (&result, source) {
            (Err(_), Source::Default) => self.fallback.local_fraction(provider),
            _ => None,
        };
        let mut state = self.lock_state();
        if state.entry_mut(provider, source).invalidation_epoch != epoch {
            return;
        }
        let rate_limit_gen = match &result {
            Err(ProbeError::ClaudeUsageRateLimited(generation)) => Some(*generation),
            Err(ProbeError::ClaudeUsageRateLimitedCached {
                login_generation, ..
            }) => Some(*login_generation),
            _ => None,
        };
        let retain = provider == Provider::ClaudeCode
            && rate_limit_gen.is_some_and(|generation| {
                state.entry(provider, source).is_some_and(|e| {
                    e.reading.is_some()
                        && e.account
                            .is_some_and(|account| account.login_generation == generation)
                })
            });
        if let Ok((reading, account)) = &result
            && authoritative_fraction(reading).is_some()
            && !reset_passed(reading, self.clock.now())
        {
            // A reservation taken a settle period before this observation is
            // already inside the reading's usage; keeping it would count the
            // launch twice (94% used + 6% reserved read as 100%).
            let settle = chrono::Duration::from_std(RESERVATION_SETTLE)
                .map_or_else(|_| self.interval(provider), |s| s.min(self.interval(provider)));
            let pool = account.map(|account| account.pool);
            state.reservations.retain(|_, r| {
                r.provider != provider || r.pool != pool || r.taken_at + settle >= observed_at
            });
        }
        let outcome = ProbeOutcome::of(&result);
        tracing::info!(target: "quota", provider = provider.slug(), source = %source.key(), ?outcome, "usage probe");
        let entry = state.entry_mut(provider, source);
        // A probe that answers with no usage windows keeps the last real
        // reading of the same login while it is younger than the grace and no
        // window has reset; it then admits as an aged reading (C15).
        let grace = chrono::Duration::from_std(STALE_GRACE_MAX_AGE).unwrap();
        let keep_on_empty = outcome == ProbeOutcome::Empty
            && entry.reading.as_ref().is_some_and(|r| !r.windows.is_empty() && !reset_passed(r, now))
            && entry.reading_at.is_some_and(|at| now - at < grace)
            && match &result {
                Ok((_, account)) => *account == entry.account,
                Err(_) => true,
            };
        entry.last_polled = Some(now);
        entry.outcome = Some(outcome);
        match result {
            Ok((reading, account)) => {
                if !reading.windows.is_empty() && !keep_on_empty {
                    let same_login = entry.account.is_some() && entry.account == account;
                    entry.spend.observe(provider, &reading, same_login);
                }
                if !keep_on_empty {
                    entry.reading = Some(reading);
                    entry.reading_at = Some(observed_at);
                    entry.account = account;
                }
                entry.needs_sign_in = false;
                entry.incomplete = false;
                entry.incomplete_detail = None;
                entry.fallback_fraction = None;
            }
            Err(error) => {
                entry.needs_sign_in = error == ProbeError::NeedsSignIn;
                entry.incomplete_detail = match &error {
                    ProbeError::Incomplete(detail) => detail.clone(),
                    _ => None,
                };
                entry.incomplete = matches!(error, ProbeError::Incomplete(_));
                entry.fallback_fraction = fallback;
                // Preserve a recent sample only across usage-endpoint rate
                // limits. Failed probes never renew its age; resets and max_age
                // still expire it, and dispatch still verifies the login. When
                // a cold source has no reading yet, a verified cached sample
                // from the token's gate can seed it with its original age.
                if !retain && !keep_on_empty {
                    match error {
                        ProbeError::ClaudeUsageRateLimitedCached {
                            login_generation,
                            reading,
                            account,
                            observed_age,
                        } if provider == Provider::ClaudeCode
                            && account.is_some_and(|a| a.login_generation == login_generation)
                            && authoritative_fraction(&reading).is_some() =>
                        {
                            let cached_at = chrono::TimeDelta::from_std(observed_age)
                                .ok()
                                .and_then(|age| now.checked_sub_signed(age))
                                .unwrap_or(DateTime::<Utc>::MIN_UTC);
                            // A seed already stale on arrival (older than the
                            // reading's max age, or past a window reset) is
                            // dropped whole, so it never displaces the
                            // fallback estimate.
                            if now - cached_at <= self.reading_max_age(provider, Some(outcome))
                                && !reset_passed(&reading, now)
                            {
                                entry.reading = Some(reading);
                                entry.reading_at = Some(cached_at);
                                entry.account = account;
                                entry.fallback_fraction = None;
                            } else {
                                entry.reading = None;
                                entry.reading_at = None;
                            }
                        }
                        _ => {
                            entry.reading = None;
                            entry.reading_at = None;
                        }
                    }
                }
            }
        }
    }

    /// Reserve `fraction` of a provider for work in flight, so concurrent
    /// dispatches see it before the next poll. Returns a reservation id.
    pub fn reserve(&self, provider: Provider, fraction: f32) -> u64 {
        let now = self.clock.now();
        let mut state = self.lock_state();
        Self::reserve_locked(
            &mut state,
            provider,
            &Source::Default,
            ReservationScope::All,
            fraction,
            now,
        )
    }

    fn reserve_locked(
        state: &mut State,
        provider: Provider,
        source: &Source,
        scope: ReservationScope,
        fraction: f32,
        now: DateTime<Utc>,
    ) -> u64 {
        state.next_reservation += 1;
        let id = state.next_reservation;
        let pool = state.pool_of(provider, source);
        state.reservations.insert(
            id,
            Reservation {
                provider,
                pool,
                scope,
                fraction,
                taken_at: now,
            },
        );
        id
    }

    /// Count work that goes out whatever the caps say, such as a message
    /// steered into a running turn, against `(provider, source)` until a
    /// reading covers it or it expires.
    pub(crate) fn reserve_unchecked(
        &self,
        provider: Provider,
        source: &Source,
        account: Option<ProbeAccount>,
        model: Option<&str>,
        cost: f32,
    ) -> u64 {
        let now = self.clock.now();
        let mut state = self.lock_state();
        let scope = state
            .entry(provider, source)
            .and_then(|entry| entry.reading.as_ref())
            .map_or(ReservationScope::All, |reading| resolve_model_scope(reading, model).0);
        let id = Self::reserve_locked(&mut state, provider, source, scope, cost, now);
        // The account the work actually runs on, when it is known, owns it.
        if let Some(account) = account
            && let Some(reservation) = state.reservations.get_mut(&id)
        {
            reservation.pool = Some(account.pool);
        }
        id
    }

    /// Count a turn that goes out without admission (a user-typed turn past
    /// the cap, a turn under a quota override) against `(provider, source)`,
    /// sized like an admitted turn, and as a turn for the measured spend.
    /// Nothing is polled. A source with no state yet is left alone.
    pub(crate) fn reserve_turn_unchecked(
        &self,
        provider: Provider,
        source: &Source,
        account: Option<ProbeAccount>,
        model: Option<&str>,
        cost: f32,
    ) -> Option<u64> {
        let cost = {
            let mut state = self.lock_state();
            let entry = match source {
                Source::Default => state.providers.get_mut(&provider),
                Source::Managed(id) => state.managed.get_mut(&(provider, id.clone())),
            }?;
            entry.spend.turn_started();
            entry.spend.reserve(provider, cost)
        };
        Some(self.reserve_unchecked(provider, source, account, model, cost))
    }

    /// The reserve a turn of configured `cost` takes on `(provider, source)`.
    #[cfg(test)]
    pub(crate) fn turn_reserve(&self, provider: Provider, source: &Source, cost: f32) -> f32 {
        self.lock_state().entry(provider, source).map_or(cost, |entry| entry.spend.reserve(provider, cost))
    }

    /// A no-op for a reservation already released, aged out or expired.
    pub fn release(&self, id: u64) {
        self.lock_state().reservations.remove(&id);
    }

    #[cfg(test)]
    pub(crate) fn reservations_issued(&self) -> u64 {
        self.lock_state().next_reservation
    }

    /// Used fraction including in-flight reservations; `None` when unknown.
    pub fn effective_fraction(&self, provider: Provider) -> Option<f32> {
        self.effective_fraction_for_model(provider, None)
    }

    /// Used fraction including in-flight reservations for `model`; `None` when unknown.
    pub fn effective_fraction_for_model(
        &self,
        provider: Provider,
        model: Option<&str>,
    ) -> Option<f32> {
        self.lock_state()
            .effective_in_for_model(provider, &Source::Default, model)
    }

    /// An automatic transfer waits when all blocking windows reset within
    /// `short_wait`. A wait hint never authorizes the next turn. Only a new
    /// dispatch decision on a fresh observation can do that.
    pub fn automatic_transfer_quota(
        &self,
        provider: Provider,
        short_wait: chrono::TimeDelta,
    ) -> AutomaticTransferQuota {
        self.automatic_transfer_quota_for_model(provider, None, short_wait)
    }

    /// [`Self::automatic_transfer_quota`] scoped to `model`'s applicable windows.
    pub fn automatic_transfer_quota_for_model(
        &self,
        provider: Provider,
        model: Option<&str>,
        short_wait: chrono::TimeDelta,
    ) -> AutomaticTransferQuota {
        let state = self.lock_state();
        let now = self.clock.now();
        let config = self.config();
        if config.policy == ProviderQuotaPolicy::PinnedFreeze {
            return AutomaticTransferQuota::KeepOwner;
        }
        let Some(reading) = state.providers.get(&provider).and_then(|entry| {
            self.dispatchable_in_for_model(&state, provider, &Source::Default, model, 0.0, now)?;
            entry.reading.as_ref()
        }) else {
            return AutomaticTransferQuota::WaitForReading;
        };
        let cap = config.cap_for(config.policy, provider);
        let (_, window_indices) = resolve_model_scope(reading, model);
        let applicable = window_indices
            .into_iter()
            .flat_map(|idx| {
                let w = &reading.windows[idx];
                std::iter::once(w.used_fraction)
                    .chain(w.credit_budget_fraction)
                    .map(move |f| (f, w.resets_at))
            })
            .chain(reading.credit_budget_fraction.map(|f| (f, None)));
        let mut blocking_resets = applicable
            .filter_map(|(used, reset)| (used >= cap).then_some(reset))
            .peekable();
        if blocking_resets.peek().is_none() {
            return AutomaticTransferQuota::KeepOwner;
        }
        let reset_at = blocking_resets.try_fold(now, |latest, reset| {
            reset
                .filter(|next| *next > now && *next - now <= short_wait)
                .map(|next| latest.max(next))
        });
        match reset_at {
            Some(reset_at) => AutomaticTransferQuota::WaitForReset { reset_at },
            None => AutomaticTransferQuota::ConsiderDestination,
        }
    }

    /// Choose where the next unit of work runs, without reserving anything.
    pub fn decide(&self, policy: ProviderQuotaPolicy, pinned: Provider) -> Decision {
        let now = self.clock.now();
        let mut state = self.lock_state();
        self.decide_locked(&mut state, policy, pinned, None, LaunchCost::Share(0.0), now, &Provider::ALL)
    }

    /// Decide and, on dispatch, reserve `cost` under one lock, so a burst of
    /// spawns sees each other's reservations. Returns the decision and the
    /// reservation id when the fresh reading and effective cap permit work.
    pub fn dispatch(
        &self,
        policy: ProviderQuotaPolicy,
        pinned: Provider,
        cost: impl Into<LaunchCost>,
    ) -> (Decision, Option<u64>) {
        let (decision, reservation, _) =
            self.dispatch_with_policy(Some(policy), pinned, None, cost.into(), &Provider::ALL);
        (decision, reservation)
    }

    /// Apply the saved policy and caps from one snapshot, also used for the verdict.
    #[cfg(test)]
    pub(crate) fn dispatch_configured(
        &self,
        pinned: Provider,
        cost: impl Into<LaunchCost>,
        eligible: &[Provider],
    ) -> (Decision, Option<u64>, BrokerConfig) {
        self.dispatch_with_policy(None, pinned, None, cost.into(), eligible)
    }

    /// Admit a submission on its resolved route. A persisted chat already
    /// has a harness and account binding, so this never selects a fallback.
    #[cfg(test)]
    pub(crate) fn dispatch_exact_configured(
        &self,
        provider: Provider,
        cost: f32,
    ) -> (Decision, Option<u64>, BrokerConfig) {
        let mut state = self.lock_state();
        let now = self.clock.now();
        let config = self.config();
        let decision = self.decide_exact(&state, config, provider, None, cost, now);
        let reservation = matches!(decision, Decision::Dispatch(_)).then(|| {
            Self::reserve_locked(
                &mut state,
                provider,
                &Source::Default,
                ReservationScope::All,
                cost,
                now,
            )
        });
        (decision, reservation, config)
    }

    /// Reserve only if the reading came from the verified login this
    /// submission will use. Credential rotation can invalidate a reading
    /// while keeping its pool's outstanding reservations in force.
    pub fn dispatch_on_account(
        &self,
        provider: Provider,
        account: Option<ProbeAccount>,
        cost: f32,
    ) -> AccountAdmission {
        self.dispatch_on_source_for_model(provider, &Source::Default, account, None, None, cost)
    }

    /// [`Self::dispatch_on_account`] against one source's own reading.
    /// `unverified_because` names why `account` is `None` when the caller
    /// knows (a removed login, an unreadable Keychain, a changed pin);
    /// otherwise the source's last probe failure, if it names one, is used.
    pub fn dispatch_on_source(
        &self,
        provider: Provider,
        source: &Source,
        account: Option<ProbeAccount>,
        unverified_because: Option<AdmissionVerdict>,
        cost: f32,
    ) -> AccountAdmission {
        self.dispatch_on_source_for_model(
            provider,
            source,
            account,
            unverified_because,
            None,
            cost,
        )
    }

    /// [`Self::dispatch_on_source`] scoped to `model`'s applicable windows and
    /// reservations. When `model` is `None` or cannot be mapped to a group,
    /// falls back conservatively in both directions.
    #[allow(clippy::too_many_arguments)]
    pub fn dispatch_on_source_for_model(
        &self,
        provider: Provider,
        source: &Source,
        account: Option<ProbeAccount>,
        unverified_because: Option<AdmissionVerdict>,
        model: Option<&str>,
        cost: f32,
    ) -> AccountAdmission {
        let mut state = self.lock_state();
        let now = self.clock.now();
        let config = self.config();
        let cost = state.entry(provider, source).map_or(cost, |entry| entry.spend.reserve(provider, cost));
        let mut receipt = AccountAdmission {
            verdict: AdmissionVerdict::AccountUnverified,
            checked_at: now,
            polled_at: None,
            probe_outcome: None,
            account_matched: false,
            estimated_attempt_fraction: cost,
            usage_fraction: None,
            limiting_source: None,
            limiting_reset_at: None,
            pending_fraction: None,
            policy: config.policy,
            cap: config.cap_for(config.policy, provider),
            reservation: None,
            reading_detail: None,
        };
        let entry = state.entry(provider, source);
        let failure = entry.and_then(|entry| failure_verdict(entry.outcome));
        let Some(account) = account else {
            if let Some(entry) = entry {
                receipt.polled_at = entry.last_polled;
                receipt.probe_outcome = entry.outcome;
            }
            if let Some(verdict) = unverified_because.or(failure) {
                receipt.verdict = verdict;
            }
            return receipt;
        };
        let Some(entry) = entry else {
            receipt.verdict = AdmissionVerdict::ReadingMissing;
            return receipt;
        };
        receipt.polled_at = entry.last_polled;
        receipt.probe_outcome = entry.outcome;
        receipt.account_matched = entry.account == Some(account);
        if entry.needs_sign_in {
            receipt.verdict = AdmissionVerdict::NeedsSignIn;
            return receipt;
        }
        if let Some(verdict) = failure {
            receipt.verdict = verdict;
            return receipt;
        }
        if entry.incomplete {
            receipt.verdict = AdmissionVerdict::ReadingIncomplete;
            receipt.reading_detail = entry.incomplete_detail.clone();
            return receipt;
        }
        let Some(reading) = entry.reading.as_ref().filter(|r| !r.windows.is_empty()) else {
            receipt.pending_fraction = Some(state.inflight_in(provider, source));
            receipt.verdict = AdmissionVerdict::ReadingMissing;
            return receipt;
        };
        let Some((res_scope, limiting)) =
            evaluate_reading_for_model(&state, provider, source, reading, model, cost)
        else {
            receipt.pending_fraction = Some(state.inflight_in(provider, source));
            receipt.verdict = AdmissionVerdict::ReadingMissing;
            return receipt;
        };
        receipt.pending_fraction = Some(limiting.pending);
        if !receipt.account_matched {
            receipt.verdict = AdmissionVerdict::AccountMismatch;
            return receipt;
        }
        receipt.usage_fraction = Some(limiting.used);
        receipt.limiting_source = Some(limiting.ordinal);
        receipt.limiting_reset_at = limiting.resets_at;
        // An aged reading admits only if the launch fits with the staleness
        // margin, and otherwise holds as stale. An expired one always holds.
        let freshness = self.freshness_in(&state, provider, source, now);
        let aged_fits = match freshness {
            Freshness::Aged { .. } => {
                judge_reading(&state, provider, source, reading, model, cost, freshness)
                    .is_some_and(|(_, aged)| {
                        let (fraction, scaled) = judged_figures(&aged, freshness, receipt.cap);
                        fits(fraction, scaled, receipt.cap)
                    })
            }
            Freshness::Fresh | Freshness::Expired => true,
        };
        let (fraction, scaled) =
            admission_figures(limiting.used, limiting.pending, limiting.cost, receipt.cap);
        if freshness == Freshness::Expired || !aged_fits {
            receipt.verdict = AdmissionVerdict::ReadingStale;
        } else if fits(fraction, scaled, receipt.cap) {
            receipt.verdict = AdmissionVerdict::Reserved;
            receipt.reservation = Some(Self::reserve_locked(
                &mut state, provider, source, res_scope, cost, now,
            ));
            state.entry_mut(provider, source).spend.turn_started();
        } else {
            receipt.verdict = AdmissionVerdict::Capped;
        }
        receipt
    }

    pub(crate) fn matches_account(&self, provider: Provider, account: ProbeAccount) -> bool {
        self.lock_state()
            .providers
            .get(&provider)
            .and_then(|state| state.account)
            == Some(account)
    }

    /// [`Self::preview_launch`] plus, when the launch moves, why: read before
    /// the decision changes the current provider.
    pub(crate) fn preview_launch_explained(
        &self,
        pinned: Provider,
        model: Option<&str>,
        cost: impl Into<LaunchCost>,
        eligible: &[Provider],
    ) -> (Decision, Option<RerouteWhy>) {
        let cost = cost.into();
        let mut state = self.lock_state();
        let now = self.clock.now();
        let cfg = self.config();
        let current_before = state.current;
        let model_for = |p| (p == pinned).then_some(model).flatten();
        let below_soft = |p| {
            state.effective_in_for_model(p, &Source::Default, model_for(p))
                .is_some_and(|fraction| fraction < cfg.soft_cap)
        };
        let can_dispatch = |p| {
            self.dispatchable_in_for_model(&state, p, &Source::Default, model_for(p), cost.on(p, model_for(p)), now)
                .is_some_and(|(fraction, scaled_cost)| fits(fraction, scaled_cost, cfg.hard_cap_for(p)))
        };
        let current_fits = current_before.is_some_and(can_dispatch);
        let current_eligible = current_before.is_some_and(|c| eligible.contains(&c));
        let below_soft_exists = eligible.iter().any(|&p| can_dispatch(p) && below_soft(p));
        let pinned_fits = can_dispatch(pinned);
        let pinned_below_soft = pinned_fits && below_soft(pinned);
        let decision = self.decide_locked(&mut state, cfg.policy, pinned, model, cost, now, eligible);
        let Decision::Dispatch(to) = decision else {
            return (decision, None);
        };
        if to == pinned {
            return (decision, None);
        }
        let to_below_soft = state
            .effective_in_for_model(to, &Source::Default, model_for(to))
            .is_some_and(|f| f < cfg.soft_cap);
        let soft = pct(cfg.soft_cap);
        // The rule in `decide_balanced`: among eligible providers with a fresh
        // reading that fit under their hard cap, keep the current one while it
        // is under the soft cap; otherwise take those under the soft cap by
        // smooth weighted round-robin, weighted by headroom, or, when none is,
        // the one with the most headroom under its hard cap.
        let why = match (current_before, to_below_soft) {
            _ if !to_below_soft && !below_soft_exists => format!(
                "every eligible provider that fits is at or past the {soft} soft cap, so the one with the most headroom under its hard cap"
            ),
            (Some(c), true) if c == to => format!("the current provider, kept while under the {soft} soft cap"),
            (Some(c), false) if c == to => format!(
                "the current provider, kept because no eligible provider that fits is under the {soft} soft cap"
            ),
            (None, _) => "no current provider yet, so weighted round-robin over eligible providers that fit, by headroom".to_owned(),
            (Some(c), _) => {
                if current_eligible && current_fits && below_soft_exists {
                    format!(
                        "{} is at or past the {soft} soft cap, so weighted round-robin is restricted to eligible providers below it, by headroom",
                        c.display()
                    )
                } else if !current_eligible {
                    format!(
                        "{} is not eligible for this launch (its login or capabilities do not match), so weighted round-robin over eligible providers that fit, by headroom",
                        c.display()
                    )
                } else if !current_fits {
                    let current_model = (c == pinned).then_some(model).flatten();
                    format!(
                        "{}, so weighted round-robin over eligible providers that fit, by headroom",
                        self.pinned_state_locked(&state, &cfg, c, current_model, cost.on(c, current_model), now)
                    )
                } else {
                    "weighted round-robin over eligible providers that fit, by headroom".to_owned()
                }
            }
        };
        let pinned_state = self.pinned_state_locked(&state, &cfg, pinned, model, cost.on(pinned, model), now);
        let detail = format!(
            "Balanced failover preferred {} ({why}); {}; {}; {pinned_state}.",
            to.display(),
            Self::figures_locked(&state, to),
            Self::figures_locked(&state, pinned),
        );
        (decision, Some(RerouteWhy { pinned_fits, pinned_below_soft, detail }))
    }

    /// What decides whether `provider` can take a launch: no reading, sign-in,
    /// a stale reading, or the limiting window against the hard cap with the
    /// in-flight share and the launch cost spelled out.
    fn pinned_state_locked(
        &self,
        state: &State,
        cfg: &BrokerConfig,
        provider: Provider,
        model: Option<&str>,
        cost: f32,
        now: DateTime<Utc>,
    ) -> String {
        let name = provider.display();
        let cap = cfg.hard_cap_for(provider);
        let cap_text = from_tenths(tenths(cap, false));
        let Some(entry) = state.providers.get(&provider) else {
            return format!("{name} has not been read yet");
        };
        if entry.needs_sign_in {
            return format!("{name} needs sign-in");
        }
        let Some(reading) = entry.reading.as_ref().filter(|r| !r.windows.is_empty()) else {
            return format!("{name} has no usable reading");
        };
        // An aged reading is called stale only when the staleness margin is
        // what stops the launch; one that still fits with it reads as fitting.
        let freshness = self.freshness_in(state, provider, &Source::Default, now);
        let stale = match freshness {
            Freshness::Fresh => false,
            Freshness::Expired => true,
            Freshness::Aged { .. } => !judge_reading(state, provider, &Source::Default, reading, model, cost, freshness)
                .is_some_and(|(_, aged)| {
                    let (fraction, scaled) = judged_figures(&aged, freshness, cap);
                    fits(fraction, scaled, cap)
                }),
        };
        let Some((_, limiting)) = evaluate_reading_for_model(state, provider, &Source::Default, reading, model, cost) else {
            return format!("{name} has an unreadable usage figure");
        };
        let label = source_label(reading, limiting.ordinal)
            .filter(|label| !label.is_empty())
            .unwrap_or_else(|| "usage".to_owned());
        // Round up when the verdict is "no" and down when it is "yes", so the
        // sum shown always agrees with it.
        let (fit_fraction, fit_cost) =
            admission_figures(limiting.used, limiting.pending, limiting.cost, cap);
        let fit = fits(fit_fraction, fit_cost, cap);
        let up = !fit;
        let (u, f, c) = (
            tenths(limiting.used, up),
            tenths(limiting.pending, up),
            tenths(limiting.cost, up),
        );
        // A refusal whose rounded total would only tie the cap (f32 noise, or
        // used + in flight already at the cap) shows the exact total and the
        // comparison instead, so the figure never contradicts the verdict.
        let (total, versus) = if !fit && u + f + c <= tenths(cap, true) {
            let exact = (f64::from(limiting.used) + f64::from(limiting.pending) + f64::from(limiting.cost)) * 100.0;
            // A window cannot be more than full, so the sum shows at most 100%.
            let digits = format!("{:.6}", exact.min(100.0));
            let digits = digits.trim_end_matches('0').trim_end_matches('.');
            let op = if exact > f64::from(cap) * 100.0 + 1e-9 { ">" } else { ">=" };
            (format!("{digits}%"), format!("{op} the {cap_text} hard cap"))
        } else {
            (from_tenths((u + f + c).min(1000)), format!("vs the {cap_text} hard cap"))
        };
        let mut figure = format!(
            "{label} {} + {} in flight + {} launch cost = {total} {versus}",
            from_tenths(u),
            from_tenths(f),
            from_tenths(c),
        );
        if let Freshness::Aged { margin } = freshness {
            let minutes = entry.reading_at.map_or(0, |at| (now - at).num_minutes());
            let margin = margin * limiting.scale;
            figure.push_str(&format!(
                "; read {minutes} min ago while rate-limited, so it must also fit a {} staleness margin",
                from_tenths(tenths(margin, stale))
            ));
        }
        if stale {
            format!("{name}'s reading is stale ({figure})")
        } else if fit {
            format!("{name} fits ({figure})")
        } else if limiting.used + limiting.pending < cap {
            format!("{name} fits only without the launch cost ({figure})")
        } else {
            format!("{name} is capped ({figure})")
        }
    }

    /// "Claude Code Session 12% / Week 74%": every window the last reading had.
    fn figures_locked(state: &State, provider: Provider) -> String {
        let windows = state
            .providers
            .get(&provider)
            .and_then(|e| e.reading.as_ref())
            .map(|r| {
                r.windows
                    .iter()
                    .map(|w| format!("{} {}", w.label, pct(w.used_fraction)).trim_start().to_owned())
                    .collect::<Vec<_>>()
                    .join(" / ")
            })
            .filter(|joined| !joined.is_empty());
        format!("{} {}", provider.display(), windows.unwrap_or_else(|| "no fresh reading".into()))
    }

    /// The provider balanced failover currently favours.
    #[cfg(test)]
    pub(crate) fn current_provider(&self) -> Option<Provider> {
        self.lock_state().current
    }

    /// Whether a source holds a fresh, account-bound reading with room for
    /// `cost`: the signal that held work on its provider may try again.
    #[cfg(test)]
    pub(crate) fn has_bound_headroom(
        &self,
        provider: Provider,
        source: &Source,
        cost: f32,
    ) -> bool {
        self.has_bound_headroom_for_model(provider, source, None, cost)
    }

    /// [`Self::has_bound_headroom`] scoped to `model` so a sibling-capped model
    /// group does not starve wakes for a group that now has room.
    pub(crate) fn has_bound_headroom_for_model(
        &self,
        provider: Provider,
        source: &Source,
        model: Option<&str>,
        cost: f32,
    ) -> bool {
        let state = self.lock_state();
        state.pool_of(provider, source).is_some()
            && matches!(
                self.decide_exact_in_for_model(
                    &state,
                    self.config(),
                    provider,
                    source,
                    model,
                    cost,
                    self.clock.now()
                ),
                Decision::Dispatch(_)
            )
    }

    fn dispatch_with_policy(
        &self,
        policy: Option<ProviderQuotaPolicy>,
        pinned: Provider,
        model: Option<&str>,
        cost: LaunchCost,
        eligible: &[Provider],
    ) -> (Decision, Option<u64>, BrokerConfig) {
        let mut state = self.lock_state();
        let now = self.clock.now();
        let config = self.config();
        let decision = self.decide_locked(
            &mut state,
            policy.unwrap_or(config.policy),
            pinned,
            model,
            cost,
            now,
            eligible,
        );
        let id = match decision {
            Decision::Dispatch(provider) => {
                let target_model = (provider == pinned).then_some(model).flatten();
                let scope = state
                    .providers
                    .get(&provider)
                    .and_then(|entry| entry.reading.as_ref())
                    .map(|reading| resolve_model_scope(reading, target_model).0)
                    .unwrap_or(ReservationScope::All);
                Some(Self::reserve_locked(
                    &mut state,
                    provider,
                    &Source::Default,
                    scope,
                    cost.on(provider, target_model),
                    now,
                ))
            }
            _ => None,
        };
        (decision, id, config)
    }

    #[allow(clippy::too_many_arguments)]
    fn decide_locked(
        &self,
        state: &mut State,
        policy: ProviderQuotaPolicy,
        pinned: Provider,
        model: Option<&str>,
        cost: LaunchCost,
        now: DateTime<Utc>,
        eligible: &[Provider],
    ) -> Decision {
        match policy {
            ProviderQuotaPolicy::PinnedFreeze => self.decide_exact(
                state,
                BrokerConfig {
                    policy,
                    ..self.config()
                },
                pinned,
                model,
                cost.on(pinned, model),
                now,
            ),
            ProviderQuotaPolicy::BalancedFailover => {
                self.decide_balanced(state, pinned, model, cost, now, eligible)
            }
        }
    }

    fn decide_exact(
        &self,
        state: &State,
        config: BrokerConfig,
        provider: Provider,
        model: Option<&str>,
        cost: f32,
        now: DateTime<Utc>,
    ) -> Decision {
        self.decide_exact_in_for_model(state, config, provider, &Source::Default, model, cost, now)
    }

    #[allow(clippy::too_many_arguments)]
    fn decide_exact_in_for_model(
        &self,
        state: &State,
        config: BrokerConfig,
        provider: Provider,
        source: &Source,
        model: Option<&str>,
        cost: f32,
        now: DateTime<Utc>,
    ) -> Decision {
        let cap = config.cap_for(config.policy, provider);
        match self.dispatchable_in_for_model(state, provider, source, model, cost, now) {
            Some((fraction, cost)) if fits(fraction, cost, cap) => Decision::Dispatch(provider),
            _ => Decision::Freeze {
                provider,
                fraction: state.effective_in_for_model(provider, source, model),
            },
        }
    }

    fn decide_balanced(
        &self,
        state: &mut State,
        pinned: Provider,
        model: Option<&str>,
        cost: LaunchCost,
        now: DateTime<Utc>,
        eligible: &[Provider],
    ) -> Decision {
        let cfg = self.config();
        let model_for = |p: Provider| (p == pinned).then_some(model).flatten();
        let mut headroom: Vec<(Provider, f32)> = eligible
            .iter()
            .copied()
            .filter_map(|p| {
                self.dispatchable_in_for_model(state, p, &Source::Default, model_for(p), cost.on(p, model_for(p)), now)
                    .map(|(f, c)| (p, f, c))
            })
            .filter(|(p, f, c)| fits(*f, *c, cfg.hard_cap_for(*p)))
            .map(|(p, f, _)| (p, cfg.hard_cap_for(p) - f))
            .collect();
        if headroom.is_empty() {
            let resume_at = eligible
                .iter()
                .copied()
                .filter_map(|p| self.room_again_at(state, p, model_for(p), cost.on(p, model_for(p)), now))
                .min();
            return Decision::PauseAll { resume_at };
        }
        // Sticky while the current provider is below the soft cap. Past it,
        // pick among providers still below the soft cap; when none is, the
        // provider with the most headroom under its hard cap.
        let current = state
            .current
            .filter(|c| headroom.iter().any(|(p, _)| p == c));
        // The soft cap reads the provider's effective usage (cost 0), as the
        // launch preview and wake header do, not the cost-selected window.
        let below_soft = |state: &State, p: Provider| {
            state
                .effective_in_for_model(p, &Source::Default, model_for(p))
                .is_some_and(|f| f < cfg.soft_cap)
        };
        if let Some(current) = current
            && below_soft(state, current)
        {
            return Decision::Dispatch(current);
        }
        if headroom.iter().any(|(p, _)| below_soft(state, *p)) {
            let keep: Vec<Provider> = headroom.iter().map(|(p, _)| *p).filter(|p| below_soft(state, *p)).collect();
            headroom.retain(|(p, _)| keep.contains(p));
        } else {
            // Every provider with room is at or past the soft cap: take the
            // one with the most headroom below its hard cap (ties keep the
            // current provider) instead of staying on a more saturated one.
            let chosen = headroom
                .iter()
                .max_by(|a, b| {
                    a.1.total_cmp(&b.1)
                        .then_with(|| (Some(a.0) == current).cmp(&(Some(b.0) == current)))
                        .then_with(|| b.0.cmp(&a.0))
                })
                .map(|(p, _)| *p)
                .expect("headroom is non-empty");
            state.current = Some(chosen);
            return Decision::Dispatch(chosen);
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
    /// next poll, as can unknown usage. `None` if
    /// waiting cannot help: it needs sign-in or the cost is above its cap.
    fn room_again_at(
        &self,
        state: &State,
        provider: Provider,
        model: Option<&str>,
        cost: f32,
        now: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        let cap = self.config().hard_cap_for(provider);
        let entry = state.providers.get(&provider);
        if entry.is_some_and(|p| p.needs_sign_in) || !fits(0.0, cost, cap) {
            return None;
        }
        let Some(entry) = entry else {
            return Some(now);
        };
        let interval = self.interval(provider);
        let next_poll = self.next_poll_at(entry, provider, now).max(now);
        if self
            .dispatchable_in_for_model(state, provider, &Source::Default, model, cost, now)
            .is_none()
        {
            return Some(next_poll);
        }
        let Some(reading) = entry.reading.as_ref() else {
            return Some(next_poll);
        };
        let (res_scope, window_indices) = resolve_model_scope(reading, model);
        let conservative = res_scope == ReservationScope::All;
        // An aged reading charges its staleness margin until the next poll can
        // replace it, as admission does.
        let margin = match self.freshness_in(state, provider, &Source::Default, now) {
            Freshness::Aged { margin } => margin,
            Freshness::Fresh | Freshness::Expired => 0.0,
        };

        // Each applicable source carries its window scope so we only count
        // reservations that apply to that window.
        let mut usage: Vec<(UsageWindowScope, f32, DateTime<Utc>, Option<&str>)> = Vec::new();
        for idx in window_indices {
            let w = &reading.windows[idx];
            let at = w.resets_at.filter(|at| *at > now).unwrap_or(next_poll);
            usage.push((w.scope.clone(), w.used_fraction, at, Some(w.label.as_str())));
            if let Some(credit) = w.credit_budget_fraction {
                usage.push((w.scope.clone(), credit, at, Some(w.label.as_str())));
            }
        }
        if let Some(credit) = reading.credit_budget_fraction {
            usage.push((UsageWindowScope::AccountWide, credit, next_poll, None));
        }
        let reserved: Vec<(&Reservation, DateTime<Utc>)> = state
            .reservations_for(provider)
            .map(|r| {
                // The first successful poll at that age, or the TTL if sooner.
                // One kept past its TTL by an aged reading lasts until a
                // reading replaces that one, at the next poll at the earliest.
                let aged_out = (r.taken_at + interval).max(next_poll);
                let expires = r.taken_at + self.reservation_ttl();
                (r, if expires <= now { next_poll } else { aged_out.min(expires) })
            })
            .collect();
        let mut times: Vec<DateTime<Utc>> = usage
            .iter()
            .map(|(_, _, at, _)| *at)
            .chain(reserved.iter().map(|(_, at)| *at))
            .collect();
        times.sort();
        times.dedup();
        times.into_iter().find(|t| {
            usage.iter().all(|(scope, f, at, label)| {
                let used = if at > t { *f } else { 0.0 };
                let scale = |r: &Reservation| match label {
                    Some(label) => window_cost(provider, r.fraction, label, scope),
                    None => r.fraction,
                };
                let inflight: f32 = reserved
                    .iter()
                    .filter(|(r, r_at)| {
                        r_at > t && (conservative || label.is_none() || r.applies_to_window(scope))
                    })
                    .map(|(r, _)| scale(r))
                    .sum();
                let cost = cost + if *t < next_poll { margin } else { 0.0 };
                let w_cost = label.map_or(cost, |label| window_cost(provider, cost, label, scope));
                fits(used + inflight, w_cost, cap)
            })
        })
    }

    /// One-line wake header, present only when a provider is above the soft cap.
    pub fn wake_header(&self) -> Option<String> {
        let state = self.lock_state();
        let parts: Vec<String> = Provider::ALL
            .into_iter()
            .filter_map(|p| {
                if state.providers.get(&p).is_some_and(|entry| entry.reading.is_some())
                    && self.is_stale(&state, p, self.clock.now()) { return None; }
                let f = state.effective(p)?;
                (f >= self.config().soft_cap).then(|| format!("{} {:.0}%", p.slug(), f.min(1.0) * 100.0))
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
        let now = self.clock.now();
        let providers = Provider::ALL
            .into_iter()
            .map(|p| {
                let entry = state.providers.get(&p);
                ProviderHeadroom {
                    harness: p.harness_id().into(),
                    windows: entry
                        .filter(|_| !self.is_stale(&state, p, now))
                        .and_then(|e| e.reading.as_ref())
                        .map(|r| r.windows.clone())
                        .unwrap_or_default(),
                    estimated: entry.and_then(|e| e.fallback_fraction),
                    needs_sign_in: entry.is_some_and(|e| e.needs_sign_in),
                    pending: state.polling.contains(&(p, Source::Default))
                        && entry
                            .is_none_or(|e| e.reading.is_none() && e.fallback_fraction.is_none())
                        && !entry.is_some_and(|e| e.needs_sign_in),
                }
            })
            .collect();
        QuotaHeadroom { providers }
    }

    /// Read-only `quota_status` payload, kept under 700 bytes.
    /// The last probe's outcome code and when it ran.
    pub fn probe_outcome(&self, provider: Provider) -> Option<(ProbeOutcome, DateTime<Utc>)> {
        let state = self.lock_state();
        let entry = state.providers.get(&provider)?;
        Some((entry.outcome?, entry.last_polled?))
    }

    pub fn status_payload(&self) -> Value {
        let now = self.clock.now();
        let state = self.lock_state();
        let config = self.config();
        let default_cap = effective_cap(config.policy, config.hard_cap, config.freeze_cap);
        let mut providers = serde_json::Map::new();
        for p in Provider::ALL {
            let entry = state.providers.get(&p);
            let used = entry.and_then(|e| match e.reading.as_ref() {
                Some(reading) if !reading.windows.is_empty() => {
                    evaluate_reading_for_model(&state, p, &Source::Default, reading, None, 0.0)
                        .map(|(_, limiting)| limiting.used)
                }
                _ => used_fraction(e),
            });
            let mut obj = serde_json::Map::new();
            obj.insert("used".into(), used.map_or(Value::Null, percent));
            // In-flight share of the limiting window, scaled to that window as
            // admission counts it (see [`window_cost`]): 19 Fable launches are
            // 1.5% of Claude's week, not 19 shares of a session summed raw.
            // The raw sum is left only when no window can be judged.
            let inflight = entry
                .and_then(|e| e.reading.as_ref())
                .and_then(|reading| {
                    evaluate_reading_for_model(&state, p, &Source::Default, reading, None, 0.0)
                })
                .map_or_else(|| state.inflight(p), |(_, limiting)| limiting.pending);
            obj.insert("inflight".into(), percent(inflight));
            if let Some(c) = entry
                .and_then(|e| e.reading.as_ref())
                .and_then(|r| r.credit_budget_fraction)
            {
                obj.insert("credit".into(), percent(c));
            }
            let cap = config.cap_for(config.policy, p);
            if config.provider_hard_caps[p as usize].is_some() {
                obj.insert("cap".into(), percent(cap));
            }
            if let Some(entry) = entry
                && let Some(reading) = entry.reading.as_ref()
                && let Some((_, limiting)) = evaluate_reading_for_model(&state, p, &Source::Default, reading, None, 0.0)
                && let Some(label) = source_label(reading, limiting.ordinal)
            {
                obj.insert("win".into(), json!(label.chars().take(16).collect::<String>()));
            }
            if used.is_some() && self.is_display_stale(&state, p, now) {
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
            "hard": percent(default_cap),
            "soft": percent(config.soft_cap),
            "current": state.current.map(Provider::slug),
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

    type BoundReading = Arc<Mutex<(ProbeReading, Option<ProbeAccount>)>>;

    struct BoundClaudeProbe(BoundReading);

    impl UsageProbe for BoundClaudeProbe {
        fn probe(&self, provider: Provider) -> Result<ProbeReading, ProbeError> {
            self.probe_bound(provider).map(|(reading, _)| reading)
        }

        fn probe_bound(
            &self,
            provider: Provider,
        ) -> Result<(ProbeReading, Option<ProbeAccount>), ProbeError> {
            if provider == Provider::ClaudeCode {
                Ok(self.0.lock().unwrap().clone())
            } else {
                Err(ProbeError::Unavailable("none".into()))
            }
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
    fn empty_and_expired_probe_responses_keep_reservations() {
        let (b, clock, readings, _) = rig(None);
        set(&readings, 0.5, 0.5, 0.5);
        b.set_orchestration_active(true);
        b.poll_due();
        let provider = Provider::Codex;
        b.reserve(provider, 0.25);
        let inflight = || b.status_payload()["providers"]["codex"]["inflight"].as_f64();
        let decide = || b.dispatch(ProviderQuotaPolicy::PinnedFreeze, provider, 0.0);

        put(&readings, provider, vec![], None);
        clock.advance(Duration::from_secs(90));
        b.poll_due();
        assert!(matches!(decide(), (Decision::Freeze { .. }, None)));
        assert_eq!(inflight(), Some(0.25));

        put(
            &readings,
            provider,
            vec![window(0.5, Some(clock.now()))],
            None,
        );
        clock.advance(Duration::from_secs(90));
        b.poll_due();
        assert!(matches!(decide(), (Decision::Freeze { .. }, None)));
        assert_eq!(inflight(), Some(0.25));

        set(&readings, 0.5, 0.5, 0.5);
        clock.advance(Duration::from_secs(90));
        b.poll_due();
        assert_eq!(inflight(), Some(0.0));
        assert!(matches!(
            decide(),
            (Decision::Dispatch(Provider::Codex), Some(_))
        ));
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
        assert!(matches!(pinned(), Decision::Freeze { .. }));
        assert_eq!(b.effective_fraction(Provider::Codex), Some(0.5));
        assert!(readings.lock().unwrap().is_empty(), "every probe failed");
    }

    #[test]
    fn estimate_only_waits_for_a_provider_probe_even_if_a_reservation_expires_first() {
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
        // The reservation expires at 600 s. The estimate still cannot
        // authorize a dispatch until the next Codex probe at 630 s.
        assert_eq!(resume_at(&b, 0.0), Some(t + chrono::Duration::seconds(630)));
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
        assert!(matches!(
            b.dispatch(ProviderQuotaPolicy::PinnedFreeze, Provider::Codex, 0.0),
            (Decision::Freeze { .. }, None)
        ));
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
    fn balanced_soft_cap_reads_effective_usage_not_the_cost_selected_window() {
        let (b, _clock, readings, _) = rig(None);
        b.set_orchestration_active(true);
        set(&readings, 0.1, 0.1, 0.5);
        // With a 0.02 launch cost the cost-selected window is Session (77.5% + 2%),
        // but the effective usage is Week at 78.5%, past the 78% soft cap.
        put(&readings, Provider::ClaudeCode, vec![
            ScopedUsageWindow { label: "Session".into(), used_fraction: 0.775, ..Default::default() },
            ScopedUsageWindow { label: "Week".into(), used_fraction: 0.785, ..Default::default() },
        ], None);
        b.poll_due();
        let now = b.clock.now();
        let mut state = b.lock_state();
        state.current = Some(Provider::ClaudeCode);
        let eligible = [Provider::ClaudeCode, Provider::Codex];
        assert_eq!(
            b.decide_balanced(&mut state, Provider::ClaudeCode, None, 0.02.into(), now, &eligible),
            Decision::Dispatch(Provider::Codex)
        );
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
    fn balanced_prefers_most_headroom_when_every_provider_with_room_is_past_soft_cap() {
        let (b, clock, readings, _) = rig(None);
        b.set_orchestration_active(true);
        repoll(&b, &clock, &readings, [0.1, 0.90, 0.90]);
        assert_eq!(balanced(&b), Decision::Dispatch(Provider::Antigravity));

        // When every eligible provider with room is at or past the soft cap,
        // prefer the one with more headroom below its hard cap.
        repoll(&b, &clock, &readings, [0.79, 0.84, 0.90]);
        for _ in 0..10 {
            assert_eq!(balanced(&b), Decision::Dispatch(Provider::Antigravity));
        }
        // Claude at 0.78 has more headroom (0.07) than Antigravity at 0.79 (0.06).
        repoll(&b, &clock, &readings, [0.79, 0.78, 0.90]);
        assert_eq!(balanced(&b), Decision::Dispatch(Provider::ClaudeCode));

        // Equal headroom breaks ties by keeping `current`, avoiding oscillation.
        repoll(&b, &clock, &readings, [0.80, 0.80, 0.90]);
        for _ in 0..10 {
            assert_eq!(balanced(&b), Decision::Dispatch(Provider::ClaudeCode));
        }

        // Once Antigravity has more headroom again, work moves back rather than
        // draining Claude toward its hard cap.
        repoll(&b, &clock, &readings, [0.79, 0.84, 0.90]);
        assert_eq!(balanced(&b), Decision::Dispatch(Provider::Antigravity));
    }

    #[test]
    fn balanced_routes_to_claude_over_antigravity_in_d13_incident() {
        let (b, clock, readings, _) = rig(None);
        b.set_orchestration_active(true);
        let acct_window = |label: &str, used: f32| ScopedUsageWindow {
            label: label.into(),
            used_fraction: used,
            resets_at: None,
            scope: UsageWindowScope::AccountWide,
            credit_budget_fraction: None,
            models: Vec::new(),
        };
        // Earlier launches left Antigravity as the current provider.
        put(&readings, Provider::Antigravity, vec![acct_window("Session", 0.50)], None);
        put(&readings, Provider::ClaudeCode, vec![acct_window("Session", 0.12), acct_window("Week", 0.78)], None);
        put(&readings, Provider::Codex, vec![acct_window("Session", 1.00)], None);
        b.poll_due();
        assert_eq!(
            b.preview_launch_explained(Provider::Codex, None, 0.02, &Provider::ALL).0,
            Decision::Dispatch(Provider::Antigravity)
        );

        // Observed incident: Codex 100%, Antigravity 80%, Claude Session 12% / Week 78%
        // plus two in-flight launches (0.04 raw, scaled to 0.0055 of Claude's week -> 78.55% effective).
        put(&readings, Provider::Antigravity, vec![acct_window("Session", 0.80)], None);
        put(&readings, Provider::ClaudeCode, vec![acct_window("Session", 0.12), acct_window("Week", 0.78)], None);
        put(&readings, Provider::Codex, vec![acct_window("Session", 1.00)], None);
        clock.advance(Duration::from_secs(180));
        b.poll_due();
        b.reserve(Provider::ClaudeCode, 0.02);
        b.reserve(Provider::ClaudeCode, 0.02);

        // Claude (headroom 0.0645) beats Antigravity (headroom 0.050) for both Codex
        // and Antigravity launches, with accurate reroute reasons.
        assert_eq!(
            b.preview_launch_explained(Provider::Codex, None, 0.02, &Provider::ALL).0,
            Decision::Dispatch(Provider::ClaudeCode)
        );
        assert_eq!(
            b.preview_launch_explained(Provider::Antigravity, None, 0.02, &Provider::ALL).0,
            Decision::Dispatch(Provider::ClaudeCode)
        );

        // If Claude rises past Antigravity (81% vs 80%), Antigravity takes over so
        // Claude's weekly cap is not unnecessarily drained.
        put(&readings, Provider::ClaudeCode, vec![acct_window("Session", 0.12), acct_window("Week", 0.81)], None);
        clock.advance(Duration::from_secs(180));
        b.poll_due();
        assert_eq!(
            b.preview_launch_explained(Provider::Codex, None, 0.02, &Provider::ALL).0,
            Decision::Dispatch(Provider::Antigravity)
        );

        // The 85% hard cap stays absolute for every provider.
        put(&readings, Provider::Antigravity, vec![acct_window("Session", 0.84)], None);
        put(&readings, Provider::ClaudeCode, vec![acct_window("Session", 0.12), acct_window("Week", 0.849)], None);
        clock.advance(Duration::from_secs(180));
        b.poll_due();
        assert!(matches!(
            b.preview_launch_explained(Provider::Codex, None, 0.02, &Provider::ALL).0,
            Decision::PauseAll { .. }
        ));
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
    fn pinned_freezes_at_the_hard_cap_and_can_use_a_lower_freeze_cap() {
        let (b, clock, readings, _) = rig(None);
        set(&readings, 0.0, 0.87, 0.0);
        b.set_orchestration_active(true);
        b.poll_due();
        let policy = ProviderQuotaPolicy::PinnedFreeze;
        b.set_config(BrokerConfig {
            policy,
            ..Default::default()
        })
        .unwrap();
        let pinned = || b.dispatch_configured(Provider::ClaudeCode, 0.0, &Provider::ALL);
        assert!(matches!(pinned(), (Decision::Freeze { .. }, None, _)));
        assert_eq!(b.status_payload()["hard"].as_f64(), Some(0.85));

        b.set_config(BrokerConfig {
            policy,
            freeze_cap: 0.80,
            ..Default::default()
        })
        .unwrap();
        clock.advance(b.config().agy_poll_interval);
        set(&readings, 0.90, 0.81, 0.90);
        assert_eq!(b.poll_due(), Provider::ALL);
        assert!(matches!(pinned(), (Decision::Freeze { .. }, None, _)));
        assert_eq!(b.status_payload()["hard"].as_f64(), Some(0.80));
        assert_eq!(balanced(&b), Decision::Dispatch(Provider::ClaudeCode));
    }

    #[test]
    fn an_exact_route_holds_in_balanced_mode_even_when_another_provider_has_room() {
        let (b, clock, readings, _) = rig(None);
        set(&readings, 0.90, 0.85, 0.20);
        b.set_orchestration_active(true);
        b.poll_due();

        let submit = || b.dispatch_exact_configured(Provider::ClaudeCode, 0.02);
        let (decision, reservation, config) = submit();
        assert_eq!(config.policy, ProviderQuotaPolicy::BalancedFailover);
        assert_eq!(config.cap_for(config.policy, Provider::ClaudeCode), 0.85);
        assert!(matches!(
            decision,
            Decision::Freeze {
                provider: Provider::ClaudeCode,
                ..
            }
        ));
        assert!(reservation.is_none());
        assert_eq!(balanced(&b), Decision::Dispatch(Provider::Codex));

        set(&readings, 0.90, 0.82, 0.20);
        clock.advance(b.config().poll_interval);
        b.poll_due();
        let (decision, reservation, _) = submit();
        assert_eq!(decision, Decision::Dispatch(Provider::ClaudeCode));
        assert!(reservation.is_some());
        assert!(matches!(submit(), (Decision::Freeze { .. }, None, _)));
    }

    #[test]
    fn balanced_launch_never_reserves_an_ineligible_fallback() {
        let (broker, _, readings, _) = rig(None);
        let requested = Provider::ClaudeCode;
        set(&readings, 0.01, 0.93, 0.45);
        broker.set_orchestration_active(true);
        broker.poll_due();

        let (held, reservation, _) = broker.dispatch_configured(requested, 0.02, &[requested]);
        assert!(matches!(held, Decision::PauseAll { .. }));
        assert!(reservation.is_none());

        let (admitted, reservation, _) =
            broker.dispatch_configured(requested, 0.02, &[requested, Provider::Codex]);
        assert_eq!(admitted, Decision::Dispatch(Provider::Codex));
        assert!(reservation.is_some());
        assert_eq!(broker.effective_fraction(Provider::Antigravity), Some(0.01));
    }

    #[test]
    fn an_unchecked_reservation_counts_on_the_run_account_pool() {
        let clock = Arc::new(MockClock::new(Utc::now()));
        let now = clock.now();
        let login = ProbeAccount::new([1; 32], [2; 32]);
        let other = ProbeAccount::new([4; 32], [5; 32]);
        let reading = ProbeReading {
            windows: vec![window(0.5, Some(now + chrono::TimeDelta::hours(2)))],
            credit_budget_fraction: None,
        };
        let broker = QuotaBroker::new(
            BrokerConfig::default(),
            Box::new(SharedClock(clock.clone())),
            Box::new(BoundClaudeProbe(Arc::new(Mutex::new((reading, Some(login)))))),
            Box::new(FakeFallback(None)),
        )
        .unwrap();
        broker.set_orchestration_active(true);
        broker.poll_due();
        let provider = Provider::ClaudeCode;
        let before = broker.effective_fraction(provider).unwrap();
        // A steer into a run admitted on another account leaves Default alone.
        broker.reserve_unchecked(provider, &Source::Default, Some(other), None, 0.05);
        assert_eq!(broker.effective_fraction(provider), Some(before));
        broker.reserve_unchecked(provider, &Source::Default, Some(login), None, 0.05);
        assert!(broker.effective_fraction(provider).unwrap() > before);
    }

    #[test]
    fn account_bound_admission_requires_current_login_and_counts_only_its_pool() {
        let clock = Arc::new(MockClock::new(Utc::now()));
        let now = clock.now();
        let sample = |reset_seconds| ProbeReading {
            windows: vec![window(
                0.82,
                Some(now + chrono::TimeDelta::seconds(reset_seconds)),
            )],
            credit_budget_fraction: None,
        };
        let first_login = ProbeAccount::new([1; 32], [2; 32]);
        let rotated_login = ProbeAccount::new([1; 32], [3; 32]);
        let other_pool = ProbeAccount::new([4; 32], [5; 32]);
        let samples = Arc::new(Mutex::new((sample(30), Some(first_login))));
        let broker = QuotaBroker::new(
            BrokerConfig::default(),
            Box::new(SharedClock(clock.clone())),
            Box::new(BoundClaudeProbe(samples.clone())),
            Box::new(FakeFallback(None)),
        )
        .unwrap();
        let check = |account| broker.dispatch_on_account(Provider::ClaudeCode, account, 0.02);
        let admit = |account| check(account).reservation;
        broker.set_orchestration_active(true);
        assert_eq!(
            check(Some(first_login)).verdict,
            AdmissionVerdict::ReadingMissing
        );
        broker.poll_due();
        assert_eq!(check(None).verdict, AdmissionVerdict::AccountUnverified);
        let mismatch = check(Some(rotated_login));
        assert_eq!(mismatch.verdict, AdmissionVerdict::AccountMismatch);
        assert!(mismatch.usage_fraction.is_none());
        let admitted = check(Some(first_login));
        assert_eq!(admitted.verdict, AdmissionVerdict::Reserved);
        assert_eq!(admitted.usage_fraction, Some(0.82));
        assert_eq!(admitted.polled_at, Some(now));
        assert_eq!(admitted.limiting_source, Some(0));
        assert_eq!(admitted.cap, 0.85);
        let first = admitted.reservation.unwrap();

        clock.advance(Duration::from_secs(30));
        let stale = check(Some(first_login));
        assert_eq!(stale.verdict, AdmissionVerdict::ReadingStale);
        assert_eq!(stale.limiting_reset_at, Some(clock.now()));
        assert!(stale.reservation.is_none());
        *samples.lock().unwrap() = (sample(45), Some(rotated_login));
        broker.poll_due();
        assert!(admit(Some(first_login)).is_none());
        let capped = check(Some(rotated_login));
        assert_eq!(capped.verdict, AdmissionVerdict::Capped);
        assert_eq!(capped.pending_fraction, Some(0.02));
        assert!(capped.reservation.is_none());

        clock.advance(Duration::from_secs(15));
        *samples.lock().unwrap() = (sample(75), Some(other_pool));
        broker.poll_due();
        assert!(admit(Some(other_pool)).is_some());
        assert!(admit(Some(rotated_login)).is_none());

        // 75s after `first`: a fresh reading has settled it, so it no longer
        // counts a second time and one more launch fits under the cap.
        clock.advance(Duration::from_secs(30));
        *samples.lock().unwrap() = (sample(90), Some(rotated_login));
        broker.poll_due();
        let settled = admit(Some(rotated_login)).unwrap();
        assert!(admit(Some(rotated_login)).is_none());
        broker.release(first);
        assert!(admit(Some(rotated_login)).is_none());
        broker.release(settled);
        assert!(admit(Some(rotated_login)).is_some());
    }

    #[test]
    fn automatic_transfer_waits_for_all_short_resets_and_a_fresh_reading() {
        let (b, clock, readings, _) = rig(None);
        let source = Provider::ClaudeCode;
        let short_wait = chrono::TimeDelta::seconds(60);
        let now = clock.now();
        let session_reset = now + chrono::TimeDelta::seconds(15);
        let week_reset = now + chrono::TimeDelta::seconds(30);
        let decision = || b.automatic_transfer_quota(source, short_wait);
        assert_eq!(decision(), AutomaticTransferQuota::WaitForReading);

        put(
            &readings,
            source,
            vec![
                window(0.91, Some(session_reset)),
                window(0.87, Some(week_reset)),
            ],
            None,
        );
        b.set_orchestration_active(true);
        b.poll_due();
        assert_eq!(
            decision(),
            AutomaticTransferQuota::WaitForReset {
                reset_at: week_reset
            }
        );

        clock.advance(Duration::from_secs(30));
        assert_eq!(decision(), AutomaticTransferQuota::WaitForReading);
        assert!(b.dispatch_exact_configured(source, 0.02).1.is_none());
        put(
            &readings,
            source,
            vec![
                window(0.20, Some(now + chrono::TimeDelta::hours(5))),
                window(0.11, Some(now + chrono::TimeDelta::days(7))),
            ],
            None,
        );
        b.poll_due();
        assert_eq!(decision(), AutomaticTransferQuota::KeepOwner);
        assert!(b.dispatch_exact_configured(source, 0.02).1.is_some());
    }

    fn labelled(label: &str, used: f32, resets_at: Option<DateTime<Utc>>) -> ScopedUsageWindow {
        ScopedUsageWindow {
            label: label.into(),
            ..window(used, resets_at)
        }
    }

    #[test]
    fn weekly_window_is_not_held_by_a_burst_of_in_flight_claims() {
        let (b, clock, readings, _) = rig(None);
        let source = Provider::ClaudeCode;
        let now = clock.now();
        put(
            &readings,
            source,
            vec![
                labelled("Session", 0.30, Some(now + chrono::TimeDelta::hours(4))),
                labelled("Week", 0.76, Some(now + chrono::TimeDelta::days(3))),
            ],
            None,
        );
        b.set_orchestration_active(true);
        b.poll_due();
        // Four claims inside one poll window, then a fifth: each 0.02 of a
        // session is 0.02 * 730 / 5320 of Claude's week, and 0.76 plus five
        // of them fits under 0.85. A flat 0.02 each made it 0.86.
        for _ in 0..4 {
            assert!(b.dispatch_exact_configured(source, 0.02).1.is_some());
        }
        let fifth = b.dispatch_exact_configured(source, 0.02);
        assert!(fifth.1.is_some(), "{fifth:?}");
    }

    #[test]
    fn session_window_still_trips_at_its_cap_with_the_full_cost() {
        let (b, clock, readings, _) = rig(None);
        let source = Provider::ClaudeCode;
        let now = clock.now();
        put(
            &readings,
            source,
            vec![
                labelled("Session", 0.76, Some(now + chrono::TimeDelta::hours(4))),
                labelled("Week", 0.10, Some(now + chrono::TimeDelta::days(3))),
            ],
            None,
        );
        b.set_orchestration_active(true);
        b.poll_due();
        for _ in 0..4 {
            assert!(b.dispatch_exact_configured(source, 0.02).1.is_some());
        }
        // 0.76 + 4 * 0.02 + 0.02 = 0.86 > 0.85.
        assert!(b.dispatch_exact_configured(source, 0.02).1.is_none());
    }

    #[test]
    fn window_of_unknown_length_keeps_the_flat_cost() {
        let (b, clock, readings, _) = rig(None);
        let source = Provider::ClaudeCode;
        let now = clock.now();
        put(
            &readings,
            source,
            vec![window(0.76, Some(now + chrono::TimeDelta::days(3)))],
            None,
        );
        b.set_orchestration_active(true);
        b.poll_due();
        for _ in 0..4 {
            assert!(b.dispatch_exact_configured(source, 0.02).1.is_some());
        }
        assert!(b.dispatch_exact_configured(source, 0.02).1.is_none());
    }

    #[test]
    fn automatic_transfer_does_not_move_pinned_or_reservation_only_work() {
        let (b, clock, readings, _) = rig(None);
        let source = Provider::ClaudeCode;
        let now = clock.now();
        let short_wait = chrono::TimeDelta::seconds(60);
        let decision = || b.automatic_transfer_quota(source, short_wait);
        put(
            &readings,
            source,
            vec![
                window(0.93, Some(now + chrono::TimeDelta::seconds(15))),
                window(0.89, Some(now + chrono::TimeDelta::days(1))),
            ],
            None,
        );
        b.set_orchestration_active(true);
        b.poll_due();
        assert_eq!(decision(), AutomaticTransferQuota::ConsiderDestination);
        b.set_config(BrokerConfig {
            policy: ProviderQuotaPolicy::PinnedFreeze,
            ..b.config()
        })
        .unwrap();
        assert_eq!(decision(), AutomaticTransferQuota::KeepOwner);

        b.set_config(BrokerConfig::default()).unwrap();
        clock.advance(Duration::from_secs(90));
        put(
            &readings,
            source,
            vec![window(0.82, Some(now + chrono::TimeDelta::days(1)))],
            None,
        );
        b.poll_due();
        let reserve = b.reserve(source, 0.04);
        assert!(b.dispatch_exact_configured(source, 0.02).1.is_none());
        assert_eq!(decision(), AutomaticTransferQuota::KeepOwner);
        b.release(reserve);
    }

    #[test]
    fn quota_admission_requires_a_fresh_post_reset_sample() {
        let (b, clock, readings, _) = rig(None);
        let reset = clock.now() + chrono::Duration::seconds(15);
        let week_reset = reset + chrono::Duration::days(5);
        let put_claude = |windows| put(&readings, Provider::ClaudeCode, windows, None);
        put_claude(vec![
            window(0.80, Some(reset)),
            window(0.12, Some(week_reset)),
        ]);
        b.set_orchestration_active(true);
        b.poll_due();
        let submit = || {
            b.dispatch(
                ProviderQuotaPolicy::PinnedFreeze,
                Provider::ClaudeCode,
                0.02,
            )
        };
        let (_, reservation) = submit();
        b.release(reservation.unwrap());

        clock.advance(Duration::from_secs(15));
        assert!(matches!(submit(), (Decision::Freeze { .. }, None)));
        let next_reset = reset + chrono::Duration::hours(5);
        put_claude(vec![
            window(0.02, Some(next_reset)),
            window(0.85, Some(week_reset)),
        ]);
        assert_eq!(
            b.poll_due(),
            vec![Provider::ClaudeCode],
            "one probe at reset"
        );
        assert!(matches!(submit(), (Decision::Freeze { .. }, None)));
        assert!(b.poll_due().is_empty());

        clock.advance(Duration::from_secs(90));
        put_claude(vec![
            window(0.02, Some(next_reset)),
            window(0.12, Some(week_reset)),
        ]);
        b.poll_due();
        assert!(matches!(
            submit(),
            (Decision::Dispatch(Provider::ClaudeCode), Some(_))
        ));
    }

    #[test]
    fn quota_admission_never_reserves_against_an_estimate() {
        let (b, clock, readings, _) = rig(Some(0.10));
        set(&readings, 0.90, 0.80, 0.90);
        b.set_orchestration_active(true);
        b.poll_due();
        readings.lock().unwrap().remove(&Provider::ClaudeCode);
        clock.advance(Duration::from_secs(90));
        b.poll_due();
        for policy in [
            ProviderQuotaPolicy::PinnedFreeze,
            ProviderQuotaPolicy::BalancedFailover,
        ] {
            let (verdict, reservation) = b.dispatch(policy, Provider::ClaudeCode, 0.02);
            assert!(!matches!(verdict, Decision::Dispatch(_)));
            assert!(reservation.is_none());
        }
        assert_eq!(b.effective_fraction(Provider::ClaudeCode), Some(0.10));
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
        assert!(capped(0.90).validate().is_ok());
    }

    #[test]
    fn config_requires_soft_below_hard_and_freeze() {
        assert!(BrokerConfig::default().validate().is_ok());
        for (soft_cap, hard_cap, freeze_cap) in [
            (0.85, 0.85, 0.90),
            (0.86, 0.85, 0.90),
            (0.78, 0.85, 0.78),
            (0.78, 1.01, 0.90),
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
    fn pinned_dispatch_counts_cost_against_the_hard_cap() {
        let (b, _c, readings, _) = rig(None);
        set(&readings, 0.0, 0.82, 0.0);
        b.set_orchestration_active(true);
        b.poll_due();
        let start = std::sync::Barrier::new(2);
        let submit = || {
            start.wait();
            b.dispatch(
                ProviderQuotaPolicy::PinnedFreeze,
                Provider::ClaudeCode,
                0.02,
            )
        };
        let reservations = std::thread::scope(|scope| {
            let first = scope.spawn(submit);
            let second = scope.spawn(submit);
            [first.join().unwrap(), second.join().unwrap()]
        });
        let admitted = reservations.iter().filter(|(_, id)| id.is_some()).count();
        assert_eq!(admitted, 1, "{reservations:?}");
        assert!(reservations.contains(&(Decision::Dispatch(Provider::ClaudeCode), Some(1))));
        let used = b.effective_fraction(Provider::ClaudeCode).unwrap();
        assert!((used - 0.84).abs() < 1e-6, "{used}");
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
        assert!(payload.len() < 700, "{} bytes", payload.len());
    }

    /// A multi-window reading with no model: the limiting window, not the
    /// first one, decides, and the explanation names it with the launch cost.
    #[test]
    fn a_model_less_launch_names_the_limiting_window_and_the_launch_cost() {
        let (b, _clock, readings) = rig_with(BrokerConfig::default());
        let named = |label: &str, used| ScopedUsageWindow {
            label: label.into(),
            used_fraction: used,
            ..Default::default()
        };
        put(&readings, Provider::ClaudeCode, vec![named("Session", 0.2), named("Week", 0.849)], None);
        put(&readings, Provider::Codex, vec![named("Session", 0.1)], None);
        put(&readings, Provider::Antigravity, vec![named("5h", 0.95)], None);
        b.set_orchestration_active(true);
        b.poll_due();
        let (decision, why) = b.preview_launch_explained(Provider::ClaudeCode, None, 0.02, &Provider::ALL);
        assert_eq!(decision, Decision::Dispatch(Provider::Codex));
        let why = why.unwrap();
        // 84.9% fits an 85% cap, but not with the launch cost as a share of
        // Claude's week (0.02 * 730 / 5320, shown rounded up) on top.
        assert!(!why.pinned_fits, "{why:?}");
        for part in [
            "Week 84.9% + 0% in flight + 0.3% launch cost = 85.2% vs the 85% hard cap",
            "fits only without the launch cost",
            "no current provider yet",
            "Claude Code Session 20% / Week 85%",
        ] {
            assert!(why.detail.contains(part), "{part}: {}", why.detail);
        }
        // Free of the cost it fits.
        let (_, why) = b.preview_launch_explained(Provider::ClaudeCode, None, 0.0, &Provider::ALL);
        if let Some(why) = why {
            assert!(why.pinned_fits, "{why:?}");
        }
    }

    #[test]
    fn a_stale_reading_is_called_stale_not_capped() {
        let (b, clock, readings) = rig_with(BrokerConfig::default());
        put(&readings, Provider::ClaudeCode, vec![window(0.3, None)], None);
        put(&readings, Provider::Codex, vec![window(0.1, None)], None);
        b.set_orchestration_active(true);
        b.poll_due();
        // Claude keeps its reading but it ages past the stale limit; Codex is
        // read again so it stays fresh.
        clock.advance(Duration::from_secs(3600));
        {
            let mut state = b.state.lock().unwrap();
            let codex = state.providers.get_mut(&Provider::Codex).unwrap();
            codex.last_polled = Some(clock.now());
            codex.reading_at = Some(clock.now());
        }
        assert!(b.state.lock().unwrap().providers[&Provider::ClaudeCode].reading.is_some());
        let (decision, why) = b.preview_launch_explained(Provider::ClaudeCode, None, 0.02, &Provider::ALL);
        assert_eq!(decision, Decision::Dispatch(Provider::Codex));
        let why = why.unwrap();
        assert!(!why.pinned_fits);
        assert!(why.detail.contains("Claude Code's reading is stale"), "{}", why.detail);
        assert!(!why.detail.contains("is capped"), "{}", why.detail);
    }

    /// The current provider is healthy but left out of this launch's
    /// eligibility (for example a login that doesn't match): the note says
    /// that, not that it is past the soft cap.
    #[test]
    fn a_healthy_current_provider_outside_eligibility_is_not_called_past_the_soft_cap() {
        let (b, _clock, readings) = rig_with(BrokerConfig::default());
        for (p, used) in [(Provider::ClaudeCode, 0.9), (Provider::Codex, 0.1), (Provider::Antigravity, 0.2)] {
            put(&readings, p, vec![window(used, None)], None);
        }
        b.set_orchestration_active(true);
        b.poll_due();
        let _ = b.preview_launch_explained(Provider::Codex, None, 0.02, &Provider::ALL);
        assert_eq!(b.current_provider(), Some(Provider::Codex));
        let eligible = [Provider::ClaudeCode, Provider::Antigravity];
        let (decision, why) = b.preview_launch_explained(Provider::ClaudeCode, None, 0.02, &eligible);
        assert_eq!(decision, Decision::Dispatch(Provider::Antigravity));
        let why = why.unwrap();
        assert!(why.detail.contains("Codex is not eligible for this launch"), "{}", why.detail);
        assert!(!why.detail.contains("soft cap, so"), "{}", why.detail);
    }

    /// An eligible current provider past the soft cap, with a below-soft
    /// option: rotation is restricted to the below-soft providers.
    #[test]
    fn leaving_a_current_provider_past_the_soft_cap_restricts_the_rotation() {
        let (b, clock, readings) = rig_with(BrokerConfig::default());
        for (p, used) in [(Provider::ClaudeCode, 0.5), (Provider::Codex, 0.05), (Provider::Antigravity, 0.1)] {
            put(&readings, p, vec![window(used, None)], None);
        }
        b.set_orchestration_active(true);
        b.poll_due();
        let _ = b.preview_launch_explained(Provider::Codex, None, 0.02, &Provider::ALL);
        assert_eq!(b.current_provider(), Some(Provider::Codex));
        put(&readings, Provider::Codex, vec![window(0.8, None)], None);
        clock.advance(Duration::from_secs(181));
        b.poll_due();
        let (decision, why) = b.preview_launch_explained(Provider::ClaudeCode, None, 0.02, &Provider::ALL);
        assert_ne!(decision, Decision::Dispatch(Provider::Codex));
        let why = why.unwrap_or_else(|| panic!("{decision:?} should have moved"));
        assert!(
            why.detail.contains("Codex is at or past the 78% soft cap, so weighted round-robin is restricted to eligible providers below it"),
            "{}",
            why.detail
        );
    }

    /// Whole-percent rounding must not make a refusal look like it fits:
    /// 83.2% + 2% is over 85%, and the note shows it that way.
    #[test]
    fn a_refusal_shows_figures_rounded_the_way_the_verdict_leans() {
        let (b, _clock, readings) = rig_with(BrokerConfig::default());
        put(&readings, Provider::ClaudeCode, vec![window(0.832, None)], None);
        put(&readings, Provider::Codex, vec![window(0.1, None)], None);
        b.set_orchestration_active(true);
        b.poll_due();
        let (_, why) = b.preview_launch_explained(Provider::ClaudeCode, None, 0.02, &Provider::ALL);
        let why = why.unwrap();
        assert!(!why.pinned_fits);
        assert!(why.detail.contains("83.2% + 0% in flight + 2% launch cost = 85.2% vs the 85% hard cap"), "{}", why.detail);
        // A fit rounds down, so its sum never shows above the cap; a "no"
        // rounds up. f32 noise does not nudge 0.84 to 84.1%.
        assert_eq!(from_tenths(tenths(0.8296, false)), "82.9%");
        assert_eq!(from_tenths(tenths(0.8296, true)), "83%");
        assert_eq!(from_tenths(tenths(0.84, true)), "84%");
        assert_eq!(from_tenths(tenths(-0.0, true)), "0%");
    }

    /// f32 usage just over the edge: 0.8300001 + 0.02 > 0.85 refuses, and the
    /// note must show the strict comparison, not "85% vs 85%".
    #[test]
    fn a_cap_edge_refusal_shows_the_inequality() {
        let (b, _clock, readings) = rig_with(BrokerConfig::default());
        put(&readings, Provider::ClaudeCode, vec![window(0.8300001, None)], None);
        put(&readings, Provider::Codex, vec![window(0.1, None)], None);
        b.set_orchestration_active(true);
        b.poll_due();
        assert!(!fits(0.8300001_f32, 0.02, 0.85));
        let (_, why) = b.preview_launch_explained(Provider::ClaudeCode, None, 0.02, &Provider::ALL);
        let why = why.unwrap();
        assert!(!why.pinned_fits);
        assert!(why.detail.contains("= 85.0000"), "{}", why.detail);
        assert!(why.detail.contains("> the 85% hard cap"), "{}", why.detail);
        assert!(!why.detail.contains("= 85% vs"), "{}", why.detail);
    }

    /// A current provider that left the rotation says why: capped, not "no
    /// reading or capped".
    #[test]
    fn a_capped_current_provider_is_called_capped() {
        let (b, _clock, readings) = rig_with(BrokerConfig::default());
        for (p, used) in [(Provider::ClaudeCode, 0.7), (Provider::Codex, 0.01), (Provider::Antigravity, 0.05)] {
            put(&readings, p, vec![window(used, None)], None);
        }
        b.set_orchestration_active(true);
        b.poll_due();
        let _ = b.preview_launch_explained(Provider::Codex, None, 0.02, &Provider::ALL);
        b.reserve(Provider::Codex, 0.9);
        let (_, why) = b.preview_launch_explained(Provider::ClaudeCode, None, 0.02, &Provider::ALL);
        let why = why.expect("moved");
        assert!(why.detail.contains("Codex is capped"), "{}", why.detail);
        assert!(!why.detail.contains("no fresh reading or"), "{}", why.detail);
    }

    /// The preview takes no reservation, so a reviewer told to stay can find
    /// the harness filled by the time its turn is admitted: that holds the
    /// turn on its route rather than starting it past the cap.
    #[test]
    fn a_reviewer_told_to_stay_is_still_checked_at_admission() {
        let (b, _clock, readings) = rig_with(BrokerConfig::default());
        for (p, used) in [(Provider::ClaudeCode, 0.3), (Provider::Codex, 0.1), (Provider::Antigravity, 0.5)] {
            put(&readings, p, vec![window(used, None)], None);
        }
        b.set_orchestration_active(true);
        b.poll_due();
        // Codex becomes current; a Claude-pinned preview moves but Claude fits.
        let _ = b.preview_launch_explained(Provider::Codex, None, 0.02, &Provider::ALL);
        let (_, why) = b.preview_launch_explained(Provider::ClaudeCode, None, 0.02, &Provider::ALL);
        let why = why.expect("moved");
        // Claude at 30% fits and is under the 78% soft cap: only balancing moved it.
        assert!(why.pinned_fits && why.pinned_below_soft, "{why:?}");
        // Other launches fill Claude before the reviewer's turn is admitted.
        b.reserve(Provider::ClaudeCode, 0.6);
        // Real admission of the reviewer on its own harness: held, no reservation.
        let (admitted, reservation, _) = b.dispatch_exact_configured(Provider::ClaudeCode, 0.02);
        assert!(matches!(admitted, Decision::Freeze { provider: Provider::ClaudeCode, .. }), "{admitted:?}");
        assert_eq!(reservation, None);
        // A later preview says so with the in-flight figure.
        let (_, why) = b.preview_launch_explained(Provider::ClaudeCode, None, 0.02, &Provider::ALL);
        let why = why.expect("still moved");
        assert!(!why.pinned_fits && why.detail.contains("is capped"), "{why:?}");
        assert!(why.detail.contains("60% in flight"), "{}", why.detail);
    }

    #[test]
    fn fresh_broker_after_restart_fails_closed_until_polled_and_missing_pinned_never_stays_put() {
        let (b, _clock, readings) = rig_with(BrokerConfig::default());
        b.set_orchestration_active(true);
        // Before any probe runs (post-restart state), preview never invents a reroute
        // and send-time admission fails closed without reserving.
        assert_eq!(b.current_provider(), None);
        let (decision, why) = b.preview_launch_explained(Provider::ClaudeCode, None, 0.02, &Provider::ALL);
        assert!(matches!(decision, Decision::Freeze { .. } | Decision::PauseAll { .. }), "{decision:?}");
        assert!(why.is_none());
        let (admitted, reservation, _) = b.dispatch_exact_configured(Provider::ClaudeCode, 0.02);
        assert!(matches!(admitted, Decision::Freeze { .. } | Decision::PauseAll { .. }), "{admitted:?}");
        assert_eq!(reservation, None);

        // Once Codex has a fresh reading while Claude still has no reading, failover
        // routes to Codex, marks `pinned_fits = false` (so a Claude reviewer holds),
        // and names the missing reading rather than calling Claude capped.
        put(&readings, Provider::Codex, vec![window(0.2, None)], None);
        b.poll_due();
        let (decision, why) = b.preview_launch_explained(Provider::ClaudeCode, None, 0.02, &Provider::ALL);
        assert_eq!(decision, Decision::Dispatch(Provider::Codex));
        let why = why.expect("moved off missing Claude");
        assert!(!why.pinned_fits, "{why:?}");
        assert!(why.detail.contains("Claude Code has no usable reading"), "{}", why.detail);
        assert!(!why.detail.contains("is capped"), "{}", why.detail);
    }

    #[test]
    fn needs_sign_in_pinned_provider_sets_pinned_fits_false_and_names_sign_in() {
        let (b, _clock, readings) = rig_with(BrokerConfig::default());
        readings.lock().unwrap().insert(Provider::ClaudeCode, Err(ProbeError::NeedsSignIn));
        put(&readings, Provider::Codex, vec![window(0.2, None)], None);
        b.set_orchestration_active(true);
        b.poll_due();
        let (decision, why) = b.preview_launch_explained(Provider::ClaudeCode, None, 0.02, &Provider::ALL);
        assert_eq!(decision, Decision::Dispatch(Provider::Codex));
        let why = why.expect("moved off signed-out Claude");
        assert!(!why.pinned_fits, "{why:?}");
        assert!(why.detail.contains("Claude Code needs sign-in"), "{}", why.detail);
        assert!(!why.detail.contains("is capped"), "{}", why.detail);
    }

    #[test]
    fn competing_cancellation_and_duplicate_release_preserve_other_reservations_and_unblock_waiting_launch() {
        let (b, _clock, readings) = rig_with(BrokerConfig::default());
        put(&readings, Provider::ClaudeCode, vec![window(0.80, None)], None);
        put(&readings, Provider::Codex, vec![window(0.10, None)], None);
        b.set_orchestration_active(true);
        b.poll_due();
        // Make Codex current so Claude-pinned previews explain why Claude does/doesn't fit.
        let _ = b.preview_launch_explained(Provider::Codex, None, 0.02, &Provider::ALL);

        // Two competing reservations on Claude: A takes 0.02 (0.82), B takes 0.02 (0.84).
        let (d_a, res_a, _) = b.dispatch_exact_configured(Provider::ClaudeCode, 0.02);
        assert_eq!(d_a, Decision::Dispatch(Provider::ClaudeCode));
        let res_a = res_a.expect("reservation A");
        let (d_b, res_b, _) = b.dispatch_exact_configured(Provider::ClaudeCode, 0.02);
        assert_eq!(d_b, Decision::Dispatch(Provider::ClaudeCode));
        let res_b = res_b.expect("reservation B");

        // A third competing launch C (0.02) would reach 0.86 > 0.85 hard cap: held.
        let (d_c, res_c, _) = b.dispatch_exact_configured(Provider::ClaudeCode, 0.02);
        assert!(matches!(d_c, Decision::Freeze { provider: Provider::ClaudeCode, .. }), "{d_c:?}");
        assert_eq!(res_c, None);
        let (_, why) = b.preview_launch_explained(Provider::ClaudeCode, None, 0.02, &Provider::ALL);
        let why = why.expect("moved to Codex");
        assert!(!why.pinned_fits, "{why:?}");
        assert!(why.detail.contains("4% in flight"), "{}", why.detail);

        // Launch A cancels and releases twice (replay): duplicate release must not
        // drop B's reservation, and headroom immediately unblocks C.
        b.release(res_a);
        b.release(res_a);
        let (_, why_after_cancel) = b.preview_launch_explained(Provider::ClaudeCode, None, 0.02, &Provider::ALL);
        let why_after_cancel = why_after_cancel.expect("still sticky on Codex");
        assert!(why_after_cancel.pinned_fits, "{why_after_cancel:?}");
        assert!(why_after_cancel.detail.contains("2% in flight"), "{}", why_after_cancel.detail);

        let (d_c2, res_c2, _) = b.dispatch_exact_configured(Provider::ClaudeCode, 0.02);
        assert_eq!(d_c2, Decision::Dispatch(Provider::ClaudeCode));
        let res_c2 = res_c2.expect("reservation C admitted after A cancelled");
        // Both B and C now hold 0.04 in flight; a fourth competing launch is still blocked.
        let (d_d, res_d, _) = b.dispatch_exact_configured(Provider::ClaudeCode, 0.02);
        assert!(matches!(d_d, Decision::Freeze { provider: Provider::ClaudeCode, .. }), "{d_d:?}");
        assert_eq!(res_d, None);

        b.release(res_b);
        b.release(res_c2);
        assert_eq!(b.effective_fraction(Provider::ClaudeCode), Some(0.80));
    }

    #[test]
    fn worst_case_payload_stays_under_700_bytes() {
        // Every optional field at once, with two-decimal values everywhere.
        let (b, clock, readings) = rig_with(BrokerConfig {
            provider_hard_caps: [Some(0.87); 3],
            ..Default::default()
        });
        // Long labels full of characters JSON escapes: `win` keeps 16 of them.
        let escaped = |used| ScopedUsageWindow {
            label: "\"\\\n".repeat(20),
            used_fraction: used,
            ..Default::default()
        };
        for p in Provider::ALL {
            put(&readings, p, vec![escaped(0.87)], Some(0.87));
        }
        b.set_orchestration_active(true);
        b.poll_due();
        for p in Provider::ALL {
            b.reserve(p, 0.87);
        }
        b.state.lock().unwrap().current = Some(Provider::ClaudeCode);
        {
            let mut state = b.state.lock().unwrap();
            for entry in state.providers.values_mut() {
                entry.needs_sign_in = true;
            }
        }
        clock.advance(Duration::from_secs(599));
        let payload = serde_json::to_string(&b.status_payload()).unwrap();
        assert!(payload.contains("\"current\":\"claude\""), "{payload}");
        for key in ["cap", "stale", "signIn", "credit", "inflight", "win"] {
            assert_eq!(payload.matches(&format!("\"{key}\":")).count(), 3, "{key}");
        }
        assert!(payload.len() < 700, "{} bytes: {payload}", payload.len());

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
        assert!(payload.len() < 700, "{} bytes: {payload}", payload.len());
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

    #[test]
    fn managed_sources_poll_separately_and_age_out_when_unclaimed() {
        struct PerSource;
        impl UsageProbe for PerSource {
            fn probe(&self, _: Provider) -> Result<ProbeReading, ProbeError> {
                Err(ProbeError::Unavailable("none".into()))
            }

            fn probe_source(
                &self,
                _: Provider,
                _: &Source,
            ) -> Result<(ProbeReading, Option<ProbeAccount>), ProbeError> {
                Ok((
                    ProbeReading {
                        windows: vec![ScopedUsageWindow {
                            used_fraction: 0.1,
                            ..Default::default()
                        }],
                        credit_budget_fraction: None,
                    },
                    Some(ProbeAccount::new([1; 32], [2; 32])),
                ))
            }
        }
        let clock = Arc::new(MockClock::new(Utc::now()));
        let b = QuotaBroker::new(
            BrokerConfig::default(),
            Box::new(SharedClock(clock.clone())),
            Box::new(PerSource),
            Box::new(FakeFallback(None)),
        )
        .unwrap();
        b.set_orchestration_active(true);
        let managed = Source::Managed("work".into());
        b.register_source(Provider::ClaudeCode, &managed);
        let polled = b.poll_due_sources();
        assert_eq!(polled.len(), 4, "three Default logins and the managed one");
        assert!(polled.contains(&(Provider::ClaudeCode, managed.clone())));
        assert!(b.has_bound_headroom(Provider::ClaudeCode, &managed, 0.02));

        clock.advance(Duration::from_secs(90 * (IDLE_SOURCE_INTERVALS as u64 + 1)));
        let polled = b.poll_due_sources();
        assert!(
            !polled.iter().any(|(_, source)| *source == managed),
            "an unclaimed managed source stops being polled"
        );
        assert!(!b.has_bound_headroom(Provider::ClaudeCode, &managed, 0.02));

        // A source with held work is never dropped, and one the broker lost
        // track of (a restart) is registered again.
        let held = [(Provider::ClaudeCode, managed.clone())];
        let polled = b.poll_due_sources_holding(&held);
        assert!(polled.contains(&(Provider::ClaudeCode, managed.clone())));
        clock.advance(Duration::from_secs(90 * (IDLE_SOURCE_INTERVALS as u64 + 1)));
        let polled = b.poll_due_sources_holding(&held);
        assert!(polled.contains(&(Provider::ClaudeCode, managed.clone())));
        assert!(b.has_bound_headroom(Provider::ClaudeCode, &managed, 0.02));
        clock.advance(Duration::from_secs(90 * (IDLE_SOURCE_INTERVALS as u64 + 1)));
        let polled = b.poll_due_sources_holding(&[]);
        assert!(
            !polled.iter().any(|(_, source)| *source == managed),
            "once the hold clears the source ages out again"
        );
    }

    #[test]
    fn a_hold_receipt_names_its_source_and_provider() {
        for source in [Source::Default, Source::Managed("work".into())] {
            assert_eq!(Source::from_key(&source.key()), Some(source));
        }
        assert_eq!(Source::from_key("managed:"), None);
        assert_eq!(Source::from_key("other"), None);
        for provider in Provider::ALL {
            assert_eq!(Provider::from_slug(provider.slug()), Some(provider));
        }
        assert_eq!(Provider::from_slug("nope"), None);
    }

    #[test]
    fn probe_outcomes_are_fixed_codes_on_the_receipt() {
        let (b, clock, readings, _) = rig(None);
        let cases = [
            (
                Err(ProbeError::Unavailable(
                    "usage service returned 429 Too Many Requests".into(),
                )),
                ProbeOutcome::RateLimited,
            ),
            (Ok(ProbeReading::default()), ProbeOutcome::Empty),
            (
                Err(ProbeError::Unavailable("no usage data returned".into())),
                ProbeOutcome::Empty,
            ),
            (Err(ProbeError::Incomplete(None)), ProbeOutcome::Partial),
            (
                Err(ProbeError::Unavailable(
                    "connect https://example.invalid/x".into(),
                )),
                ProbeOutcome::Unavailable,
            ),
        ];
        b.set_orchestration_active(true);
        for (result, expected) in cases {
            readings.lock().unwrap().insert(Provider::Codex, result);
            clock.advance(Duration::from_secs(900));
            b.poll_due();
            let (outcome, at) = b.probe_outcome(Provider::Codex).unwrap();
            assert_eq!((outcome, at), (expected, clock.now()));
            let text = serde_json::to_string(&outcome).unwrap();
            assert!(!text.contains("429") && !text.contains("http"), "{text}");
        }
        set(&readings, 0.2, 0.3, 0.4);
        clock.advance(Duration::from_secs(900));
        b.poll_due();
        assert_eq!(
            b.probe_outcome(Provider::Codex).unwrap().0,
            ProbeOutcome::Ok
        );
    }

    type SharedReading = Arc<Mutex<Result<ProbeReading, ProbeError>>>;

    fn bound_broker(
        config: BrokerConfig,
        reading: ProbeReading,
        account: ProbeAccount,
    ) -> (QuotaBroker, Arc<MockClock>, SharedReading) {
        bound_broker_aged(config, reading, account, Duration::ZERO)
    }

    fn bound_broker_aged(
        config: BrokerConfig,
        reading: ProbeReading,
        account: ProbeAccount,
        age: Duration,
    ) -> (QuotaBroker, Arc<MockClock>, SharedReading) {
        struct SingleProbe {
            reading: Arc<Mutex<Result<ProbeReading, ProbeError>>>,
            account: ProbeAccount,
            age: Duration,
        }
        impl UsageProbe for SingleProbe {
            fn probe(&self, _: Provider) -> Result<ProbeReading, ProbeError> {
                self.reading.lock().unwrap().clone()
            }
            fn probe_bound(
                &self,
                provider: Provider,
            ) -> Result<(ProbeReading, Option<ProbeAccount>), ProbeError> {
                self.probe(provider).map(|r| (r, Some(self.account)))
            }

            fn probe_observed(
                &self, provider: Provider, source: &Source,
            ) -> Result<((ProbeReading, Option<ProbeAccount>), Duration), ProbeError> {
                self.probe_source(provider, source).map(|sample| (sample, self.age))
            }
        }
        let clock = Arc::new(MockClock::new(
            DateTime::parse_from_rfc3339("2026-12-01T12:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
        ));
        let shared = Arc::new(Mutex::new(Ok(reading)));
        let b = QuotaBroker::new(
            config,
            Box::new(SharedClock(clock.clone())),
            Box::new(SingleProbe {
                reading: shared.clone(),
                account,
                age,
            }),
            Box::new(FakeFallback(None)),
        )
        .unwrap();
        b.set_orchestration_active(true);
        b.poll_due();
        (b, clock, shared)
    }

    fn agy_window(
        label: &str,
        family: &str,
        used: f32,
        resets_at: Option<DateTime<Utc>>,
        models: &[&str],
    ) -> ScopedUsageWindow {
        ScopedUsageWindow {
            label: label.into(),
            used_fraction: used,
            resets_at,
            scope: UsageWindowScope::ModelFamily(family.into()),
            credit_budget_fraction: None,
            models: models.iter().map(|s| (*s).into()).collect(),
        }
    }

    fn agy_split_reading(gemini_week: f32, claude_gpt: f32) -> Result<ProbeReading, ProbeError> {
        Ok(ProbeReading {
            windows: vec![
                agy_window("Gemini Models · Week", "Gemini Models", gemini_week, None, &["Gemini 4 Neon"]),
                agy_window(
                    "Claude and GPT models · 5h",
                    "Claude and GPT models",
                    claude_gpt,
                    None,
                    &["Claude Sonnet 5.5", "GPT 4o"],
                ),
            ],
            credit_budget_fraction: None,
        })
    }

    #[test]
    fn a_reservation_older_than_the_settle_is_not_counted_again_after_a_fresh_reading() {
        let (b, clock, readings, _) = rig(None);
        set(&readings, 0.1, 0.94, 0.1);
        b.set_orchestration_active(true);
        b.poll_due();
        clock.advance(Duration::from_secs(20));
        for _ in 0..3 {
            b.reserve(Provider::ClaudeCode, 0.02);
        }
        assert!((b.effective_fraction(Provider::ClaudeCode).unwrap() - 1.0).abs() < 1e-5);
        // The next poll (90s) reads the launches' usage, so 94% stays 94%.
        clock.advance(Duration::from_secs(70));
        b.poll_due();
        let seen = b.effective_fraction(Provider::ClaudeCode).unwrap();
        assert!((seen - 0.94).abs() < 1e-5, "{seen}");
    }

    #[test]
    fn a_reservation_inside_the_settle_still_counts_after_a_fresh_reading() {
        let (b, clock, readings, _) = rig(None);
        set(&readings, 0.1, 0.5, 0.1);
        b.set_orchestration_active(true);
        b.poll_due();
        clock.advance(Duration::from_secs(80));
        b.reserve(Provider::ClaudeCode, 0.02);
        clock.advance(Duration::from_secs(10));
        b.poll_due();
        let seen = b.effective_fraction(Provider::ClaudeCode).unwrap();
        assert!((seen - 0.52).abs() < 1e-5, "{seen}");
    }

    #[test]
    fn the_capped_note_never_shows_a_total_above_a_full_window() {
        let (b, _c, readings, _) = rig(None);
        set(&readings, 0.0, 0.1, 0.1);
        readings
            .lock()
            .unwrap()
            .insert(Provider::Antigravity, agy_split_reading(1.0, 0.2));
        b.set_orchestration_active(true);
        b.poll_due();
        b.reserve(Provider::Antigravity, 0.01);
        let state = b.lock_state();
        let note = b.pinned_state_locked(
            &state,
            &b.config(),
            Provider::Antigravity,
            Some("gemini-4-neon"),
            0.02,
            b.clock.now(),
        );
        assert!(!note.contains("101%") && note.contains("= 100%"), "{note}");
    }

    #[test]
    fn model_group_matching_handles_normalization_collisions_splits_and_union() {
        let reading = ProbeReading {
            windows: vec![
                agy_window(
                    "Gemini Models · 5h",
                    "Gemini Models",
                    0.95,
                    None,
                    &["Gemini 4 Neon", "Gemini 4 Pro"],
                ),
                agy_window(
                    "Gemini 4 Pro Mini · 5h",
                    "Gemini 4 Pro Mini",
                    0.10,
                    None,
                    &["Gemini 4 Pro Mini"],
                ),
                agy_window(
                    "Claude and GPT models · 5h",
                    "Claude and GPT models",
                    0.20,
                    None,
                    &["Claude Opus 5.5", "Claude Sonnet 5.5", "GPT 4o"],
                ),
                agy_window("GPT 4 · 5h", "GPT 4", 0.90, None, &["GPT 4"]),
            ],
            credit_budget_fraction: None,
        };
        // Model ID <-> display-name normalization
        let (scope, idx) = resolve_model_scope(&reading, Some("gemini-4-neon"));
        assert_eq!(idx, vec![0]);
        assert!(matches!(scope, ReservationScope::Families(_)));
        // Dated suffix matches member
        let (_, idx) = resolve_model_scope(&reading, Some("claude-sonnet-5-5-20260514"));
        assert_eq!(idx, vec![2]);
        // Substring collisions: gpt-4 vs gpt-4o, gemini-4-pro vs gemini-4-pro-mini
        assert_eq!(resolve_model_scope(&reading, Some("gpt-4")).1, vec![3]);
        assert_eq!(resolve_model_scope(&reading, Some("gpt-4o")).1, vec![2]);
        assert_eq!(resolve_model_scope(&reading, Some("gemini-4-pro")).1, vec![0]);
        assert_eq!(resolve_model_scope(&reading, Some("gemini-4-pro-mini")).1, vec![1]);
        // Multi-group match union: a model listed in two groups evaluates BOTH
        let union_reading = ProbeReading {
            windows: vec![
                agy_window("G1", "Group One", 0.10, None, &["Gemini 4 Carbon"]),
                agy_window("G2", "Group Two", 0.92, None, &["Gemini 4 Carbon"]),
            ],
            credit_budget_fraction: None,
        };
        let (scope, idx) = resolve_model_scope(&union_reading, Some("gemini-4-carbon"));
        assert_eq!(idx, vec![0, 1]);
        assert!(matches!(scope, ReservationScope::Families(ref f) if f.len() == 2));
        // Unmapped model falls back conservatively to all windows
        let (scope, idx) = resolve_model_scope(&reading, Some("totally-unknown-model"));
        assert_eq!(scope, ReservationScope::All);
        assert_eq!(idx, vec![0, 1, 2, 3]);
    }

    #[test]
    fn full_cap_holds_only_at_real_exhaustion_not_for_reservations() {
        let acct = ProbeAccount::new([6; 32], [7; 32]);
        let session = |used: f32| ScopedUsageWindow {
            label: "Session".into(),
            used_fraction: used,
            resets_at: None,
            scope: UsageWindowScope::AccountWide,
            credit_budget_fraction: None,
            models: Vec::new(),
        };
        let full_cap = BrokerConfig { hard_cap: 1.0, freeze_cap: 1.0, ..BrokerConfig::default() };
        let (b, _, _) = bound_broker(
            full_cap,
            ProbeReading { windows: vec![session(0.94)], credit_budget_fraction: None },
            acct,
        );
        // Three in-flight launches: 0.94 + 0.06 + 0.02 would exceed 1.0.
        for _ in 0..4 {
            let r = b.dispatch_on_source_for_model(
                Provider::ClaudeCode, &Source::Default, Some(acct), None, Some("claude-opus-5-5"), 0.02,
            );
            assert_eq!(r.verdict, AdmissionVerdict::Reserved);
        }
        assert!(b.effective_fraction(Provider::ClaudeCode).unwrap() > 1.0);
        // The default cap still counts reservations.
        let (d, _, _) = bound_broker(
            BrokerConfig::default(),
            ProbeReading { windows: vec![session(0.80)], credit_budget_fraction: None },
            acct,
        );
        let mut verdicts = Vec::new();
        for _ in 0..4 {
            verdicts.push(
                d.dispatch_on_source_for_model(
                    Provider::ClaudeCode, &Source::Default, Some(acct), None, None, 0.02,
                )
                .verdict,
            );
        }
        assert_eq!(verdicts.last(), Some(&AdmissionVerdict::Capped));
        // A genuinely exhausted provider is still held at a full cap.
        let (e, _, _) = bound_broker(
            full_cap,
            ProbeReading { windows: vec![session(1.0)], credit_budget_fraction: None },
            acct,
        );
        let r = e.dispatch_on_source_for_model(
            Provider::Codex, &Source::Default, Some(acct), None, None, 0.02,
        );
        assert_eq!(r.verdict, AdmissionVerdict::Capped);
    }

    #[test]
    fn exhausted_model_family_does_not_cap_provider_level_view() {
        let acct = ProbeAccount::new([8; 32], [9; 32]);
        let reading = ProbeReading {
            windows: vec![
                agy_window("Gemini Models · 5h", "Gemini Models", 0.12, None, &["Gemini 4 Neon"]),
                agy_window("Gemini Models · Week", "Gemini Models", 1.0, None, &["Gemini 4 Neon"]),
                agy_window("Claude and GPT models · 5h", "Claude and GPT models", 0.41, None, &["Claude Sonnet 5.5"]),
                agy_window("Claude and GPT models · Week", "Claude and GPT models", 0.54, None, &["Claude Sonnet 5.5"]),
            ],
            credit_budget_fraction: None,
        };
        let (b, _, _) = bound_broker(BrokerConfig::default(), reading, acct);
        // Provider-level (no model): Claude/GPT family has room, so agy is not capped.
        let used = b.status_payload()["providers"]["agy"]["used"].as_f64().unwrap();
        assert!((used - 0.54).abs() < 1e-6, "{used}");
        assert_eq!(b.wake_header(), None);
        // The Gemini model itself is still held by its own exhausted window.
        let gemini = b.dispatch_on_source_for_model(
            Provider::Antigravity, &Source::Default, Some(acct), None, Some("gemini-4-neon"), 0.02,
        );
        assert_eq!(gemini.verdict, AdmissionVerdict::Capped);
        let sonnet = b.dispatch_on_source_for_model(
            Provider::Antigravity, &Source::Default, Some(acct), None, Some("claude-sonnet-5-5"), 0.02,
        );
        assert_eq!(sonnet.verdict, AdmissionVerdict::Reserved);
    }

    #[test]
    fn wake_header_never_shows_more_than_100_percent() {
        let acct = ProbeAccount::new([10; 32], [11; 32]);
        let reading = ProbeReading {
            windows: vec![ScopedUsageWindow {
                label: "Session".into(),
                used_fraction: 1.0,
                resets_at: None,
                scope: UsageWindowScope::AccountWide,
                credit_budget_fraction: None,
                models: Vec::new(),
            }],
            credit_budget_fraction: None,
        };
        let (b, _, _) = bound_broker(BrokerConfig::default(), reading, acct);
        b.reserve(Provider::Antigravity, 0.02);
        assert!(!b.wake_header().unwrap_or_default().contains("101%"));
    }

    #[test]
    fn model_scoped_reservations_isolate_groups_count_against_account_wide_and_fallback_conservatively() {
        let acct = ProbeAccount::new([4; 32], [5; 32]);
        let reading = ProbeReading {
            windows: vec![
                ScopedUsageWindow {
                    label: "Session".into(),
                    used_fraction: 0.80,
                    resets_at: None,
                    scope: UsageWindowScope::AccountWide,
                    credit_budget_fraction: None,
                    models: Vec::new(),
                },
                agy_window("Opus Week", "Opus", 0.81, None, &[]),
                agy_window("Sonnet Week", "Sonnet", 0.81, None, &[]),
            ],
            credit_budget_fraction: None,
        };
        let (b, _, _) = bound_broker(BrokerConfig::default(), reading, acct);

        // Opus takes 0.02 -> Opus=0.83, AccountWide=0.82.
        let r1 = b.dispatch_on_source_for_model(
            Provider::ClaudeCode,
            &Source::Default,
            Some(acct),
            None,
            Some("claude-opus-5-5"),
            0.02,
        );
        assert_eq!(r1.verdict, AdmissionVerdict::Reserved);
        let r1_id = r1.reservation.unwrap();

        // Second Opus takes 0.02 -> Opus=0.85 (fits at 0.83+0.02<=0.85), AccountWide=0.84.
        let r2 = b.dispatch_on_source_for_model(
            Provider::ClaudeCode,
            &Source::Default,
            Some(acct),
            None,
            Some("claude-opus-5-5"),
            0.02,
        );
        assert_eq!(r2.verdict, AdmissionVerdict::Reserved);

        // Sonnet is NOT blocked by Opus's family bucket (Sonnet=0.81), BUT IS blocked
        // by AccountWide (0.80 + 0.04 = 0.84, +0.02 = 0.86 > 0.85)!
        let sonnet_blocked = b.dispatch_on_source_for_model(
            Provider::ClaudeCode,
            &Source::Default,
            Some(acct),
            None,
            Some("claude-sonnet-5-5"),
            0.02,
        );
        assert_eq!(sonnet_blocked.verdict, AdmissionVerdict::Capped);

        // Releasing r1 (pre-submit cancel) frees 0.02 from Opus and AccountWide (double release is no-op).
        b.release(r1_id);
        b.release(r1_id);
        let sonnet_ok = b.dispatch_on_source_for_model(
            Provider::ClaudeCode,
            &Source::Default,
            Some(acct),
            None,
            Some("claude-sonnet-5-5"),
            0.02,
        );
        assert_eq!(sonnet_ok.verdict, AdmissionVerdict::Reserved);

        // Conservative fallback in BOTH directions for unmapped / None model:
        let agy_reading = ProbeReading {
            windows: vec![
                agy_window("Gemini · 5h", "Gemini Models", 0.81, None, &["Gemini 4 Neon"]),
                agy_window("Claude · 5h", "Claude and GPT models", 0.81, None, &["Claude Sonnet 5.5"]),
            ],
            credit_budget_fraction: None,
        };
        let (b2, _, _) = bound_broker(BrokerConfig::default(), agy_reading, acct);
        // Reserve 0.02 on Gemini and 0.02 on Claude (each at 0.83, both fit independently).
        assert_eq!(
            b2.dispatch_on_source_for_model(
                Provider::Antigravity, &Source::Default, Some(acct), None, Some("gemini-4-neon"), 0.02
            ).verdict,
            AdmissionVerdict::Reserved
        );
        assert_eq!(
            b2.dispatch_on_source_for_model(
                Provider::Antigravity, &Source::Default, Some(acct), None, Some("claude-sonnet-5-5"), 0.02
            ).verdict,
            AdmissionVerdict::Reserved
        );
        // Unmapped / None model sums ALL group reservations (0.04): 0.81 + 0.04 = 0.85 -> CAPPED!
        assert_eq!(
            b2.dispatch_on_source_for_model(
                Provider::Antigravity, &Source::Default, Some(acct), None, None, 0.02
            ).verdict,
            AdmissionVerdict::Capped
        );

        // Reverse direction: an unscoped reservation blocks subsequent group claims.
        let agy_reading2 = ProbeReading {
            windows: vec![
                agy_window("Gemini · 5h", "Gemini Models", 0.82, None, &["Gemini 4 Neon"]),
                agy_window("Claude · 5h", "Claude and GPT models", 0.82, None, &["Claude Sonnet 5.5"]),
            ],
            credit_budget_fraction: None,
        };
        let (b3, _, _) = bound_broker(BrokerConfig::default(), agy_reading2, acct);
        assert_eq!(
            b3.dispatch_on_source_for_model(
                Provider::Antigravity, &Source::Default, Some(acct), None, None, 0.02
            ).verdict,
            AdmissionVerdict::Reserved
        );
        // Both groups now see 0.82 + 0.02 = 0.84 -> +0.02 = 0.86 > 0.85 -> CAPPED!
        assert_eq!(
            b3.dispatch_on_source_for_model(
                Provider::Antigravity, &Source::Default, Some(acct), None, Some("gemini-4-neon"), 0.02
            ).verdict,
            AdmissionVerdict::Capped
        );
        assert_eq!(
            b3.dispatch_on_source_for_model(
                Provider::Antigravity, &Source::Default, Some(acct), None, Some("claude-sonnet-5-5"), 0.02
            ).verdict,
            AdmissionVerdict::Capped
        );
    }

    #[test]
    fn a_week_only_codex_reading_admits_under_the_cap_and_holds_capped_over_it() {
        let acct = ProbeAccount::new([6; 32], [7; 32]);
        for (used, expected) in [(0.0, AdmissionVerdict::Reserved), (0.85, AdmissionVerdict::Capped)] {
            let reading = ProbeReading {
                windows: vec![ScopedUsageWindow {
                    label: "Week".into(),
                    used_fraction: used,
                    ..Default::default()
                }],
                credit_budget_fraction: None,
            };
            let (b, _, _) = bound_broker(BrokerConfig::default(), reading, acct);
            let receipt = b.dispatch_on_source_for_model(
                Provider::Codex,
                &Source::Default,
                Some(acct),
                None,
                None,
                0.02,
            );
            assert_eq!(receipt.verdict, expected, "used={used}");
            assert_eq!(receipt.reading_detail, None);
            // A receipt without a detail gains no null key.
            assert!(
                serde_json::to_value(&receipt)
                    .unwrap()
                    .get("reading_detail")
                    .is_none()
            );
        }
    }

    #[test]
    fn an_incomplete_reading_hold_carries_what_arrived() {
        let acct = ProbeAccount::new([6; 32], [7; 32]);
        let reading = ProbeReading::default();
        let (b, clock, shared) = bound_broker(BrokerConfig::default(), reading, acct);
        let detail = "plan ChatGPT Plus; windows received: Session".to_string();
        *shared.lock().unwrap() = Err(ProbeError::Incomplete(Some(detail.clone())));
        clock.advance(Duration::from_secs(900));
        b.poll_due();
        let receipt = b.dispatch_on_source_for_model(
            Provider::Codex,
            &Source::Default,
            Some(acct),
            None,
            None,
            0.02,
        );
        assert_eq!(receipt.verdict, AdmissionVerdict::ReadingIncomplete);
        assert_eq!(receipt.reading_detail, Some(detail));
    }

    #[test]
    fn fresh_fallback_estimates_keep_their_wake_and_status_semantics() {
        let (b, clock, _, _) = rig(Some(0.80));
        b.set_orchestration_active(true);
        b.poll_due();
        let payload = b.status_payload();
        for p in Provider::ALL {
            assert_eq!(payload["providers"][p.slug()]["estimated"], true);
            assert!(payload["providers"][p.slug()].get("stale").is_none());
        }
        assert!(b.wake_header().is_some());
        clock.advance(Duration::from_secs(541));
        let payload = b.status_payload();
        assert_eq!(payload["providers"]["claude"]["stale"], true);
        // Display estimates never become authoritative dispatch headroom.
        assert!(b.dispatch_exact_configured(Provider::ClaudeCode, 0.02).1.is_none());
    }

    #[test]
    fn cached_observation_does_not_retire_newer_reservations() {
        let acct = ProbeAccount::new([11; 32], [12; 32]);
        let (b, clock, _) = bound_broker_aged(
            BrokerConfig { poll_interval: Duration::from_secs(20), ..BrokerConfig::default() },
            ProbeReading { windows: vec![window(0.09, None)], credit_budget_fraction: None },
            acct, Duration::from_secs(50),
        );
        let reservation = b.reserve(Provider::ClaudeCode, 0.02);
        clock.advance(Duration::from_secs(30));
        b.poll_source_now(Provider::ClaudeCode, &Source::Default);
        assert!(b.lock_state().reservations.contains_key(&reservation));
    }

    #[test]
    fn throttle_binding_and_inflight_invalidation_are_source_local() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Script {
            result: SharedReading,
            account: ProbeAccount,
            block: Arc<AtomicBool>,
            entered: Arc<std::sync::Barrier>,
            resume: Arc<std::sync::Barrier>,
        }
        impl UsageProbe for Script {
            fn probe(&self, _: Provider) -> Result<ProbeReading, ProbeError> {
                self.result.lock().unwrap().clone()
            }
            fn probe_source(&self, p: Provider, _: &Source)
                -> Result<(ProbeReading, Option<ProbeAccount>), ProbeError>
            {
                let result = self.probe(p).map(|reading| (reading, Some(self.account)));
                if self.block.swap(false, Ordering::SeqCst) {
                    self.entered.wait();
                    self.resume.wait();
                }
                result
            }
        }
        let account = ProbeAccount::new([11; 32], [12; 32]);
        let rotated = ProbeAccount::new([11; 32], [13; 32]);
        let good = ProbeReading { windows: vec![window(0.09, None)], credit_budget_fraction: None };
        let result = Arc::new(Mutex::new(Ok(good.clone())));
        let block = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(std::sync::Barrier::new(2));
        let resume = Arc::new(std::sync::Barrier::new(2));
        let b = QuotaBroker::new(BrokerConfig::default(), Box::new(SystemClock),
            Box::new(Script { result: result.clone(), account, block: block.clone(),
                entered: entered.clone(), resume: resume.clone() }), Box::new(FakeFallback(None))).unwrap();
        b.set_orchestration_active(true);
        for source in [Source::Default, Source::Managed("fixture".into())] {
            *result.lock().unwrap() = Ok(good.clone());
            b.poll_source_now(Provider::ClaudeCode, &source);
            *result.lock().unwrap() = Err(ProbeError::ClaudeUsageRateLimited([13; 32]));
            b.poll_source_now(Provider::ClaudeCode, &source);
            assert!(!b.has_bound_headroom(Provider::ClaudeCode, &source, 0.02));
            assert!(b.lock_state().entry(Provider::ClaudeCode, &source).unwrap().reading.is_none());

            *result.lock().unwrap() = Ok(good.clone());
            b.poll_source_now(Provider::ClaudeCode, &source);
            block.store(true, Ordering::SeqCst);
            std::thread::scope(|scope| {
                let source_ref = &source;
                let broker = &b;
                scope.spawn(move || broker.poll_source_now(Provider::ClaudeCode, source_ref));
                entered.wait();
                assert!(b.account_changed(Provider::ClaudeCode, &source, rotated));
                resume.wait();
            });
            assert!(b.lock_state().entry(Provider::ClaudeCode, &source).unwrap().reading.is_none(),
                "an old in-flight success must not restore invalidated windows");
        }
    }

    #[test]
    fn cached_success_keeps_original_age_and_login_change_invalidates_headroom() {
        let acct = ProbeAccount::new([11; 32], [12; 32]);
        let (b, clock, shared) = bound_broker_aged(
            BrokerConfig::default(),
            ProbeReading { windows: vec![window(0.79, None)], credit_budget_fraction: None },
            acct, Duration::from_secs(50),
        );
        assert!(b.wake_header().is_some());
        *shared.lock().unwrap() = Err(ProbeError::ClaudeUsageRateLimited([12; 32]));
        clock.advance(Duration::from_secs(90));
        b.poll_due();
        let fresh = b.dispatch_on_account(Provider::ClaudeCode, Some(acct), 0.02);
        assert_eq!(fresh.verdict, AdmissionVerdict::Reserved);
        b.release(fresh.reservation.unwrap());
        // Still usable past normal 270s staleness while verified Claude rate-limit
        // backoff is in force (up to reservation_ttl = 600s from original observation).
        clock.advance(Duration::from_secs(131));
        b.poll_due();
        let during_backoff = b.dispatch_on_account(Provider::ClaudeCode, Some(acct), 0.02);
        assert_eq!(during_backoff.verdict, AdmissionVerdict::Reserved);
        b.release(during_backoff.reservation.unwrap());
        // Once original observation age crosses 600s (50 + 90 + 131 + 330 = 601s)
        // the reading is aged: shown as stale (no headroom bars or wake header),
        // but 0.79 + 0.02 + a 1.7% staleness margin still fits under 0.85.
        clock.advance(Duration::from_secs(330));
        b.poll_due();
        let aged = b.dispatch_on_account(Provider::ClaudeCode, Some(acct), 0.02);
        assert_eq!(aged.verdict, AdmissionVerdict::Reserved);
        b.release(aged.reservation.unwrap());
        assert!(b.headroom().providers[Provider::ClaudeCode as usize].windows.is_empty());
        assert!(b.wake_header().is_none());
        // At 30 min the margin (5%) is what no longer fits: it holds as stale.
        clock.advance(Duration::from_secs(1199));
        b.poll_due();
        assert_eq!(b.dispatch_on_account(Provider::ClaudeCode, Some(acct), 0.02).verdict,
            AdmissionVerdict::ReadingStale);

        // Successful refresh then a changed credential generation. A failed
        // re-poll cannot bring the previous login's windows back.
        *shared.lock().unwrap() = Ok(ProbeReading {
            windows: vec![window(0.09, None)], credit_budget_fraction: None,
        });
        b.poll_source_now(Provider::ClaudeCode, &Source::Default);
        assert!(b.has_bound_headroom(Provider::ClaudeCode, &Source::Default, 0.02));
        let rotated = ProbeAccount::new(acct.pool, [13; 32]);
        assert!(b.account_changed(Provider::ClaudeCode, &Source::Default, rotated));
        *shared.lock().unwrap() = Err(ProbeError::ClaudeUsageRateLimited([12; 32]));
        b.poll_source_now(Provider::ClaudeCode, &Source::Default);
        assert!(b.headroom().providers[Provider::ClaudeCode as usize].windows.is_empty());
        assert_ne!(b.dispatch_on_account(Provider::ClaudeCode, Some(rotated), 0.02).verdict,
            AdmissionVerdict::Reserved);

        // Text that happens to mention throttling gets no retention exception,
        // including another provider's HTTP 429.
        *shared.lock().unwrap() = Ok(ProbeReading {
            windows: vec![window(0.02, None)], credit_budget_fraction: None,
        });
        b.poll_source_now(Provider::Codex, &Source::Default);
        *shared.lock().unwrap() = Err(ProbeError::Unavailable("HTTP 429 rate limited".into()));
        b.poll_source_now(Provider::Codex, &Source::Default);
        assert_eq!(b.dispatch_on_account(Provider::Codex, Some(acct), 0.02).verdict,
            AdmissionVerdict::ReadingMissing);
    }

    #[test]
    fn rate_limit_preserves_recent_reading_until_stale_or_auth_error() {
        let acct = ProbeAccount::new([11; 32], [12; 32]);
        let reading = ProbeReading {
            windows: vec![window(0.0, None), window(0.09, None)],
            credit_budget_fraction: None,
        };
        let (b, clock, shared) = bound_broker(BrokerConfig::default(), reading, acct);

        // A verified Claude 429 rate-limit keeps the recent reading usable across
        // backoff intervals up to reservation_ttl (600s) so healthy sessions and
        // reviewers are not held while in-flight reservations stay counted.
        *shared.lock().unwrap() = Err(ProbeError::ClaudeUsageRateLimited([12; 32]));
        clock.advance(Duration::from_secs(90));
        b.poll_due();
        assert_eq!(
            b.probe_outcome(Provider::ClaudeCode).map(|(o, _)| o),
            Some(ProbeOutcome::RateLimited)
        );
        let under_cap = b.dispatch_on_source_for_model(
            Provider::ClaudeCode,
            &Source::Default,
            Some(acct),
            None,
            None,
            0.02,
        );
        assert_eq!(under_cap.verdict, AdmissionVerdict::Reserved);

        // Still usable at 300s (past 270s, inside the 600s rate-limit grace window),
        // with the reservation from T=90s still counted.
        clock.advance(Duration::from_secs(210));
        b.poll_due();
        let still_usable = b.dispatch_on_source_for_model(
            Provider::ClaudeCode,
            &Source::Default,
            Some(acct),
            None,
            None,
            0.02,
        );
        assert_eq!(still_usable.verdict, AdmissionVerdict::Reserved);
        assert_eq!(still_usable.pending_fraction, Some(0.02));

        // Past reservation_ttl (600s) the reading is aged. Far below the cap it
        // still admits, and the T=90s reservation outlives its TTL because the
        // reading predates it.
        clock.advance(Duration::from_secs(301));
        b.poll_due();
        let aged = b.dispatch_on_source_for_model(
            Provider::ClaudeCode,
            &Source::Default,
            Some(acct),
            None,
            None,
            0.02,
        );
        assert_eq!(aged.verdict, AdmissionVerdict::Reserved);
        clock.advance(Duration::from_secs(300));
        b.poll_due();
        assert!(
            (b.status_payload()["providers"]["claude"]["inflight"].as_f64().unwrap() - 0.06).abs() < 1e-6,
            "three launches since the reading stay counted: {}",
            b.status_payload()
        );

        // Retries never renew its age. At an hour old it fails closed as
        // ReadingStale, whatever it says.
        clock.advance(Duration::from_secs(2700));
        b.poll_due();
        let stale = b.dispatch_on_source_for_model(
            Provider::ClaudeCode,
            &Source::Default,
            Some(acct),
            None,
            None,
            0.02,
        );
        assert_eq!(stale.verdict, AdmissionVerdict::ReadingStale);

        // Genuine over-cap readings remain capped across a transient Unavailable.
        *shared.lock().unwrap() = Ok(ProbeReading {
            windows: vec![window(0.86, None), window(0.09, None)],
            credit_budget_fraction: None,
        });
        clock.advance(Duration::from_secs(90));
        b.poll_due();
        *shared.lock().unwrap() = Err(ProbeError::ClaudeUsageRateLimited([12; 32]));
        clock.advance(Duration::from_secs(90));
        b.poll_due();
        let capped = b.dispatch_on_source_for_model(
            Provider::ClaudeCode,
            &Source::Default,
            Some(acct),
            None,
            None,
            0.02,
        );
        assert_eq!(capped.verdict, AdmissionVerdict::Capped);

        // Auth/account failures clear the preserved reading immediately.
        *shared.lock().unwrap() = Err(ProbeError::TokenExpired);
        clock.advance(Duration::from_secs(90));
        b.poll_due();
        let expired = b.dispatch_on_source_for_model(
            Provider::ClaudeCode,
            &Source::Default,
            Some(acct),
            None,
            None,
            0.02,
        );
        assert_eq!(expired.verdict, AdmissionVerdict::TokenExpired);
    }

    #[test]
    fn rate_limit_never_supplies_a_missing_or_reset_reading() {
        let acct = ProbeAccount::new([11; 32], [12; 32]);
        let (b, clock, shared) = bound_broker(
            BrokerConfig::default(),
            ProbeReading {
                windows: vec![window(0.09, None)],
                credit_budget_fraction: None,
            },
            acct,
        );
        let admit = || b.dispatch_on_account(Provider::ClaudeCode, Some(acct), 0.02);

        // A cold source that has never supplied a reading must fail closed.
        b.lock_state().providers.remove(&Provider::ClaudeCode);
        *shared.lock().unwrap() = Err(ProbeError::ClaudeUsageRateLimited([12; 32]));
        b.poll_source_now(Provider::ClaudeCode, &Source::Default);
        assert_eq!(admit().verdict, AdmissionVerdict::ReadingMissing);

        // A successful refresh recovers, but a reset expires that sample even
        // when its age remains below max_age and the next poll is rate limited.
        *shared.lock().unwrap() = Ok(ProbeReading {
            windows: vec![window(
                0.09,
                Some(clock.now() + chrono::TimeDelta::seconds(30)),
            )],
            credit_budget_fraction: None,
        });
        b.poll_source_now(Provider::ClaudeCode, &Source::Default);
        let fresh = admit();
        assert_eq!(fresh.verdict, AdmissionVerdict::Reserved);
        b.release(fresh.reservation.unwrap());
        *shared.lock().unwrap() = Err(ProbeError::ClaudeUsageRateLimited([12; 32]));
        clock.advance(Duration::from_secs(30));
        b.poll_source_now(Provider::ClaudeCode, &Source::Default);
        assert_eq!(admit().verdict, AdmissionVerdict::ReadingStale);

        // Unknown outages do not get the rate-limit exception.
        *shared.lock().unwrap() = Err(ProbeError::Unavailable("connection failed".into()));
        b.poll_source_now(Provider::ClaudeCode, &Source::Default);
        assert_eq!(admit().verdict, AdmissionVerdict::ReadingMissing);
    }

    /// C15: a Codex probe that answers with no usage windows admits on the
    /// last real reading of the login while it is under an hour old and no
    /// window has reset, then fails closed.
    #[test]
    fn an_empty_probe_admits_on_a_recent_reading_until_the_grace_ends() {
        let acct = ProbeAccount::new([11; 32], [12; 32]);
        let good = ProbeReading { windows: vec![window(0.09, None)], credit_budget_fraction: None };
        let (b, clock, shared) = bound_broker(BrokerConfig::default(), good.clone(), acct);
        let admit = || b.dispatch_on_account(Provider::Codex, Some(acct), 0.02);
        let empty = || Ok(ProbeReading { windows: vec![], credit_budget_fraction: None });
        b.poll_source_now(Provider::Codex, &Source::Default);
        let fresh = admit();
        assert_eq!(fresh.verdict, AdmissionVerdict::Reserved);
        b.release(fresh.reservation.unwrap());

        *shared.lock().unwrap() = empty();
        clock.advance(Duration::from_secs(10 * 60));
        b.poll_source_now(Provider::Codex, &Source::Default);
        let aged = admit();
        assert_eq!(aged.verdict, AdmissionVerdict::Reserved, "a 10-minute-old reading admits");
        assert_eq!(aged.usage_fraction, Some(0.09));
        b.release(aged.reservation.unwrap());

        // "No usage data" from the endpoint is the same empty answer.
        *shared.lock().unwrap() = Err(ProbeError::Unavailable("no usage data".into()));
        clock.advance(Duration::from_secs(20 * 60));
        b.poll_source_now(Provider::Codex, &Source::Default);
        let aged = admit();
        assert_eq!(aged.verdict, AdmissionVerdict::Reserved);
        b.release(aged.reservation.unwrap());

        // Past an hour the kept reading is dropped and admission fails closed.
        *shared.lock().unwrap() = empty();
        clock.advance(Duration::from_secs(31 * 60));
        b.poll_source_now(Provider::Codex, &Source::Default);
        assert_eq!(admit().verdict, AdmissionVerdict::ReadingMissing);

        // A reading whose window has reset is never kept.
        *shared.lock().unwrap() = Ok(ProbeReading {
            windows: vec![window(0.09, Some(clock.now() + chrono::TimeDelta::seconds(30)))],
            credit_budget_fraction: None,
        });
        b.poll_source_now(Provider::Codex, &Source::Default);
        *shared.lock().unwrap() = empty();
        clock.advance(Duration::from_secs(60));
        b.poll_source_now(Provider::Codex, &Source::Default);
        assert_eq!(admit().verdict, AdmissionVerdict::ReadingMissing);
    }

    /// C15: a Codex turn reserves what its turns really spent. After five
    /// readings each showing 5% per turn, a turn configured at 1% reserves 5%;
    /// a reset window gives no sample, and Claude keeps its configured cost.
    #[test]
    fn a_codex_turn_reserves_its_measured_spend() {
        let acct = ProbeAccount::new([11; 32], [12; 32]);
        let reading = |used| ProbeReading { windows: vec![window(used, None)], credit_budget_fraction: None };
        let (b, clock, shared) = bound_broker(BrokerConfig::default(), reading(0.10), acct);
        for provider in [Provider::Codex, Provider::ClaudeCode] {
            *shared.lock().unwrap() = Ok(reading(0.10));
            b.poll_source_now(provider, &Source::Default);
            for step in 1..=5 {
                assert_eq!(b.turn_reserve(provider, &Source::Default, 0.01), 0.01, "too few samples yet");
                let turn = b.dispatch_on_account(provider, Some(acct), 0.01);
                assert_eq!(turn.verdict, AdmissionVerdict::Reserved);
                b.release(turn.reservation.unwrap());
                *shared.lock().unwrap() = Ok(reading(0.10 + 0.05 * step as f32));
                clock.advance(Duration::from_secs(120));
                b.poll_source_now(provider, &Source::Default);
            }
        }
        let codex = b.turn_reserve(Provider::Codex, &Source::Default, 0.01);
        assert!((codex - 0.05).abs() < 1e-4, "measured {codex}");
        assert_eq!(b.turn_reserve(Provider::ClaudeCode, &Source::Default, 0.01), 0.01);
        assert_eq!(b.turn_reserve(Provider::Codex, &Source::Default, 0.08), 0.08, "never below the configured cost");
        // No turn since the last reading: a fresh one adds no sample.
        *shared.lock().unwrap() = Ok(reading(0.35));
        b.poll_source_now(Provider::Codex, &Source::Default);
        let turn = b.dispatch_on_account(Provider::Codex, Some(acct), 0.01);
        assert!((turn.estimated_attempt_fraction - 0.05).abs() < 1e-4);
        b.release(turn.reservation.unwrap());

        // A turn that went out without admission counts as a turn too: the
        // admitted turn above and two more make a 5% rise 1.67% a turn.
        for _ in 0..2 {
            assert!(b.reserve_turn_unchecked(Provider::Codex, &Source::Default, Some(acct), None, 0.01).is_some());
        }
        *shared.lock().unwrap() = Ok(reading(0.40));
        clock.advance(Duration::from_secs(120));
        b.poll_source_now(Provider::Codex, &Source::Default);
        let last = *b.lock_state().providers[&Provider::Codex].spend.samples.back().unwrap();
        assert!((last - 0.05 / 3.0).abs() < 1e-4, "sample {last}");
        assert!(b.reserve_turn_unchecked(Provider::Codex, &Source::Managed("none".into()), None, None, 0.01).is_none());
    }

    fn claude_week(label: &str, used: f32, scope: UsageWindowScope) -> ScopedUsageWindow {
        ScopedUsageWindow {
            label: label.into(),
            used_fraction: used,
            resets_at: None,
            scope,
            credit_budget_fraction: None,
            models: Vec::new(),
        }
    }

    /// The 2026-12-03 14:22 hold: Week 22%, cap 90%, the usage endpoint
    /// rate-limited for over ten minutes while a swarm kept launching. The
    /// aged reading must keep admitting. In-flight reads as the week's share
    /// (20 launches of 2% of a session are 5.5% of Claude's week, not 40%)
    /// and every launch since the reading stays counted past the reservation
    /// TTL.
    #[test]
    fn an_aged_reading_far_below_the_cap_keeps_admitting() {
        let acct = ProbeAccount::new([21; 32], [22; 32]);
        let reading = ProbeReading {
            windows: vec![
                claude_week("Week", 0.22, UsageWindowScope::AccountWide),
                claude_week("Fable Week", 0.029, UsageWindowScope::ModelFamily("Fable".into())),
            ],
            credit_budget_fraction: None,
        };
        let mut cfg = BrokerConfig::default();
        cfg.provider_hard_caps[Provider::ClaudeCode as usize] = Some(0.9);
        let (b, clock, shared) = bound_broker(cfg, reading, acct);
        *shared.lock().unwrap() = Err(ProbeError::ClaudeUsageRateLimited([22; 32]));
        let admit = |model: Option<&str>| {
            b.dispatch_on_source_for_model(Provider::ClaudeCode, &Source::Default, Some(acct), None, model, 0.02)
        };
        for _ in 0..19 {
            clock.advance(Duration::from_secs(30));
            b.poll_due();
            assert_eq!(admit(Some("claude-fable-5-1")).verdict, AdmissionVerdict::Reserved);
        }
        // 643 s after the last reading, as in the incident.
        clock.advance(Duration::from_secs(73));
        b.poll_due();
        assert_eq!(b.probe_outcome(Provider::ClaudeCode).map(|(o, _)| o), Some(ProbeOutcome::RateLimited));
        let admitted = admit(None);
        assert_eq!(admitted.verdict, AdmissionVerdict::Reserved, "{admitted:?}");
        let status = b.status_payload();
        let claude = &status["providers"]["claude"];
        assert_eq!(claude["stale"], true, "{status}");
        let week_share = 20.0 * 0.02 * 730.0 / 5320.0;
        assert!((claude["inflight"].as_f64().unwrap() - week_share).abs() < 1e-4, "{status}");
        // The first launch (613 s old) outlived its 600 s TTL: the reading predates it.
        assert_eq!(b.lock_state().reservations.len(), 20);
        // The reroute note says it fits and names the reading's age.
        let note = b.pinned_state_locked(&b.lock_state(), &b.config(), Provider::ClaudeCode, None, 0.02, clock.now());
        assert!(note.starts_with("Claude Code fits"), "{note}");
        assert!(note.contains("read 10 min ago while rate-limited"), "{note}");
        // Launches kept past their TTL free no room before the next poll.
        let at = b.room_again_at(&b.lock_state(), Provider::ClaudeCode, None, 0.02, clock.now());
        assert!(at.is_some_and(|at| at >= clock.now()), "{at:?}");

        // An aged reading near the cap holds as stale on the margin alone.
        let near = ProbeReading {
            windows: vec![claude_week("Session", 0.84, UsageWindowScope::AccountWide)],
            credit_budget_fraction: None,
        };
        let (b, clock, shared) = bound_broker(BrokerConfig::default(), near, acct);
        *shared.lock().unwrap() = Err(ProbeError::ClaudeUsageRateLimited([22; 32]));
        clock.advance(Duration::from_secs(90));
        b.poll_due();
        // Fresh (under 600 s): 0.84 with no cost fits the default 0.85 cap.
        assert_eq!(b.dispatch_on_account(Provider::ClaudeCode, Some(acct), 0.0).verdict, AdmissionVerdict::Reserved);
        // Aged at 690 s: the 0.019 margin takes 0.84 past 0.85.
        clock.advance(Duration::from_secs(600));
        b.poll_due();
        assert_eq!(b.dispatch_on_account(Provider::ClaudeCode, Some(acct), 0.0).verdict, AdmissionVerdict::ReadingStale);
        // The margin holds until a new reading can replace this one.
        let at = b.room_again_at(&b.lock_state(), Provider::ClaudeCode, None, 0.0, clock.now());
        assert!(at.is_some_and(|at| at > clock.now()), "{at:?}");
    }

    /// A launch is kept past its TTL only while no source on its account has
    /// read usage since: a fresh Default reading covers it even when a managed
    /// login on the same account is aged.
    #[test]
    fn a_fresh_reading_on_the_same_account_ends_an_aged_sources_retention() {
        let now = Utc::now();
        let acct = ProbeAccount::new([31; 32], [32; 32]);
        let reading = ProbeReading {
            windows: vec![claude_week("Week", 0.2, UsageWindowScope::AccountWide)],
            credit_budget_fraction: None,
        };
        let source = |at: DateTime<Utc>, outcome| ProviderState {
            reading: Some(reading.clone()),
            reading_at: Some(at),
            account: Some(acct),
            last_polled: Some(now),
            outcome: Some(outcome),
            ..Default::default()
        };
        let mut state = State::default();
        let aged_at = now - chrono::Duration::minutes(20);
        state.managed.insert(
            (Provider::ClaudeCode, "m".into()),
            source(aged_at, ProbeOutcome::RateLimited),
        );
        assert_eq!(state.unobserved_pools(now), [(Provider::ClaudeCode, Some(acct.pool), aged_at)]);
        let fresh_at = now - chrono::Duration::minutes(1);
        state.providers.insert(Provider::ClaudeCode, source(fresh_at, ProbeOutcome::Ok));
        assert_eq!(state.unobserved_pools(now), [(Provider::ClaudeCode, Some(acct.pool), fresh_at)]);
    }

    /// A Fable launch is judged on the Fable weekly window as well as the
    /// all-model week. Other models are not capped by it, and Fable
    /// reservations do not count against it for them.
    #[test]
    fn a_fable_weekly_window_caps_only_fable_launches() {
        let acct = ProbeAccount::new([23; 32], [24; 32]);
        let reading = ProbeReading {
            windows: vec![
                claude_week("Week", 0.40, UsageWindowScope::AccountWide),
                // 0.849 + 0.02 of a session as a share of Fable's half of the
                // week (0.0055) passes the 0.85 cap.
                claude_week("Fable Week", 0.849, UsageWindowScope::ModelFamily("Fable".into())),
            ],
            credit_budget_fraction: None,
        };
        let (b, _, _) = bound_broker(BrokerConfig::default(), reading, acct);
        let admit = |model: &str| {
            b.dispatch_on_source_for_model(Provider::ClaudeCode, &Source::Default, Some(acct), None, Some(model), 0.02)
        };
        let fable = admit("claude-fable-5-1");
        assert_eq!(fable.verdict, AdmissionVerdict::Capped, "{fable:?}");
        assert_eq!(fable.limiting_source, Some(1));
        let sonnet = admit("claude-sonnet-5-5");
        assert_eq!(sonnet.verdict, AdmissionVerdict::Reserved, "{sonnet:?}");
        assert_eq!(admit("claude-opus-5-5").verdict, AdmissionVerdict::Reserved);
    }

    #[test]
    fn exact_cap_boundaries_provider_override_pinned_freeze_and_stale_resets() {
        let acct = ProbeAccount::new([9; 32], [8; 32]);
        // Exact cap boundaries at default 0.85 cap: 0.83+0.02 fits, 0.84+0.02 capped, 0.85+0.0 capped.
        for (used, cost, expected) in [
            (0.83, 0.02, AdmissionVerdict::Reserved),
            (0.84, 0.02, AdmissionVerdict::Capped),
            (0.85, 0.0, AdmissionVerdict::Capped),
        ] {
            let reading = ProbeReading {
                windows: vec![agy_window("Gemini · 5h", "Gemini Models", used, None, &["Gemini 4 Neon"])],
                credit_budget_fraction: None,
            };
            let (b, _, _) = bound_broker(BrokerConfig::default(), reading, acct);
            let res = b.dispatch_on_source_for_model(
                Provider::Antigravity,
                &Source::Default,
                Some(acct),
                None,
                Some("gemini-4-neon"),
                cost,
            );
            assert_eq!(res.verdict, expected, "used={used} cost={cost}");
        }

        // Per-provider hard_cap override (0.90) + PinnedFreeze (freeze_cap=0.80 -> effective cap 0.80).
        let mut cfg = BrokerConfig {
            policy: ProviderQuotaPolicy::PinnedFreeze,
            freeze_cap: 0.80,
            ..BrokerConfig::default()
        };
        cfg.provider_hard_caps[Provider::Antigravity as usize] = Some(0.90);
        let reading = ProbeReading {
            windows: vec![agy_window("Gemini · 5h", "Gemini Models", 0.79, None, &["Gemini 4 Neon"])],
            credit_budget_fraction: None,
        };
        let (b, _, _) = bound_broker(cfg, reading, acct);
        let res = b.dispatch_on_source_for_model(
            Provider::Antigravity,
            &Source::Default,
            Some(acct),
            None,
            Some("gemini-4-neon"),
            0.02,
        );
        assert_eq!(res.verdict, AdmissionVerdict::Capped);
        assert!((res.cap - 0.80).abs() < 1e-6);

        // Real non-zero past reset_time marks ReadingStale; normalized None does not.
        let past = DateTime::parse_from_rfc3339("2026-12-01T11:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let stale_reading = ProbeReading {
            windows: vec![agy_window("Gemini · 5h", "Gemini Models", 0.10, Some(past), &["Gemini 4 Neon"])],
            credit_budget_fraction: None,
        };
        let (b_stale, _, _) = bound_broker(BrokerConfig::default(), stale_reading, acct);
        assert_eq!(
            b_stale.dispatch_on_source_for_model(
                Provider::Antigravity,
                &Source::Default,
                Some(acct),
                None,
                Some("gemini-4-neon"),
                0.02,
            ).verdict,
            AdmissionVerdict::ReadingStale
        );

        // status_payload stays under 700 bytes even with multi-group Antigravity readings.
        let payload = serde_json::to_string(&b.status_payload()).unwrap();
        assert!(payload.len() < 700, "status_payload too large: {} bytes", payload.len());
    }

    #[test]
    fn poll_age_out_vs_ttl_expiry_and_claude_model_family_regression() {
        let acct = ProbeAccount::new([11; 32], [12; 32]);
        let reading = ProbeReading {
            windows: vec![
                ScopedUsageWindow {
                    label: "Session".into(),
                    used_fraction: 0.20,
                    resets_at: None,
                    scope: UsageWindowScope::AccountWide,
                    credit_budget_fraction: None,
                    models: Vec::new(),
                },
                agy_window("Opus Week", "Opus", 0.90, None, &[]),
                agy_window("Sonnet Week", "Sonnet", 0.847, None, &[]),
            ],
            credit_budget_fraction: None,
        };
        let (b, clock, shared) = bound_broker(BrokerConfig::default(), reading, acct);

        // Claude ModelFamily regression: Opus is capped, Sonnet fits at 0.847+0.0027, Haiku fits via AccountWide.
        assert_eq!(
            b.dispatch_on_source_for_model(
                Provider::ClaudeCode, &Source::Default, Some(acct), None, Some("claude-opus-5-5"), 0.02
            ).verdict,
            AdmissionVerdict::Capped
        );
        assert_eq!(
            b.dispatch_on_source_for_model(
                Provider::ClaudeCode, &Source::Default, Some(acct), None, Some("claude-sonnet-5-5"), 0.02
            ).verdict,
            AdmissionVerdict::Reserved
        );
        assert_eq!(
            b.dispatch_on_source_for_model(
                Provider::ClaudeCode, &Source::Default, Some(acct), None, Some("claude-haiku-5-5"), 0.02
            ).verdict,
            AdmissionVerdict::Reserved
        );
        // Second Sonnet is capped by the in-flight Sonnet reservation, scaled to the
        // weekly window (0.847 + 0.0027 + 0.0027 > 0.85).
        assert_eq!(
            b.dispatch_on_source_for_model(
                Provider::ClaudeCode, &Source::Default, Some(acct), None, Some("claude-sonnet-5-5"), 0.02
            ).verdict,
            AdmissionVerdict::Capped
        );

        // Poll age-out: after one poll interval (90s) + usable probe, reservation ages out.
        clock.advance(Duration::from_secs(90));
        b.poll_due();
        assert_eq!(
            b.dispatch_on_source_for_model(
                Provider::ClaudeCode, &Source::Default, Some(acct), None, Some("claude-sonnet-5-5"), 0.02
            ).verdict,
            AdmissionVerdict::Reserved
        );

        // Failed probe keeps reservation until TTL (600s) expires.
        *shared.lock().unwrap() = Err(ProbeError::Unavailable("outage".into()));
        clock.advance(Duration::from_secs(90));
        b.poll_due();
        assert!(b.status_payload()["providers"]["claude"]["inflight"].as_f64().unwrap() > 0.0);
        clock.advance(Duration::from_secs(600));
        assert_eq!(b.status_payload()["providers"]["claude"]["inflight"].as_f64(), Some(0.0));
    }

    #[test]
    fn automatic_transfer_quota_and_room_again_at_are_model_scoped() {
        let acct = ProbeAccount::new([13; 32], [14; 32]);
        let soon = DateTime::parse_from_rfc3339("2026-12-01T12:10:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let far = DateTime::parse_from_rfc3339("2026-12-05T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let reading = ProbeReading {
            windows: vec![
                agy_window("Gemini · 5h", "Gemini Models", 0.95, Some(far), &["Gemini 4 Neon"]),
                agy_window("Claude · 5h", "Claude and GPT models", 0.10, Some(soon), &["Claude Sonnet 5.5"]),
            ],
            credit_budget_fraction: None,
        };
        let (b, _, _) = bound_broker(BrokerConfig::default(), reading, acct);
        let short_wait = chrono::TimeDelta::minutes(15);
        assert_eq!(
            b.automatic_transfer_quota_for_model(Provider::Antigravity, Some("claude-sonnet-5-5"), short_wait),
            AutomaticTransferQuota::KeepOwner
        );
        assert_eq!(
            b.automatic_transfer_quota_for_model(Provider::Antigravity, Some("gemini-4-neon"), short_wait),
            AutomaticTransferQuota::ConsiderDestination
        );
        assert!(b.has_bound_headroom_for_model(Provider::Antigravity, &Source::Default, Some("claude-sonnet-5-5"), 0.02));
        assert!(!b.has_bound_headroom_for_model(Provider::Antigravity, &Source::Default, Some("gemini-4-neon"), 0.02));
    }

    #[test]
    fn cold_broker_seeds_verified_claude_rate_limited_cached_reading() {
        let acct = ProbeAccount::new([11; 32], [12; 32]);
        let cached = ProbeReading {
            windows: vec![
                ScopedUsageWindow {
                    label: "Session".into(),
                    used_fraction: 0.12,
                    resets_at: None,
                    scope: UsageWindowScope::AccountWide,
                    credit_budget_fraction: None,
                    models: Vec::new(),
                },
                ScopedUsageWindow {
                    label: "Week".into(),
                    used_fraction: 0.78,
                    resets_at: None,
                    scope: UsageWindowScope::AccountWide,
                    credit_budget_fraction: None,
                    models: Vec::new(),
                },
            ],
            credit_budget_fraction: None,
        };
        let (b, clock, shared) = bound_broker(BrokerConfig::default(), cached.clone(), acct);

        // Simulate a cold broker whose first probe hits 429 while the Claude token
        // gate holds a 120s-old verified reading for the same login generation.
        b.lock_state().providers.remove(&Provider::ClaudeCode);
        *shared.lock().unwrap() = Err(ProbeError::ClaudeUsageRateLimitedCached {
            login_generation: [12; 32],
            reading: cached.clone(),
            account: Some(acct),
            observed_age: Duration::from_secs(120),
        });
        b.poll_source_now(Provider::ClaudeCode, &Source::Default);
        assert_eq!(
            b.probe_outcome(Provider::ClaudeCode).map(|(o, _)| o),
            Some(ProbeOutcome::RateLimited)
        );
        let admitted = b.dispatch_on_account(Provider::ClaudeCode, Some(acct), 0.02);
        assert_eq!(admitted.verdict, AdmissionVerdict::Reserved);
        b.release(admitted.reservation.unwrap());

        // Original 120s age is preserved: aged after 481s more (601s total),
        // when it still admits far below the cap, and stale at an hour old.
        clock.advance(Duration::from_secs(481));
        let aged = b.dispatch_on_account(Provider::ClaudeCode, Some(acct), 0.02);
        assert_eq!(aged.verdict, AdmissionVerdict::Reserved);
        b.release(aged.reservation.unwrap());
        clock.advance(Duration::from_secs(2999));
        assert_eq!(
            b.dispatch_on_account(Provider::ClaudeCode, Some(acct), 0.02).verdict,
            AdmissionVerdict::ReadingStale
        );

        // Mismatched login generation is never seeded onto a cold source.
        b.lock_state().providers.remove(&Provider::ClaudeCode);
        *shared.lock().unwrap() = Err(ProbeError::ClaudeUsageRateLimitedCached {
            login_generation: [99; 32],
            reading: cached,
            account: Some(acct),
            observed_age: Duration::from_secs(60),
        });
        b.poll_source_now(Provider::ClaudeCode, &Source::Default);
        assert_eq!(
            b.dispatch_on_account(Provider::ClaudeCode, Some(acct), 0.02).verdict,
            AdmissionVerdict::ReadingMissing
        );
    }

    #[test]
    fn a_stale_on_arrival_cached_seed_is_dropped_and_keeps_the_fallback() {
        let acct = ProbeAccount::new([11; 32], [12; 32]);
        let cached = ProbeReading {
            windows: vec![ScopedUsageWindow { label: "Session".into(), used_fraction: 0.12, ..Default::default() }],
            credit_budget_fraction: None,
        };
        let (b, _clock, shared) = bound_broker(BrokerConfig::default(), cached.clone(), acct);
        b.lock_state().providers.remove(&Provider::ClaudeCode);
        // Older than the reading's max age on arrival.
        *shared.lock().unwrap() = Err(ProbeError::ClaudeUsageRateLimitedCached {
            login_generation: [12; 32],
            reading: cached,
            account: Some(acct),
            observed_age: Duration::from_secs(3600),
        });
        b.poll_source_now(Provider::ClaudeCode, &Source::Default);
        let state = b.lock_state();
        let entry = state.entry(Provider::ClaudeCode, &Source::Default).unwrap();
        assert!(entry.reading.is_none() && entry.reading_at.is_none());
    }

    #[test]
    fn a_cached_seed_whose_window_already_reset_is_dropped_and_keeps_the_fallback() {
        let acct = ProbeAccount::new([11; 32], [12; 32]);
        let (b, clock, shared) = bound_broker(
            BrokerConfig::default(),
            ProbeReading { windows: vec![window(0.1, None)], credit_budget_fraction: None },
            acct,
        );
        b.lock_state().providers.remove(&Provider::ClaudeCode);
        // Fresh by age, but its window reset before the poll.
        let cached = ProbeReading {
            windows: vec![window(0.12, Some(clock.now() - chrono::TimeDelta::seconds(30)))],
            credit_budget_fraction: None,
        };
        *shared.lock().unwrap() = Err(ProbeError::ClaudeUsageRateLimitedCached {
            login_generation: [12; 32],
            reading: cached,
            account: Some(acct),
            observed_age: Duration::from_secs(60),
        });
        b.poll_source_now(Provider::ClaudeCode, &Source::Default);
        let state = b.lock_state();
        let entry = state.entry(Provider::ClaudeCode, &Source::Default).unwrap();
        assert!(entry.reading.is_none() && entry.reading_at.is_none());
    }
}
