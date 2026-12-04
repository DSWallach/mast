//! AgentAccounts — the Claude Code / Codex / Cursor logins on this device
//! (feature-inventory §3.7 "Agent accounts"; port of zeron's `agent-accounts.ts`).
//!
//! Each provider stores exactly one live login:
//!
//! - **Claude Code** — credentials in `~/.claude/.credentials.json`
//!   (`$CLAUDE_CONFIG_DIR` relocates the dir) or, on macOS, the Keychain item
//!   `Claude Code-credentials`; the account identity (`oauthAccount`, `userID`)
//!   lives in `~/.claude.json`.
//! - **Codex** — `$CODEX_HOME/auth.json` (default `~/.codex`): a ChatGPT OAuth
//!   token set (identity inside the `id_token` JWT) or a raw API key.
//! - **Cursor** — `~/.cursor/sdk/auth.json`: the Cursor SDK's credential store
//!   (`StoredSdkCredentials`) holding the named, expiring user API key its
//!   browser login mints. Deliberately SEPARATE from `cursor-agent login`'s
//!   whole-account session tokens, which zeron never reads.
//!
//! Claude-swap mechanics:
//!
//! 1. **Detect** the live login of each CLI and auto-snapshot it into a slot
//!    under `{data_dir}/agent-accounts/{harness}/{slotId}.json` — the current
//!    session is always backed up before any swap, and refreshed tokens stay
//!    current.
//! 2. **Swap** (`activate`): overwrite the CLI's credential store (and, for
//!    Claude, merge the identity back into `~/.claude.json`) with a saved slot.
//!    Claude's credential blob is overloaded: `claudeAiOauth` is per-account,
//!    but sibling keys such as `mcpOAuth` are machine-shared MCP/plugin tokens.
//!    Activate splices those live shared fields onto the target login so a
//!    switch does not force every MCP server to re-auth.
//! 3. **Add** (`start_login`…): drive an OAuth flow for a NEW account without
//!    touching the live one. Claude uses the public PKCE code flow (paste-code);
//!    Codex spawns `codex login` against a throwaway `CODEX_HOME` and polls
//!    until its loopback callback lands.
//!
//! Usage probes: all three providers expose the rate-limit view their own CLIs render
//! (`/usage` in Claude Code, `/status` in Codex; Cursor's key has no quota view,
//! so the probe exchanges it for a dashboard session and reads the
//! `GetCurrentPeriodUsage` call the Cursor app itself makes). Unlike zeron (fetch on every
//! list, 60s cache), native only hits the network when `force_usage` is set —
//! the default list stays offline-fast and deterministic; the UI passes
//! `forceUsage` on page mount/refresh. Cached results (60s TTL) are served to
//! non-forced lists in between; after that, and after a restart, the last
//! fresh reading up to 30 minutes old.

#![allow(clippy::result_large_err)] // ProbeError is returned by value across the probe/broker APIs; boxing it reshapes every caller

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as BASE64_URL;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use mast_proto::{
    AgentAccount, AgentAccountWarning, AgentAccountsSnapshot, AgentAuthKind, AgentLoginMode,
    AgentLoginPoll, AgentLoginStart, AgentLoginStatus, AgentUsageWindow, HarnessId,
    ScopedUsageWindow, UsageWindowScope,
};

use crate::managed_accounts::ManagedAccounts;
use crate::quota_broker::{ProbeAccount, ProbeError, ProbeReading};
use crate::repos::home_dir;
use crate::{EngineError, new_id, now_ms};

// Claude Code's public OAuth client (the one the CLI itself uses for the manual
// "paste the code" flow — no secret involved, PKCE carries the proof).
const CLAUDE_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const CLAUDE_REDIRECT: &str = "https://console.anthropic.com/oauth/code/callback";
const CLAUDE_SCOPES: &str = "org:create_api_key user:profile user:inference";
const CLAUDE_TOKEN_URL: &str = "https://console.anthropic.com/v1/oauth/token";
const CLAUDE_PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";
const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
/// The Cursor dashboard's current-period usage RPC (Connect-style POST).
const CURSOR_CURRENT_PERIOD_USAGE: &str = "aiserver.v1.DashboardService/GetCurrentPeriodUsage";
const CURSOR_DEFAULT_BACKEND: &str = "https://api2.cursor.sh";

#[cfg(target_os = "macos")]
const KEYCHAIN_SERVICE: &str = "Claude Code-credentials";

/// Claude Code stores these next to `claudeAiOauth` in the same credential
/// blob, but they are machine-shared (MCP server OAuth, plugin secrets) and
/// rotate independently of any account slot. On activate the live copies win.
const CLAUDE_SHARED_CREDENTIAL_KEYS: &[&str] = &[
    "mcpOAuth",
    "mcpOAuthClientConfig",
    "mcpXaaIdp",
    "mcpXaaIdpConfig",
    "pluginSecrets",
];

const USAGE_TTL: Duration = Duration::from_secs(60);
/// Most token generations whose verified pool is remembered.
const QUOTA_ACCOUNT_CACHE: usize = 64;
/// Claude's usage endpoint rate-limits a token that is read often. The
/// broker, forced lists and managed reads share one gate per token: a reading
/// this young is reused instead of asking again.
const CLAUDE_USAGE_MIN_GAP: Duration = Duration::from_secs(60);
/// After a 429 the token is not asked again for this long, doubling per 429.
const CLAUDE_BACKOFF_MIN: Duration = Duration::from_secs(2 * 60);
const CLAUDE_BACKOFF_MAX: Duration = Duration::from_secs(30 * 60);
/// While rate-limited, the last good reading is served up to this age.
const CLAUDE_STALE_LIMIT: Duration = Duration::from_secs(30 * 60);
/// A non-forced list serves the last fresh reading up to this age, from this
/// run or one before it.
const LAST_READING_LIMIT: Duration = Duration::from_secs(30 * 60);
/// Shown when a usage endpoint rejects a token. Managed tokens are never
/// refreshed here: only the CLI refreshes its own home.
const TOKEN_REJECTED: &str = "token expired \u{2014} start a chat on this account to refresh it";
/// An abandoned login flow (dialog dismissed without Cancel) is reaped past this.
const FLOW_TTL: Duration = Duration::from_secs(15 * 60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(8);

/// Filesystem knobs — env-resolved in production ([`AgentAccountsConfig::detect`]),
/// explicit in tests.
#[derive(Debug, Clone)]
pub struct AgentAccountsConfig {
    /// Engine data dir; slots live under `{data_dir}/agent-accounts/`.
    pub data_dir: PathBuf,
    /// Claude config dir (`$CLAUDE_CONFIG_DIR` or `~/.claude`) — holds `.credentials.json`.
    pub claude_config_dir: PathBuf,
    /// Claude identity file (`~/.claude.json`, or `$CLAUDE_CONFIG_DIR/.claude.json`).
    pub claude_config_file: PathBuf,
    /// Codex home (`$CODEX_HOME` or `~/.codex`) — holds `auth.json`.
    pub codex_home: PathBuf,
    /// The Cursor SDK's credential store (`~/.cursor/sdk/auth.json`): the
    /// named, expiring API key minted by its browser login. SEPARATE from
    /// `cursor-agent login`'s session tokens — deliberately never read.
    pub cursor_sdk_auth_file: PathBuf,
}

impl AgentAccountsConfig {
    /// Production resolution: `CLAUDE_CONFIG_DIR` relocates both the Claude config
    /// json and the credentials file; `CODEX_HOME` relocates the Codex auth file.
    pub fn detect(data_dir: &Path) -> Self {
        let env_dir = |name: &str| {
            std::env::var_os(name)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        };
        let claude_dir = env_dir("CLAUDE_CONFIG_DIR");
        let claude_config_file = match &claude_dir {
            Some(dir) => dir.join(".claude.json"),
            None => home_dir().join(".claude.json"),
        };
        Self {
            data_dir: data_dir.to_path_buf(),
            claude_config_dir: claude_dir.unwrap_or_else(|| home_dir().join(".claude")),
            claude_config_file,
            codex_home: env_dir("CODEX_HOME").unwrap_or_else(|| home_dir().join(".codex")),
            cursor_sdk_auth_file: home_dir().join(".cursor").join("sdk").join("auth.json"),
        }
    }

    fn claude_creds_file(&self) -> PathBuf {
        self.claude_config_dir.join(".credentials.json")
    }

    fn codex_auth_file(&self) -> PathBuf {
        self.codex_home.join("auth.json")
    }

    fn root_dir(&self) -> PathBuf {
        self.data_dir.join("agent-accounts")
    }
}

// ── slot storage ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SlotProfile {
    email: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    organization: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plan: Option<String>,
    auth_kind: AgentAuthKind,
}

/// One saved login (`{slotId}.json`), same field surface as zeron's slot files.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Slot {
    id: String,
    harness: HarnessId,
    /// The provider-side identity the slot is keyed by (account uuid/email).
    account_key: String,
    profile: SlotProfile,
    /// Claude: the `.credentials.json`/Keychain payload. Codex: `auth.json`.
    credentials: serde_json::Value,
    /// Claude only: `{oauthAccount, userID}` merged into `~/.claude.json` on swap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    claude_config: Option<serde_json::Value>,
    saved_at: i64,
    /// First time this account was saved — the STABLE sort key, so switching the
    /// active account (which re-snapshots and bumps `saved_at`) never reorders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_at: Option<i64>,
    /// Set once this login was copied into a project account (managed home).
    /// The managed home now owns the refresh token: Mast stops refreshing the
    /// slot and stops offering it for switching. A fresh live snapshot of the
    /// same account (a new login) writes a new slot value and clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    promoted_to: Option<String>,
}

impl Slot {
    fn is_promoted(&self) -> bool {
        self.promoted_to.is_some()
    }
}

/// A slot's login, read for copying into a managed home. Holds secrets: no
/// `Debug`, never logged.
pub struct PromotableSlot {
    pub slot_id: String,
    pub email: String,
    pub credentials: serde_json::Value,
    pub claude_config: Option<serde_json::Value>,
}

/// A live detection result (before it's persisted into a slot).
#[derive(Debug, Clone)]
struct Detected {
    account_key: String,
    profile: SlotProfile,
    /// `None` ⇒ we know a login exists but couldn't read the secret.
    credentials: Option<serde_json::Value>,
    claude_config: Option<serde_json::Value>,
}

// ── login flows ─────────────────────────────────────────────────────────────

enum LoginFlow {
    Claude {
        verifier: String,
        started_at: Instant,
    },
    /// A spawned login child polled to completion: `codex login` against a
    /// throwaway `CODEX_HOME`, or the cursor shim's login mode minting into a
    /// throwaway store file. Either way the LIVE login is never touched;
    /// completion is the credential file appearing under `home`.
    Spawned {
        harness: HarnessId,
        /// The login child; monitored (try_wait) + killable from cancel.
        child: Arc<Mutex<Option<mast_harness::process::Child>>>,
        /// Throwaway credential dir, reclaimed on cancel/completion.
        home: PathBuf,
        started_at: Instant,
        output: Arc<Mutex<String>>,
        /// `Some(code)` once the child exited (`None` code = killed by signal).
        exit: Arc<Mutex<Option<Option<i32>>>>,
    },
    /// a sign-in the engine drives itself (antigravity's acp `authenticate`);
    /// the task reports the browser url and its outcome through `state`.
    Task {
        harness: HarnessId,
        started_at: Instant,
        state: Arc<Mutex<TaskLoginState>>,
        /// aborting drops the sign-in future, which kills its agent child.
        handle: tokio::task::JoinHandle<()>,
    },
}

#[derive(Default)]
struct TaskLoginState {
    url: Option<String>,
    message: Option<String>,
    outcome: Option<Result<(), String>>,
}

impl LoginFlow {
    fn started_at(&self) -> Instant {
        match self {
            LoginFlow::Claude { started_at, .. }
            | LoginFlow::Spawned { started_at, .. }
            | LoginFlow::Task { started_at, .. } => *started_at,
        }
    }
}

// ── service ─────────────────────────────────────────────────────────────────

/// Cached usage probe result: the windows (or a remembered miss) + fetch time.
type CachedUsage = (Option<UsageSnapshot>, Instant);

fn stale_note(age: Duration) -> String {
    format!("usage service rate limited; showing a reading {}s old", age.as_secs())
}

/// A fresh reading as saved to disk, so a restarted engine still has one.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedReading {
    windows: Vec<ScopedUsageWindow>,
    plan_label: Option<String>,
    read_at_ms: i64,
}

fn reading_age(read_at_ms: i64) -> Duration {
    Duration::from_millis(Utc::now().timestamp_millis().saturating_sub(read_at_ms).max(0) as u64)
}

enum ClaudeUsageError {
    RateLimited(String),
    Other(String),
}

impl ClaudeUsageError {
    fn message(self) -> String {
        match self { Self::RateLimited(reason) | Self::Other(reason) => reason }
    }

    fn probe(self, refreshable: bool, token: &str) -> ProbeError {
        match self {
            Self::RateLimited(_) => ProbeError::ClaudeUsageRateLimited(quota_login_generation(token)),
            Self::Other(reason) => rejection(reason, refreshable),
        }
    }
}

#[derive(Default)]
struct ClaudeUsageGate {
    last_good: Option<(UsageSnapshot, Instant)>,
    blocked_until: Option<Instant>,
    backoff: Duration,
}

impl ClaudeUsageGate {
    /// The answer while the endpoint refuses this token: the last good
    /// reading if it is recent enough, else why there is none.
    fn while_limited(&self) -> Result<Option<UsageSnapshot>, ClaudeUsageError> {
        match &self.last_good {
            Some((usage, at)) if at.elapsed() < CLAUDE_STALE_LIMIT => {
                Ok(Some(UsageSnapshot { stale_for: Some(at.elapsed()), ..usage.clone() }))
            }
            _ => {
                let wait = self
                    .blocked_until
                    .map_or(0, |until| until.saturating_duration_since(Instant::now()).as_secs());
                Err(ClaudeUsageError::RateLimited(format!("usage service rate limited; retrying in {wait}s")))
            }
        }
    }
}

/// One live usage probe: rate-limit windows plus the plan label the provider
/// reported alongside them (Codex's usage endpoint carries a live `plan_type`,
/// which supersedes the login-time JWT claim — plan changes show up here
/// without a re-login). Claude's usage endpoint has no plan field.
#[derive(Clone, Debug, Default)]
struct UsageSnapshot {
    /// Every window the provider reported, with the model family it is scoped
    /// to (account-wide for session/week windows). The wire shows these
    /// flattened through [`UsageSnapshot::flat_windows`].
    windows: Vec<ScopedUsageWindow>,
    plan_label: Option<String>,
    /// How old a reading is when served from the Claude gate while
    /// rate-limited, or as the last reading on a non-forced list; `None` for
    /// a live one.
    stale_for: Option<Duration>,
    observed_age: Duration,
}

impl UsageSnapshot {
    /// A snapshot whose windows all apply to the whole account.
    fn account_wide(windows: Vec<AgentUsageWindow>, plan_label: Option<String>) -> Self {
        Self {
            windows: windows
                .into_iter()
                .map(|w| ScopedUsageWindow {
                    label: w.label,
                    used_fraction: w.used_fraction,
                    resets_at: w.resets_at,
                    scope: UsageWindowScope::AccountWide,
                    credit_budget_fraction: None,
                    models: Vec::new(),
                })
                .collect(),
            plan_label,
            stale_for: None,
            observed_age: Duration::ZERO,
        }
    }

    /// The flat windows the accounts UI renders: scoped windows keep their
    /// own label ("Opus Week"), so no information is lost.
    fn flat_windows(&self) -> Vec<AgentUsageWindow> {
        self.windows
            .iter()
            .map(|w| AgentUsageWindow {
                label: w.label.clone(),
                used_fraction: w.used_fraction,
                resets_at: w.resets_at,
            })
            .collect()
    }
}

struct Inner {
    #[cfg(test)]
    keychain_lookup_result: Mutex<Option<Option<i32>>>,
    config: AgentAccountsConfig,
    sign_in_cache: Mutex<HashMap<HarnessId, (LocalSignInStatus, Instant)>>,
    sign_in_generation: std::sync::atomic::AtomicU64,
    http: reqwest::Client,
    flows: Mutex<HashMap<String, LoginFlow>>,
    /// `"{harness}:{accountKey}"` → cached usage windows.
    usage_cache: Mutex<HashMap<String, CachedUsage>>,
    /// Why a managed account's last probe found nothing (same keys as the cache).
    usage_notes: Mutex<HashMap<String, String>>,
    /// Usage endpoints; tests point these at a local fake.
    usage_urls: Mutex<(String, String)>,
    /// Profile-verified pool per token generation, so the Default login and
    /// each managed login keep their own entry. Bounded by [`QUOTA_ACCOUNT_CACHE`].
    claude_quota_account: Mutex<HashMap<[u8; 32], ProbeAccount>>,
    /// Claude access token → its last good usage reading and 429 back-off.
    claude_usage_gates: Mutex<HashMap<String, ClaudeUsageGate>>,
    /// `"{harness}:{accountKey}"` → the last fresh forced reading, mirrored
    /// in [`AgentAccounts::last_readings_file`].
    last_readings: Mutex<HashMap<String, SavedReading>>,
    /// Slots with a token refresh in flight — a second refresh of the same
    /// (commonly single-use) refresh token would revoke the family.
    inflight_refreshes: Mutex<std::collections::HashSet<String>>,
    /// Account keys of the live logins as of the last `list` (None = never
    /// listed). Promotion consults this instead of reading the live login.
    last_active: Mutex<Option<HashMap<HarnessId, String>>>,
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone)]
pub struct AgentAccounts {
    inner: Arc<Inner>,
}

/// Presence of local sign-in material, without validating it over the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalSignInStatus {
    SignedIn,
    SignedOut,
    Unknown,
}

pub fn inspect_sign_in_file(path: &Path, pointer: &str, alternative: Option<&str>) -> LocalSignInStatus {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return LocalSignInStatus::SignedOut,
        Err(_) => return LocalSignInStatus::Unknown,
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return LocalSignInStatus::Unknown;
    };
    let present = |path| value.pointer(path).and_then(|v| v.as_str()).is_some_and(|s| !s.trim().is_empty());
    if present(pointer) || alternative.is_some_and(present) {
        LocalSignInStatus::SignedIn
    } else {
        LocalSignInStatus::SignedOut
    }
}

impl AgentAccounts {
    pub fn new(mut config: AgentAccountsConfig) -> Self {
        let fake_usage = crate::driver_hooks::fake_usage();
        if let Some(fake) = &fake_usage {
            config.claude_config_dir = fake.sign_ins.join("claude");
            config.claude_config_file = config.claude_config_dir.join(".claude.json");
            config.codex_home = fake.sign_ins.join("codex");
            config.cursor_sdk_auth_file = fake.sign_ins.join("cursor.json");
        }
        let usage_urls = fake_usage.as_ref().map_or_else(
            || (CLAUDE_USAGE_URL.to_string(), CODEX_USAGE_URL.to_string()),
            |fake| (format!("{}/claude", fake.url), format!("{}/codex", fake.url)),
        );
        // Startup sweep: a previous process that crashed mid-login leaves
        // `.login-<uuid>` throwaway CODEX_HOME dirs — each may hold live OAuth
        // tokens — with no owner to clean them. Reclaim them at boot.
        let root = config.root_dir();
        if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with(".login-") {
                    let _ = std::fs::remove_dir_all(entry.path());
                }
            }
        }
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let last_readings = std::fs::read(config.root_dir().join("last-usage.json"))
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default();
        Self {
            inner: Arc::new(Inner {
                config,
                sign_in_cache: Mutex::new(HashMap::new()),
                sign_in_generation: std::sync::atomic::AtomicU64::new(0),
                http,
                flows: Mutex::new(HashMap::new()),
                usage_cache: Mutex::new(HashMap::new()),
                usage_notes: Mutex::new(HashMap::new()),
                usage_urls: Mutex::new(usage_urls),
                claude_quota_account: Mutex::new(HashMap::new()),
                claude_usage_gates: Mutex::new(HashMap::new()),
                #[cfg(test)]
                keychain_lookup_result: Mutex::new(None),
                last_readings: Mutex::new(last_readings),
                inflight_refreshes: Mutex::new(std::collections::HashSet::new()),
                last_active: Mutex::new(None),
            }),
        }
    }

    /// Inspect the configured local home. Errors and unsupported harnesses are unknown.
    pub async fn local_sign_in_status(&self, harness: HarnessId) -> LocalSignInStatus {
        let generation = self.inner.sign_in_generation.load(std::sync::atomic::Ordering::Acquire);
        if let Some((status, checked)) = lock(&self.inner.sign_in_cache).get(&harness).copied()
            && checked.elapsed() < Duration::from_secs(30)
        {
            return status;
        }
        let status = match harness {
            HarnessId::Codex => inspect_sign_in_file(&self.inner.config.codex_auth_file(), "/tokens/id_token", Some("/OPENAI_API_KEY")),
            HarnessId::ClaudeCode => {
                let identity = inspect_sign_in_file(&self.inner.config.claude_config_file, "/oauthAccount/emailAddress", None);
                if identity != LocalSignInStatus::SignedIn {
                    identity
                } else {
                    let credentials = inspect_sign_in_file(&self.inner.config.claude_creds_file(), "/claudeAiOauth/accessToken", None);
                    #[cfg(target_os = "macos")]
                    if credentials == LocalSignInStatus::SignedOut {
                        keychain::credential_presence().await
                    } else { credentials }
                    #[cfg(not(target_os = "macos"))]
                    credentials
                }
            }
            HarnessId::Antigravity => {
                if mast_harness::antigravity_cli_path().is_some() {
                    if detect_antigravity_email().is_some()
                        || mast_harness::antigravity_home()
                            .map(|h| h.join("antigravity-cli").exists())
                            .unwrap_or(false)
                    {
                        LocalSignInStatus::SignedIn
                    } else {
                        LocalSignInStatus::SignedOut
                    }
                } else {
                    LocalSignInStatus::SignedOut
                }
            }
            _ => LocalSignInStatus::Unknown,
        };
        let mut cache = lock(&self.inner.sign_in_cache);
        if self.inner.sign_in_generation.load(std::sync::atomic::Ordering::Acquire) != generation {
            return LocalSignInStatus::Unknown;
        }
        cache.insert(harness, (status, Instant::now()));
        status
    }

    pub fn invalidate_local_sign_in_status(&self) {
        let mut cache = lock(&self.inner.sign_in_cache);
        self.inner.sign_in_generation.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        cache.clear();
    }

    /// Point the Claude and Codex usage probes at other endpoints (fakes).
    pub fn set_usage_urls(&self, claude: &str, codex: &str) {
        *lock(&self.inner.usage_urls) = (claude.to_string(), codex.to_string());
    }

    // ── list ────────────────────────────────────────────────────────────────

    /// Detect both CLIs, auto-snapshot the live logins, and assemble the view.
    pub async fn list(&self, force_usage: bool) -> Result<AgentAccountsSnapshot, EngineError> {
        if force_usage {
            lock(&self.inner.usage_cache).clear();
        }
        let mut warnings: Vec<AgentAccountWarning> = Vec::new();
        let mut active_keys: HashMap<HarnessId, String> = HashMap::new();
        let mut unreadable: HashMap<HarnessId, Detected> = HashMap::new();

        let (claude, claude_warning) = self.detect_claude().await;
        if let Some(message) = claude_warning {
            warnings.push(AgentAccountWarning {
                harness: HarnessId::ClaudeCode,
                message,
            });
        }
        if let Some(detected) = claude {
            active_keys.insert(HarnessId::ClaudeCode, detected.account_key.clone());
            if detected.credentials.is_some() {
                self.snapshot_detected(HarnessId::ClaudeCode, &detected)?;
            } else {
                unreadable.insert(HarnessId::ClaudeCode, detected);
            }
        }
        if let Some(detected) = self.detect_codex() {
            active_keys.insert(HarnessId::Codex, detected.account_key.clone());
            self.snapshot_detected(HarnessId::Codex, &detected)?;
        }
        if let Some(detected) = self.detect_cursor() {
            active_keys.insert(HarnessId::Cursor, detected.account_key.clone());
            self.snapshot_detected(HarnessId::Cursor, &detected)?;
            // The SDK's minted keys expire (90-day default) — an expired live
            // key fails every run with an auth error, so say so up front.
            if !self.cursor_live_usable() {
                warnings.push(AgentAccountWarning {
                    harness: HarnessId::Cursor,
                    message: "The connected Cursor login's API key has expired — connect again."
                        .into(),
                });
            }
        }
        if let Some(detected) = self.detect_antigravity() {
            active_keys.insert(HarnessId::Antigravity, detected.account_key.clone());
            self.snapshot_detected(HarnessId::Antigravity, &detected)?;
        }

        *lock(&self.inner.last_active) = Some(active_keys.clone());

        // Stable presentation order: provider, then slot creation order (never
        // active-first — switching must not reshuffle the cards).
        let mut accounts: Vec<AgentAccount> = Vec::new();
        for harness in [
            HarnessId::ClaudeCode,
            HarnessId::Codex,
            HarnessId::Cursor,
            HarnessId::Antigravity,
        ] {
            let active_key = active_keys.get(&harness).cloned();
            let slots = self.read_slots(harness);
            for slot in &slots {
                let active = active_key.as_deref() == Some(slot.account_key.as_str());
                let usage = self.usage_for(harness, slot, active, force_usage).await;
                // Also when a stale reading was served: say how old it is.
                if let Some(note) = lock(&self.inner.usage_notes)
                        .get(&format!("{}:{}", harness_slug(harness), slot.account_key))
                {
                    warnings.push(AgentAccountWarning {
                        harness,
                        message: format!("{}: usage unavailable: {note}", slot.profile.email),
                    });
                }
                accounts.push(AgentAccount {
                    id: slot.id.clone(),
                    harness,
                    email: Some(slot.profile.email.clone()),
                    // A live plan from the usage probe (Codex `plan_type`)
                    // supersedes the login-time snapshot; fall back to the
                    // snapshot when the probe wasn't forced or failed.
                    plan_label: usage
                        .as_ref()
                        .and_then(|usage| usage.plan_label.clone())
                        .or_else(|| slot.profile.plan.clone()),
                    active,
                    usage_windows: usage.map(|usage| usage.flat_windows()).unwrap_or_default(),
                    display_name: slot.profile.display_name.clone(),
                    organization: slot.profile.organization.clone(),
                    auth_kind: Some(slot.profile.auth_kind),
                    switchable: !slot.is_promoted() || active,
                    saved_at: Some(slot.saved_at),
                    promoted: slot.is_promoted(),
                });
            }
            // A live login whose credentials we couldn't read has no slot — still
            // show it (active, but not re-activatable until the Keychain relents).
            if let Some(u) = unreadable.get(&harness)
                && !slots.iter().any(|s| s.account_key == u.account_key)
            {
                accounts.push(AgentAccount {
                    id: slot_id_for(harness, &u.account_key),
                    harness,
                    email: Some(u.profile.email.clone()),
                    plan_label: u.profile.plan.clone(),
                    active: true,
                    usage_windows: Vec::new(),
                    display_name: u.profile.display_name.clone(),
                    organization: u.profile.organization.clone(),
                    auth_kind: Some(u.profile.auth_kind),
                    switchable: false,
                    saved_at: None,
                    promoted: false,
                });
            }
        }
        Ok(AgentAccountsSnapshot { accounts, warnings })
    }

    // ── swap ────────────────────────────────────────────────────────────────

    /// Swap the CLI's live login to a saved slot. Detection runs first, so the
    /// CURRENT login is snapshotted into its slot before being overwritten (the
    /// claude-swap trick — a swap never strands the session it replaces).
    pub async fn activate(
        &self,
        harness: HarnessId,
        account_id: &str,
    ) -> Result<AgentAccountsSnapshot, EngineError> {
        self.list(false).await?;
        let slot = self
            .read_slots(harness)
            .into_iter()
            .find(|s| s.id == account_id)
            .ok_or_else(|| {
                EngineError::Other(
                    "That saved login no longer exists — refresh and try again.".into(),
                )
            })?;
        if slot.is_promoted() {
            return Err(EngineError::Other(
                "That login now belongs to a project account — switching to it here would put \
                 one sign-in in two places. Add it again to use it globally."
                    .into(),
            ));
        }
        match harness {
            HarnessId::ClaudeCode => self.activate_claude(&slot).await?,
            HarnessId::Codex => self.activate_codex(&slot)?,
            HarnessId::Cursor => self.write_cursor_auth(&slot.credentials)?,
            other => {
                return Err(EngineError::Other(format!(
                    "agent accounts are not supported for {other:?}"
                )));
            }
        }
        self.invalidate_local_sign_in_status();
        self.list(false).await
    }

    async fn activate_claude(&self, slot: &Slot) -> Result<(), EngineError> {
        // Slot owns the account login; live owns MCP/plugin OAuth that lives in
        // the same blob. A wholesale replace would restore stale (or empty)
        // mcpOAuth from the target snapshot and force every MCP to re-auth.
        let (live, _) = self.read_claude_credentials().await;
        let credentials = compose_claude_credentials(&slot.credentials, live.as_ref());
        self.write_claude_credentials(&credentials).await?;
        // Merge the identity back into ~/.claude.json — everything else (caches,
        // project history, onboarding flags, mcpServers) is left untouched, which
        // is all Claude Code needs to treat this as a fresh login.
        //
        // GUARD the merge: a parse failure on an EXISTING file means "don't touch
        // it", not "start fresh" — writing only our identity fields would destroy
        // the user's entire Claude config. Only a missing file may start from {}.
        let file = &self.inner.config.claude_config_file;
        let cfg = read_json(file);
        if cfg.is_none() && file.exists() {
            return Err(EngineError::Other(
                "~/.claude.json exists but could not be parsed — not switching to avoid wiping \
                 it. Fix or remove the file and try again."
                    .into(),
            ));
        }
        let mut merged = cfg.unwrap_or_else(|| serde_json::json!({}));
        let map = merged.as_object_mut().ok_or_else(|| {
            EngineError::Other("~/.claude.json is not a JSON object — not switching.".into())
        })?;
        let (oauth_account, user_id) = match &slot.claude_config {
            Some(cc) => (cc.get("oauthAccount").cloned(), cc.get("userID").cloned()),
            None => (None, None),
        };
        map.insert(
            "oauthAccount".into(),
            oauth_account.unwrap_or_else(|| {
                serde_json::json!({
                    "accountUuid": slot.account_key,
                    "emailAddress": slot.profile.email,
                    "organizationName": slot.profile.organization,
                    "displayName": slot.profile.display_name,
                })
            }),
        );
        match user_id.filter(|v| v.is_string()) {
            Some(user_id) => {
                map.insert("userID".into(), user_id);
            }
            None => {
                map.remove("userID");
            }
        }
        // Atomic: Claude Code rewrites this file frequently — a torn write from
        // our side must never be readable as "empty config".
        write_file_atomic(file, merged.to_string().as_bytes(), false)
    }

    fn activate_codex(&self, slot: &Slot) -> Result<(), EngineError> {
        std::fs::create_dir_all(&self.inner.config.codex_home)?;
        let json = serde_json::to_string_pretty(&slot.credentials)
            .map_err(|e| EngineError::Other(format!("serialize codex auth: {e}")))?;
        write_file_atomic(&self.inner.config.codex_auth_file(), json.as_bytes(), true)
    }

    // ── promote a saved login into a project account ────────────────────────

    /// Saved logins offered to the project picker, read from Mast's own slot
    /// files and the last `list` result — never from the live login. Promoted
    /// slots are omitted.
    pub fn saved_options(&self) -> Vec<mast_proto::SavedAccountOption> {
        let active = lock(&self.inner.last_active).clone().unwrap_or_default();
        [HarnessId::ClaudeCode, HarnessId::Codex]
            .into_iter()
            .flat_map(|harness| {
                let live = active.get(&harness).cloned();
                self.read_slots(harness)
                    .into_iter()
                    .filter(|s| !s.is_promoted() && s.profile.auth_kind == AgentAuthKind::Oauth)
                    .map(move |s| mast_proto::SavedAccountOption {
                        active: live.as_deref() == Some(s.account_key.as_str()),
                        id: s.id,
                        harness,
                        email: Some(s.profile.email),
                        plan_label: s.profile.plan,
                    })
            })
            .collect()
    }

    /// Read a slot for promotion. Refuses the live Default login (one refresh
    /// token must never live in two homes), an already-promoted slot, and any
    /// state where the live login is unknown.
    pub fn export_for_promotion(
        &self,
        harness: HarnessId,
        slot_id: &str,
    ) -> Result<PromotableSlot, EngineError> {
        if slot_id.len() != 16 || !slot_id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(EngineError::Other("Unknown saved account.".into()));
        }
        let slot = self
            .read_slots(harness)
            .into_iter()
            .find(|s| s.id == slot_id)
            .ok_or_else(|| EngineError::Other("That saved login no longer exists.".into()))?;
        if slot.is_promoted() {
            return Err(EngineError::Other(
                "That login is already used by a project account.".into(),
            ));
        }
        if slot.profile.auth_kind != AgentAuthKind::Oauth {
            return Err(EngineError::Other(
                "Only signed-in accounts can be used for a project.".into(),
            ));
        }
        let active = lock(&self.inner.last_active).clone().ok_or_else(|| {
            EngineError::Other(
                "Open Settings → Accounts once so Mast can tell which login is your Default, \
                 then try again."
                    .into(),
            )
        })?;
        if active.get(&harness).map(String::as_str) == Some(slot.account_key.as_str()) {
            return Err(EngineError::Other(
                "This is your Default login. Using it in a project too would share one sign-in \
                 between two homes and one could be signed out when it refreshes. Use Add \
                 account to sign in separately."
                    .into(),
            ));
        }
        Ok(PromotableSlot {
            slot_id: slot.id,
            email: slot.profile.email,
            credentials: slot.credentials,
            claude_config: slot.claude_config,
        })
    }

    /// Record that the slot's login moved into managed account `account_id`.
    pub fn mark_promoted(
        &self,
        harness: HarnessId,
        slot_id: &str,
        account_id: &str,
    ) -> Result<(), EngineError> {
        let mut slot = self
            .read_slots(harness)
            .into_iter()
            .find(|s| s.id == slot_id)
            .ok_or_else(|| EngineError::Other("That saved login no longer exists.".into()))?;
        slot.promoted_to = Some(account_id.to_string());
        self.write_slot(&slot)
    }

    // ── forget ──────────────────────────────────────────────────────────────

    pub async fn forget(
        &self,
        harness: HarnessId,
        account_id: &str,
    ) -> Result<AgentAccountsSnapshot, EngineError> {
        // Reject anything that isn't a slot id (16 lowercase hex) BEFORE touching
        // the filesystem: `account_id` is a raw RPC string that becomes a path,
        // so a crafted id (`../../…`) must never reach `remove_file`.
        if account_id.len() != 16
            || !account_id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(EngineError::Other("Unknown account.".into()));
        }
        let snapshot = self.list(false).await?;
        let active = snapshot
            .accounts
            .iter()
            .any(|a| a.harness == harness && a.id == account_id && a.active);
        if active {
            return Err(EngineError::Other(
                "That's the live login — switch to another account first (it would just be \
                 re-detected)."
                    .into(),
            ));
        }
        let file = self.slots_dir(harness)?.join(format!("{account_id}.json"));
        if file.exists() {
            std::fs::remove_file(&file)?;
        }
        self.list(false).await
    }

    // ── add-account OAuth flows ─────────────────────────────────────────────

    pub async fn start_login(&self, harness: HarnessId) -> Result<AgentLoginStart, EngineError> {
        self.sweep_flows();
        match harness {
            HarnessId::ClaudeCode => Ok(self.start_claude_login()),
            HarnessId::Codex => self.start_codex_login().await,
            HarnessId::Cursor => self.start_cursor_login().await,
            HarnessId::Antigravity => Ok(self.start_antigravity_login()),
            other => Err(EngineError::Other(format!(
                "agent logins are not supported for {other:?}"
            ))),
        }
    }

    fn start_claude_login(&self) -> AgentLoginStart {
        let login_id = new_id();
        // PKCE: 32 random bytes (two v4 uuids) as the verifier, S256 challenge.
        let raw: Vec<u8> = uuid::Uuid::new_v4()
            .as_bytes()
            .iter()
            .chain(uuid::Uuid::new_v4().as_bytes())
            .copied()
            .collect();
        let verifier = BASE64_URL.encode(&raw);
        let challenge = BASE64_URL.encode(Sha256::digest(verifier.as_bytes()));
        let url = format!(
            "https://claude.ai/oauth/authorize?code=true&client_id={CLAUDE_CLIENT_ID}\
             &response_type=code&redirect_uri={}&scope={}&code_challenge={challenge}\
             &code_challenge_method=S256&state={verifier}",
            urlencode(CLAUDE_REDIRECT),
            urlencode(CLAUDE_SCOPES),
        );
        lock(&self.inner.flows).insert(
            login_id.clone(),
            LoginFlow::Claude {
                verifier,
                started_at: Instant::now(),
            },
        );
        AgentLoginStart {
            login_id,
            url,
            mode: AgentLoginMode::PasteCode,
        }
    }

    /// Supersede — and reap — any pending spawned flow for `harness` (codex:
    /// `codex login` binds a fixed loopback OAuth port, so a lingering flow
    /// makes every retry exit on EADDRINUSE; cursor: one flow is simply the
    /// sane state).
    fn reap_spawned_flows(&self, harness: HarnessId) {
        let stale: Vec<String> = lock(&self.inner.flows)
            .iter()
            .filter(|(_, f)| {
                matches!(
                    f,
                    LoginFlow::Spawned { harness: h, .. } | LoginFlow::Task { harness: h, .. }
                        if *h == harness
                )
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            self.cancel_login(&id);
        }
    }

    async fn start_codex_login(&self) -> Result<AgentLoginStart, EngineError> {
        self.reap_spawned_flows(HarnessId::Codex);
        let login_id = new_id();
        // A throwaway CODEX_HOME isolates the new login completely — the live
        // ~/.codex session is never touched until the user explicitly switches.
        let home = self
            .inner
            .config
            .root_dir()
            .join(format!(".login-{login_id}"));
        std::fs::create_dir_all(&home)?;
        // Resolve through the harness itself (`CODEX_EXECUTABLE`, PATH, the
        // login-shell snapshot, install dirs) and compose the same child PATH a
        // chat run gets, so account login never diverges from what the harness
        // can launch.
        let mut command = match mast_harness::codex::login_command(&home) {
            Ok(command) => command,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&home);
                return Err(EngineError::Other(match err {
                    mast_harness::HarnessError::NotInstalled(hint) => {
                        format!(
                            "The `codex` CLI was not found on this device — install it first. ({hint})"
                        )
                    }
                    other => format!("Could not resolve the codex CLI for login: {other}"),
                }));
            }
        };
        command
            .stdin(mast_harness::process::Stdio::null())
            .stdout(mast_harness::process::Stdio::piped())
            .stderr(mast_harness::process::Stdio::piped());
        // The CLI opens the authorization tab itself (via the `webbrowser`
        // crate) AND the app opens the page when this start reply lands —
        // users got TWO identical auth.openai.com tabs. `webbrowser` prefers
        // $BROWSER over xdg-open, so a no-op script there keeps the CLI's
        // open quiet; a failed open is advisory to `codex login` (it prints
        // the URL and keeps serving the loopback callback either way).
        #[cfg(unix)]
        if let Some(noop_browser) = ensure_noop_browser(&self.inner.config.root_dir()) {
            command.env("BROWSER", noop_browser);
        }
        let child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&home);
                return Err(EngineError::Other(
                    if err.kind() == std::io::ErrorKind::NotFound {
                        "The `codex` CLI was not found on this device — install it first.".into()
                    } else {
                        format!("Could not start codex login: {err}")
                    },
                ));
            }
        };

        // codex prints the authorize URL (to stderr as of 0.142 — scan both
        // streams); grab it so the app can open the single authorization tab
        // (the CLI's own browser-open is suppressed via BROWSER above).
        let (child, output, exit) = wire_login_child(child);
        lock(&self.inner.flows).insert(
            login_id.clone(),
            LoginFlow::Spawned {
                harness: HarnessId::Codex,
                child,
                home,
                started_at: Instant::now(),
                output: output.clone(),
                exit: exit.clone(),
            },
        );
        let url = await_login_url(&output, &exit, scan_openai_url).await;
        Ok(AgentLoginStart {
            login_id,
            url,
            mode: AgentLoginMode::Browser,
        })
    }

    /// antigravity: the acp server's own google sign-in, run when the agent is
    /// turned on rather than mid-chat. the start replies at once because a
    /// first sign-in downloads a large server; polls carry the browser url
    /// once the server prints it.
    fn start_antigravity_login(&self) -> AgentLoginStart {
        self.reap_spawned_flows(HarnessId::Antigravity);
        let login_id = new_id();
        let state = Arc::new(Mutex::new(TaskLoginState::default()));
        let browser = {
            let root = self.inner.config.root_dir();
            std::fs::create_dir_all(&root)
                .ok()
                .and_then(|()| ensure_noop_browser(&root))
        };
        let task_state = state.clone();
        let handle = tokio::spawn(async move {
            let progress_state = task_state.clone();
            let outcome = mast_harness::AcpHarness::antigravity()
                .sign_in(browser, move |progress| {
                    let mut state = lock(&progress_state);
                    match progress {
                        mast_harness::acp::SignInProgress::OpenBrowser(url) => {
                            state.message = Some("Finish signing in in your browser.".into());
                            state.url = Some(url);
                        }
                    }
                })
                .await;
            lock(&task_state).outcome = Some(outcome.map_err(|e| e.to_string()));
        });
        lock(&self.inner.flows).insert(
            login_id.clone(),
            LoginFlow::Task {
                harness: HarnessId::Antigravity,
                started_at: Instant::now(),
                state,
                handle,
            },
        );
        AgentLoginStart {
            login_id,
            url: String::new(),
            mode: AgentLoginMode::Browser,
        }
    }

    /// Cursor: the SDK's own PKCE browser flow, driven through the zeron shim
    /// in login mode. The minted key lands in a throwaway store file (never
    /// the live `~/.cursor/sdk/auth.json`), then snapshots into a slot on
    /// poll — mirroring codex's throwaway `CODEX_HOME`.
    async fn start_cursor_login(&self) -> Result<AgentLoginStart, EngineError> {
        self.reap_spawned_flows(HarnessId::Cursor);
        let login_id = new_id();
        let home = self
            .inner
            .config
            .root_dir()
            .join(format!(".login-{login_id}"));
        std::fs::create_dir_all(&home)?;
        let mut cmd = mast_harness::cursor::login_command(&home.join("auth.json"))
            .await
            .map_err(|e| {
                let _ = std::fs::remove_dir_all(&home);
                EngineError::Other(format!("Could not start the Cursor login: {e}"))
            })?;
        cmd.stdin(mast_harness::process::Stdio::null())
            .stdout(mast_harness::process::Stdio::piped())
            .stderr(mast_harness::process::Stdio::piped());
        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&home);
                return Err(EngineError::Other(format!(
                    "Could not start the Cursor login: {err}"
                )));
            }
        };
        let (child, output, exit) = wire_login_child(child);
        lock(&self.inner.flows).insert(
            login_id.clone(),
            LoginFlow::Spawned {
                harness: HarnessId::Cursor,
                child,
                home,
                started_at: Instant::now(),
                output: output.clone(),
                exit: exit.clone(),
            },
        );
        let url = await_login_url(&output, &exit, scan_cursor_url).await;
        Ok(AgentLoginStart {
            login_id,
            url,
            mode: AgentLoginMode::Browser,
        })
    }

    /// Exchange the pasted `code#state` for tokens and save the account as a slot
    /// (the live login is untouched — switching is an explicit, separate act).
    pub async fn complete_login(
        &self,
        login_id: &str,
        code: &str,
    ) -> Result<AgentAccountsSnapshot, EngineError> {
        let verifier = match lock(&self.inner.flows).get(login_id) {
            Some(LoginFlow::Claude { verifier, .. }) => verifier.clone(),
            _ => {
                return Err(EngineError::Other(
                    "This sign-in attempt expired — start again.".into(),
                ));
            }
        };
        let (auth_code, state) = match code.trim().split_once('#') {
            Some((c, s)) => (c.to_string(), s.to_string()),
            None => (code.trim().to_string(), verifier.clone()),
        };
        if auth_code.is_empty() {
            return Err(EngineError::Other(
                "That code looks empty — paste the whole code.".into(),
            ));
        }
        let token = self
            .inner
            .http
            .post(CLAUDE_TOKEN_URL)
            .json(&serde_json::json!({
                "grant_type": "authorization_code",
                "code": auth_code,
                "state": state,
                "client_id": CLAUDE_CLIENT_ID,
                "redirect_uri": CLAUDE_REDIRECT,
                "code_verifier": verifier,
            }))
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| EngineError::Other(format!("token exchange failed: {e}")))?;
        if !token.status().is_success() {
            let status = token.status();
            let body = token.text().await.unwrap_or_default();
            let excerpt: String = body.chars().take(200).collect();
            return Err(EngineError::Other(format!(
                "Anthropic rejected the code ({status}): {excerpt}"
            )));
        }
        let token: serde_json::Value = token
            .json()
            .await
            .map_err(|e| EngineError::Other(format!("token exchange returned junk: {e}")))?;

        let access_token = str_field(&token, "access_token");
        let refresh_token = str_field(&token, "refresh_token");
        let expires_in = token
            .get("expires_in")
            .and_then(|v| v.as_i64())
            .unwrap_or(3600);
        let (Some(access_token), Some(refresh_token)) = (access_token, refresh_token) else {
            return Err(EngineError::Other(
                "Anthropic returned no usable tokens — try signing in again.".into(),
            ));
        };

        // Best-effort profile fetch — fills in the plan/org the way Claude Code does.
        let profile: Option<serde_json::Value> = match self
            .inner
            .http
            .get(CLAUDE_PROFILE_URL)
            .bearer_auth(&access_token)
            .header("anthropic-beta", "oauth-2025-04-20")
            .send()
            .await
        {
            Ok(res) if res.status().is_success() => res.json().await.ok(),
            _ => None,
        };
        let empty = serde_json::json!({});
        let p_account = profile
            .as_ref()
            .and_then(|p| p.get("account"))
            .unwrap_or(&empty);
        let p_org = profile
            .as_ref()
            .and_then(|p| p.get("organization"))
            .unwrap_or(&empty);
        let t_account = token.get("account").unwrap_or(&empty);
        let t_org = token.get("organization").unwrap_or(&empty);

        let email = str_field(p_account, "email_address")
            .or_else(|| str_field(t_account, "email_address"))
            .ok_or_else(|| {
                EngineError::Other("Could not identify the signed-in account.".into())
            })?;
        let account_uuid = str_field(p_account, "uuid")
            .or_else(|| str_field(t_account, "uuid"))
            .unwrap_or_else(|| email.clone());
        let org_name = str_field(p_org, "name").or_else(|| str_field(t_org, "name"));
        let org_type = str_field(p_org, "organization_type");
        let rate_tier = str_field(p_org, "rate_limit_tier");
        let display_name =
            str_field(p_account, "display_name").or_else(|| str_field(p_account, "full_name"));
        let subscription_type = match org_type.as_deref() {
            Some("claude_max") => Some("max"),
            Some("claude_pro") => Some("pro"),
            Some("claude_team") => Some("team"),
            Some("claude_enterprise") => Some("enterprise"),
            _ => None,
        };

        let scopes: Vec<String> = str_field(&token, "scope")
            .unwrap_or_else(|| CLAUDE_SCOPES.to_string())
            .split(' ')
            .map(str::to_string)
            .collect();
        let mut oauth = serde_json::json!({
            "accessToken": access_token,
            "refreshToken": refresh_token,
            "expiresAt": now_ms() + expires_in * 1000,
            "scopes": scopes,
        });
        if let (Some(sub), Some(map)) = (subscription_type, oauth.as_object_mut()) {
            map.insert("subscriptionType".into(), serde_json::json!(sub));
        }
        let mut oauth_account = serde_json::json!({
            "accountUuid": account_uuid,
            "emailAddress": email,
            "organizationUuid": str_field(p_org, "uuid").or_else(|| str_field(t_org, "uuid")),
            "organizationName": org_name,
            "displayName": display_name,
        });
        if let Some(map) = oauth_account.as_object_mut() {
            if let Some(t) = &org_type {
                map.insert("organizationType".into(), serde_json::json!(t));
            }
            if let Some(t) = &rate_tier {
                map.insert("organizationRateLimitTier".into(), serde_json::json!(t));
            }
        }

        let slot = Slot {
            id: slot_id_for(HarnessId::ClaudeCode, &account_uuid),
            harness: HarnessId::ClaudeCode,
            account_key: account_uuid.clone(),
            profile: SlotProfile {
                email,
                display_name,
                organization: org_name,
                plan: claude_plan(org_type.as_deref(), rate_tier.as_deref()),
                auth_kind: AgentAuthKind::Oauth,
            },
            credentials: serde_json::json!({ "claudeAiOauth": oauth }),
            claude_config: Some(serde_json::json!({ "oauthAccount": oauth_account })),
            saved_at: now_ms(),
            created_at: None,
            promoted_to: None,
        };
        self.save_claude_login(&slot).await?;
        lock(&self.inner.flows).remove(login_id);
        self.invalidate_local_sign_in_status();
        self.list(false).await
    }

    /// Reauthentication of the active account must update the live login first:
    /// the next list snapshots live credentials into the matching slot.
    async fn save_claude_login(&self, slot: &Slot) -> Result<(), EngineError> {
        let (active, warning) = self.detect_claude().await;
        if let Some(active) = active.filter(|active| active.account_key == slot.account_key) {
            let live = active.credentials.ok_or_else(|| {
                EngineError::Other(warning.unwrap_or_else(||
                    "Cannot read the active Claude credentials; sign-in was not applied.".into()))
            })?;
            let oauth = slot.credentials.get("claudeAiOauth").cloned().ok_or_else(||
                EngineError::Other("The Claude sign-in returned no OAuth credentials.".into()))?;
            self.write_claude_credentials(&with_claude_ai_oauth(&live, oauth)).await?;
        } else {
            // Adding a different account must not change the active login.
            self.write_slot(slot)?;
        }
        Ok(())
    }

    pub async fn poll_login(&self, login_id: &str) -> Result<AgentLoginPoll, EngineError> {
        self.sweep_flows();
        if let Some(poll) = self.poll_task_login(login_id) {
            if poll.status == AgentLoginStatus::Done {
                self.invalidate_local_sign_in_status();
            }
            return Ok(poll);
        }
        let (harness, home, exit, output) = match lock(&self.inner.flows).get(login_id) {
            None => {
                return Err(EngineError::Other(
                    "This sign-in attempt expired — start again.".into(),
                ));
            }
            Some(LoginFlow::Claude { .. }) => {
                return Ok(AgentLoginPoll {
                    status: AgentLoginStatus::Pending,
                    message: None,
                    url: None,
                    awaiting_code: false,
                    device_code: None,
                });
            }
            Some(LoginFlow::Task { .. }) => unreachable!("task logins poll above"),
            Some(LoginFlow::Spawned {
                harness,
                home,
                exit,
                output,
                ..
            }) => (*harness, home.clone(), exit.clone(), output.clone()),
        };
        let detected = read_json(&home.join("auth.json")).and_then(|auth| match harness {
            HarnessId::Codex => parse_codex_auth(auth),
            HarnessId::Cursor => parse_cursor_auth(auth),
            _ => None,
        });
        if let Some(detected) = detected {
            self.snapshot_detected(harness, &detected)?;
            // Cursor "Connect" semantics: with no (usable) live login, the
            // fresh key becomes the live one immediately — the page's CTA is
            // "connect so runs work", not "add a spare". A live login stays
            // untouched (switching remains explicit, codex parity).
            if harness == HarnessId::Cursor
                && !self.cursor_live_usable()
                && let Some(credentials) = &detected.credentials
            {
                self.write_cursor_auth(credentials)?;
            }
            self.cancel_login(login_id);
            self.invalidate_local_sign_in_status();
            return Ok(AgentLoginPoll {
                status: AgentLoginStatus::Done,
                message: None,
                url: None,
                awaiting_code: false,
                device_code: None,
            });
        }
        let exited = *lock(&exit);
        if let Some(code) = exited {
            self.cancel_login(login_id);
            let message = if code == Some(0) {
                "The sign-in finished without credentials.".to_string()
            } else {
                let output = lock(&output);
                // The cursor shim reports failures as a JSONL fatal frame;
                // codex prints plain text. Surface the human part.
                scan_shim_fatal(&output).unwrap_or_else(|| {
                    output
                        .trim()
                        .lines()
                        .last()
                        .unwrap_or("sign-in failed")
                        .to_string()
                })
            };
            return Ok(AgentLoginPoll {
                status: AgentLoginStatus::Error,
                message: Some(message),
                url: None,
                awaiting_code: false,
                device_code: None,
            });
        }
        Ok(AgentLoginPoll {
            status: AgentLoginStatus::Pending,
            message: None,
            url: None,
            awaiting_code: false,
            device_code: None,
        })
    }

    /// poll an engine-driven sign-in; `None` when `login_id` isn't one.
    fn poll_task_login(&self, login_id: &str) -> Option<AgentLoginPoll> {
        let state = match lock(&self.inner.flows).get(login_id) {
            Some(LoginFlow::Task { state, .. }) => state.clone(),
            _ => return None,
        };
        let poll = {
            let state = lock(&state);
            match &state.outcome {
                None => {
                    return Some(AgentLoginPoll {
                        status: AgentLoginStatus::Pending,
                        message: state.message.clone(),
                        url: state.url.clone(),
                        awaiting_code: false,
                        device_code: None,
                    });
                }
                Some(Ok(())) => AgentLoginPoll {
                    status: AgentLoginStatus::Done,
                    message: None,
                    url: None,
                    awaiting_code: false,
                    device_code: None,
                },
                Some(Err(message)) => AgentLoginPoll {
                    status: AgentLoginStatus::Error,
                    message: Some(message.clone()),
                    url: None,
                    awaiting_code: false,
                    device_code: None,
                },
            }
        };
        lock(&self.inner.flows).remove(login_id);
        Some(poll)
    }

    /// Drop a flow: kill a pending login child (`codex login` holds the fixed
    /// loopback OAuth port; the cursor shim polls Cursor's backend) and
    /// reclaim its throwaway home dir. Idempotent.
    pub fn cancel_login(&self, login_id: &str) {
        let flow = lock(&self.inner.flows).remove(login_id);
        match flow {
            Some(LoginFlow::Spawned { child, home, .. }) => {
                if let Some(c) = lock(&child).as_mut() {
                    let _ = c.start_kill();
                }
                let _ = std::fs::remove_dir_all(&home);
            }
            Some(LoginFlow::Task { handle, .. }) => handle.abort(),
            _ => {}
        }
    }

    /// Engine shutdown: kill any in-flight login child so an orphan `codex login`
    /// can't survive the restart and brick the next attempt.
    pub fn shutdown(&self) {
        let ids: Vec<String> = lock(&self.inner.flows).keys().cloned().collect();
        for id in ids {
            self.cancel_login(&id);
        }
    }

    /// Lazy TTL sweep (zeron uses a background fiber; native reaps on the next
    /// accounts call — same bound, no standing task).
    fn sweep_flows(&self) {
        let stale: Vec<String> = lock(&self.inner.flows)
            .iter()
            .filter(|(_, f)| f.started_at().elapsed() > FLOW_TTL)
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            self.cancel_login(&id);
        }
    }

    // ── detection ───────────────────────────────────────────────────────────

    async fn detect_claude(&self) -> (Option<Detected>, Option<String>) {
        let cfg = read_json(&self.inner.config.claude_config_file);
        let Some(oauth) = cfg.as_ref().and_then(|c| c.get("oauthAccount")).cloned() else {
            return (None, None);
        };
        let Some(email) = str_field(&oauth, "emailAddress") else {
            return (None, None);
        };
        let (credentials, warning) = self.read_claude_credentials().await;
        let user_id = cfg.as_ref().and_then(|c| c.get("userID")).cloned();
        let mut claude_config = serde_json::json!({ "oauthAccount": oauth });
        if let (Some(uid), Some(map)) = (user_id, claude_config.as_object_mut())
            && uid.is_string()
        {
            map.insert("userID".into(), uid);
        }
        (
            Some(Detected {
                account_key: str_field(&oauth, "accountUuid").unwrap_or_else(|| email.clone()),
                profile: SlotProfile {
                    email,
                    display_name: str_field(&oauth, "displayName"),
                    organization: str_field(&oauth, "organizationName"),
                    plan: claude_plan(
                        str_field(&oauth, "organizationType").as_deref(),
                        str_field(&oauth, "organizationRateLimitTier").as_deref(),
                    ),
                    auth_kind: AgentAuthKind::Oauth,
                },
                credentials,
                claude_config: Some(claude_config),
            }),
            warning,
        )
    }

    fn detect_codex(&self) -> Option<Detected> {
        read_json(&self.inner.config.codex_auth_file()).and_then(parse_codex_auth)
    }

    fn detect_cursor(&self) -> Option<Detected> {
        read_json(&self.inner.config.cursor_sdk_auth_file).and_then(parse_cursor_auth)
    }

    fn detect_antigravity(&self) -> Option<Detected> {
        let _bin = mast_harness::antigravity_cli_path()?;
        let email = detect_antigravity_email();
        let account_key = email.clone().unwrap_or_else(|| "default".to_string());
        let display_email = email.unwrap_or_else(|| "Antigravity".to_string());

        Some(Detected {
            account_key,
            profile: SlotProfile {
                email: display_email,
                display_name: Some("Google Antigravity".to_string()),
                organization: None,
                plan: None,
                auth_kind: AgentAuthKind::Oauth,
            },
            credentials: Some(serde_json::json!({ "harness": "antigravity" })),
            claude_config: None,
        })
    }

    /// A live cursor login that runs can actually use: present, parseable,
    /// and not past the minted key's expiry.
    fn cursor_live_usable(&self) -> bool {
        read_json(&self.inner.config.cursor_sdk_auth_file)
            .is_some_and(|auth| cursor_key_usable(&auth))
    }

    fn write_cursor_auth(&self, credentials: &serde_json::Value) -> Result<(), EngineError> {
        let file = &self.inner.config.cursor_sdk_auth_file;
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let json = serde_json::to_string_pretty(credentials)
            .map_err(|e| EngineError::Other(format!("serialize cursor auth: {e}")))?;
        write_file_atomic(file, json.as_bytes(), true)
    }

    /// Persist a detected login into its slot (refreshing stored tokens).
    fn snapshot_detected(&self, harness: HarnessId, d: &Detected) -> Result<(), EngineError> {
        let Some(credentials) = &d.credentials else {
            return Ok(());
        };
        self.write_slot(&Slot {
            id: slot_id_for(harness, &d.account_key),
            harness,
            account_key: d.account_key.clone(),
            profile: d.profile.clone(),
            credentials: credentials.clone(),
            claude_config: d.claude_config.clone(),
            saved_at: now_ms(),
            created_at: None,
            promoted_to: None,
        })
    }

    // ── Claude credential store (Keychain on macOS, file elsewhere) ─────────

    /// Activation keeps the established file-to-Keychain fallback so a bad
    /// file does not hide live MCP/plugin OAuth when switching accounts.
    async fn read_claude_credentials(&self) -> (Option<serde_json::Value>, Option<String>) {
        if let Some(creds) = read_json(&self.inner.config.claude_creds_file()) {
            return (Some(creds), None);
        }
        #[cfg(target_os = "macos")]
        {
            keychain::read_credentials().await
        }
        #[cfg(not(target_os = "macos"))]
        (None, None)
    }

    /// Read the live Claude credentials. No payload and no warning means
    /// confirmed absence; a warning means the lookup was indeterminate.
    async fn read_claude_quota_credentials(&self) -> (Option<serde_json::Value>, Option<String>) {
        match std::fs::read(self.inner.config.claude_creds_file()) {
            Ok(bytes) => return match serde_json::from_slice(&bytes) {
                Ok(creds) if claude_credentials_shape_valid(&creds) => (Some(creds), None),
                Ok(_) => (None, Some("The Claude Code credentials file has an invalid object shape.".into())),
                Err(_) => (None, Some("The Claude Code credentials file could not be parsed.".into())),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
            Err(_) => return (None, Some("The Claude Code credentials file could not be read.".into())),
        }
        #[cfg(test)]
        if let Some(code) = *lock(&self.inner.keychain_lookup_result) {
            return match claude_keychain_presence(code) {
                Ok(false) => (None, None),
                Err(reason) => (None, Some(reason)),
                Ok(true) => (None, Some("The test did not supply a credential secret.".into())),
            };
        }
        #[cfg(target_os = "macos")]
        {
            let (credentials, warning) = keychain::read_credentials().await;
            if credentials.as_ref().is_some_and(|value| !claude_credentials_shape_valid(value)) {
                return (None, Some("The Claude Code Keychain entry is not a credential object.".into()));
            }
            (credentials, warning)
        }
        #[cfg(not(target_os = "macos"))]
        (None, None)
    }

    #[cfg(test)]
    pub(crate) fn set_keychain_lookup_result(&self, exit_code: Option<i32>) {
        *lock(&self.inner.keychain_lookup_result) = Some(exit_code);
    }

    async fn write_claude_credentials(
        &self,
        credentials: &serde_json::Value,
    ) -> Result<(), EngineError> {
        let json = credentials.to_string();
        #[cfg(target_os = "macos")]
        {
            // claude-swap's primitive: update the Keychain item in place — but only
            // when no credentials FILE exists (the file wins when present).
            if !self.inner.config.claude_creds_file().exists() {
                return keychain::write_credentials(&json).await;
            }
        }
        std::fs::create_dir_all(&self.inner.config.claude_config_dir)?;
        // Atomic + owner-only from birth — live tokens.
        write_file_atomic(
            &self.inner.config.claude_creds_file(),
            json.as_bytes(),
            true,
        )
    }

    // ── slot files ──────────────────────────────────────────────────────────

    fn slots_dir(&self, harness: HarnessId) -> Result<PathBuf, EngineError> {
        let dir = self.inner.config.root_dir().join(harness_slug(harness));
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn read_slots(&self, harness: HarnessId) -> Vec<Slot> {
        let Ok(dir) = self.slots_dir(harness) else {
            return Vec::new();
        };
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut slots: Vec<Slot> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            // One malformed slot file must skip THAT slot, not brick the page.
            if let Some(slot) = std::fs::read_to_string(&path)
                .ok()
                .and_then(|raw| serde_json::from_str::<Slot>(&raw).ok())
            {
                slots.push(slot);
            }
        }
        // Creation order — stable across switches (saved_at churns on every
        // auto-snapshot; created_at never does). Slot id breaks creation-time
        // ties: two logins saved in the same millisecond otherwise land in
        // read_dir order, which is filesystem-arbitrary for UUID-named files
        // and reshuffles the page between restarts (issue #161).
        slots.sort_by(|a, b| {
            (a.created_at.unwrap_or(a.saved_at), &a.id)
                .cmp(&(b.created_at.unwrap_or(b.saved_at), &b.id))
        });
        slots
    }

    fn write_slot(&self, slot: &Slot) -> Result<(), EngineError> {
        let file = self
            .slots_dir(slot.harness)?
            .join(format!("{}.json", slot.id));
        let existing: Option<Slot> = std::fs::read_to_string(&file)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok());
        let mut full = slot.clone();
        full.created_at = existing
            .and_then(|e| e.created_at.or(Some(e.saved_at)))
            .or(slot.created_at)
            .or_else(|| {
                // A brand-new slot: stamp it strictly after every sibling, so
                // two logins inside the same millisecond still list in the
                // order they were saved (creation order is the page's sort
                // key; ms-resolution ties otherwise fall to read_dir order).
                let floor = self
                    .read_slots(slot.harness)
                    .iter()
                    .map(|s| s.created_at.unwrap_or(s.saved_at))
                    .max()
                    .map(|newest| newest + 1)
                    .unwrap_or(slot.saved_at);
                Some(floor.max(slot.saved_at))
            });
        let json = serde_json::to_string_pretty(&full)
            .map_err(|e| EngineError::Other(format!("serialize slot: {e}")))?;
        // Atomic + 0600 from birth: tokens must never be world-readable, and a
        // crash mid-write must never leave torn JSON.
        write_file_atomic(&file, json.as_bytes(), true)
    }

    // ── remaining usage ─────────────────────────────────────────────────────

    async fn usage_for(
        &self,
        harness: HarnessId,
        slot: &Slot,
        is_active: bool,
        force: bool,
    ) -> Option<UsageSnapshot> {
        let key = format!("{}:{}", harness_slug(harness), slot.account_key);
        if let Some((usage, at)) = lock(&self.inner.usage_cache).get(&key)
            && at.elapsed() < USAGE_TTL
        {
            return usage.clone();
        }
        if !force {
            // Non-forced lists never hit the network (see module docs). Like
            // the list cache, they serve the last fresh reading quietly.
            return self.last_reading(harness, slot, &key);
        }
        let usage = match harness {
            HarnessId::ClaudeCode => self.claude_usage(slot, is_active).await,
            HarnessId::Codex => self.codex_usage(&slot.credentials).await,
            HarnessId::Cursor => self.cursor_usage(slot).await,
            HarnessId::Antigravity => self.antigravity_usage().await,
            _ => None,
        };
        // Antigravity reads the CLI's own sign-in, which is only the active slot's.
        if let Some(fresh) = usage.as_ref().filter(|usage| usage.stale_for.is_none())
            && (harness != HarnessId::Antigravity || is_active)
        {
            // A Claude read within the gate's reuse window is its earlier one.
            let age = (harness == HarnessId::ClaudeCode)
                .then(|| self.gate_reading(slot))
                .flatten()
                .map_or(Duration::ZERO, |(_, age)| age);
            self.save_reading(&key, fresh, age);
        }
        lock(&self.inner.usage_cache).insert(key, (usage.clone(), Instant::now()));
        usage
    }

    fn last_readings_file(&self) -> PathBuf {
        self.inner.config.root_dir().join("last-usage.json")
    }

    /// Remember a fresh forced reading taken `age` ago, on disk too.
    fn save_reading(&self, key: &str, usage: &UsageSnapshot, age: Duration) {
        let mut readings = lock(&self.inner.last_readings);
        readings.insert(key.to_string(), SavedReading {
            windows: usage.windows.clone(),
            plan_label: usage.plan_label.clone(),
            read_at_ms: Utc::now().timestamp_millis() - age.as_millis() as i64,
        });
        readings.retain(|_, reading| reading_age(reading.read_at_ms) < LAST_READING_LIMIT);
        self.persist_readings(&readings);
    }

    /// Drop a reading the sign-in can no longer vouch for.
    fn forget_reading(&self, key: &str) {
        let mut readings = lock(&self.inner.last_readings);
        if readings.remove(key).is_some() {
            self.persist_readings(&readings);
        }
    }

    /// A failed write only costs the readings after a restart.
    fn persist_readings(&self, readings: &HashMap<String, SavedReading>) {
        let error = match serde_json::to_vec(readings) {
            Err(error) => Some(error.to_string()),
            Ok(json) => match std::fs::create_dir_all(self.inner.config.root_dir()) {
                Err(error) => Some(error.to_string()),
                Ok(()) => write_file_atomic(&self.last_readings_file(), &json, true).err().map(|error| error.to_string()),
            },
        };
        if let Some(error) = error {
            tracing::warn!(target: "usage", %error, "last usage reading not saved");
        }
    }

    /// The newest reading under [`LAST_READING_LIMIT`]: a saved forced one, or
    /// for Claude the token gate's, which the quota broker's probes keep
    /// current. Marked with its age.
    fn last_reading(&self, harness: HarnessId, slot: &Slot, key: &str) -> Option<UsageSnapshot> {
        let saved = lock(&self.inner.last_readings).get(key).map(|reading| (
            UsageSnapshot { windows: reading.windows.clone(), plan_label: reading.plan_label.clone(), stale_for: None, observed_age: Duration::ZERO },
            reading_age(reading.read_at_ms),
        ));
        let gated = (harness == HarnessId::ClaudeCode).then(|| self.gate_reading(slot)).flatten();
        let (mut usage, age) = [saved, gated].into_iter().flatten()
            .filter(|(_, age)| *age < LAST_READING_LIMIT)
            .min_by_key(|(_, age)| *age)?;
        // A window that has reset since is unknown, not its old value.
        usage.windows.retain(|window| window.resets_at.is_none_or(|at| at > Utc::now()));
        Some(UsageSnapshot { stale_for: Some(age), ..usage })
    }

    /// The Claude gate's last good reading for this slot's token, and its age.
    fn gate_reading(&self, slot: &Slot) -> Option<(UsageSnapshot, Duration)> {
        let token = slot.credentials.get("claudeAiOauth").and_then(|oauth| str_field(oauth, "accessToken"))?;
        let gates = lock(&self.inner.claude_usage_gates);
        let (usage, at) = gates.get(&token)?.last_good.as_ref()?;
        Some((usage.clone(), at.elapsed()))
    }

    /// One usage probe of the live sign-in, for the quota broker. Read-only:
    /// it saves no slot, fills no list cache (Claude reads share the
    /// per-token rate-limit gate) and **never refreshes a token**
    /// (refresh tokens are single-use, and the CLI owns the live one). A
    /// missing sign-in, or a rejected one with no refresh token, is
    /// `NeedsSignIn`. A rejected access token the CLI can still refresh is
    /// only stale: `Unavailable`, and the CLI refreshes it on its next use.
    #[cfg(test)]
    pub(crate) async fn quota_probe(
        &self, harness: HarnessId,
    ) -> Result<(Vec<ScopedUsageWindow>, Option<ProbeAccount>), ProbeError> {
        self.quota_probe_sample(harness).await.map(|(windows, account, _)| (windows, account))
    }

    #[cfg(test)]
    pub(crate) async fn quota_probe_managed(
        &self, managed: &ManagedAccounts, harness: HarnessId, account_id: &str,
    ) -> Result<(Vec<ScopedUsageWindow>, Option<ProbeAccount>), ProbeError> {
        self.quota_probe_managed_sample(managed, harness, account_id).await
            .map(|(windows, account, _)| (windows, account))
    }

    pub(crate) async fn quota_probe_sample(
        &self,
        harness: HarnessId,
    ) -> Result<(Vec<ScopedUsageWindow>, Option<ProbeAccount>, Duration), ProbeError> {
        let refreshable = std::cell::Cell::new(false);
        let rejected = |reason: String| rejection(reason, refreshable.get());
        let unavailable = || ProbeError::Unavailable("no usage data returned".into());
        let (usage, account) = match harness {
            HarnessId::ClaudeCode => {
                let (credentials, warning) = self.read_claude_quota_credentials().await;
                let token = credentials
                    .as_ref()
                    .and_then(|c| c.get("claudeAiOauth"))
                    .and_then(|oauth| str_field(oauth, "accessToken"))
                    .ok_or_else(|| if warning.is_some() {
                        ProbeError::KeychainUnreadable
                    } else {
                        ProbeError::NeedsSignIn
                    })?;
                refreshable.set(
                    credentials
                        .as_ref()
                        .and_then(|c| c.get("claudeAiOauth"))
                        .and_then(|oauth| str_field(oauth, "refreshToken"))
                        .is_some(),
                );
                let usage = self
                    .claude_usage_request_typed(&token)
                    .await
                    .map_err(|error| error.probe(refreshable.get(), &token))?
                    .ok_or_else(unavailable)?;
                // Preserve the token gate's last good reading as a rate-limited
                // fallback (with its true observation age) rather than throwing
                // it away on a cold broker.
                if let Some(stale_for) = usage.stale_for {
                    let generation = quota_login_generation(&token);
                    if quota_windows_complete(harness, &usage) {
                        let account = self.claude_probe_account(&token).await;
                        return Err(ProbeError::ClaudeUsageRateLimitedCached {
                            login_generation: generation,
                            reading: ProbeReading {
                                windows: usage.windows,
                                credit_budget_fraction: None,
                            },
                            account,
                            observed_age: stale_for,
                        });
                    }
                    return Err(ProbeError::ClaudeUsageRateLimited(generation));
                }
                let account = self.claude_probe_account(&token).await;
                (usage, account)
            }
            HarnessId::Codex => {
                let credentials = read_json(&self.inner.config.codex_auth_file())
                    .ok_or(ProbeError::NeedsSignIn)?;
                refreshable.set(
                    credentials
                        .get("tokens")
                        .and_then(|t| str_field(t, "refresh_token"))
                        .is_some(),
                );
                let usage = self.codex_quota_usage(&credentials, rejected).await?;
                let account = if lock(&self.inner.usage_urls).1 == CODEX_USAGE_URL {
                    codex_probe_account(&credentials)
                } else {
                    None
                };
                (usage, account)
            }
            HarnessId::Antigravity => {
                // Unit tests must never run an installed `agy`.
                #[cfg(test)]
                if std::env::var_os("MAST_TEST_ANTIGRAVITY_USAGE_JSON").is_none() {
                    return Err(unavailable());
                }
                let usage = self.antigravity_usage().await.ok_or_else(unavailable)?;
                let account =
                    (!antigravity_env_overridden()).then(antigravity_default_probe_account);
                (usage, account)
            }
            _ => return Err(unavailable()),
        };
        if !quota_windows_complete(harness, &usage) {
            return Err(ProbeError::Incomplete(Some(reading_detail(&usage, &[]))));
        }
        Ok((usage.windows, account, usage.observed_age))
    }

    /// One usage probe of a managed (per-project) login, read from that
    /// login's own home through [`ManagedAccounts::credentials_checked`]. As
    /// with [`Self::quota_probe`] it is read-only: it never refreshes a token
    /// (the CLI owns the single-use refresh token in that home), saves nothing,
    /// and bypasses the display caches so the reading is current. A rejected
    /// token that still has a refresh token is `TokenExpired`, never a generic
    /// outage. Pool identity comes from the login's own OAuth profile.
    pub(crate) async fn quota_probe_managed_sample(
        &self,
        managed: &ManagedAccounts,
        harness: HarnessId,
        account_id: &str,
    ) -> Result<(Vec<ScopedUsageWindow>, Option<ProbeAccount>, Duration), ProbeError> {
        let (found, credentials) = managed.credentials_checked(account_id).map_err(gap_error)?;
        if found != harness {
            return Err(ProbeError::Unavailable(
                "the account belongs to another harness".into(),
            ));
        }
        let (usage, account) = match harness {
            HarnessId::ClaudeCode => {
                let oauth = credentials.get("claudeAiOauth");
                let token = oauth
                    .and_then(|oauth| str_field(oauth, "accessToken"))
                    .ok_or(ProbeError::NeedsSignIn)?;
                let refreshable = oauth
                    .and_then(|oauth| str_field(oauth, "refreshToken"))
                    .is_some();
                let usage = self
                    .claude_usage_request_typed(&token)
                    .await
                    .map_err(|error| error.probe(refreshable, &token))?
                    .ok_or_else(|| ProbeError::Unavailable("no usage data returned".into()))?;
                // A rate-limited token's last good reading is not a live one,
                // but carries its original observation age as a verified
                // fallback when the broker has no reading yet.
                if let Some(stale_for) = usage.stale_for {
                    let generation = quota_login_generation(&token);
                    if quota_windows_complete(harness, &usage) {
                        let account = self.claude_probe_account(&token).await;
                        return Err(ProbeError::ClaudeUsageRateLimitedCached {
                            login_generation: generation,
                            reading: ProbeReading {
                                windows: usage.windows,
                                credit_budget_fraction: None,
                            },
                            account,
                            observed_age: stale_for,
                        });
                    }
                    return Err(ProbeError::ClaudeUsageRateLimited(generation));
                }
                (usage, self.claude_probe_account(&token).await)
            }
            HarnessId::Codex => {
                let refreshable = credentials
                    .get("tokens")
                    .and_then(|tokens| str_field(tokens, "refresh_token"))
                    .is_some();
                let usage = self
                    .codex_quota_usage(&credentials, |reason| rejection(reason, refreshable))
                    .await?;
                let account = if lock(&self.inner.usage_urls).1 == CODEX_USAGE_URL {
                    codex_probe_account(&credentials)
                } else {
                    None
                };
                (usage, account)
            }
            _ => return Err(ProbeError::Unavailable("no usage data returned".into())),
        };
        if !quota_windows_complete(harness, &usage) {
            return Err(ProbeError::Incomplete(Some(reading_detail(&usage, &[]))));
        }
        Ok((usage.windows, account, usage.observed_age))
    }

    /// The pool and token generation a managed login's next run would use,
    /// without refreshing anything. Claude may ask the OAuth profile (a
    /// read-only request, cached per token generation); Codex reads auth.json.
    pub(crate) async fn quota_managed_account(
        &self,
        managed: &ManagedAccounts,
        harness: HarnessId,
        account_id: &str,
    ) -> Result<ProbeAccount, ProbeError> {
        let (found, credentials) = managed.credentials_checked(account_id).map_err(gap_error)?;
        let unverified = || ProbeError::Unavailable("the account could not be verified".into());
        if found != harness {
            return Err(unverified());
        }
        match harness {
            HarnessId::ClaudeCode => {
                let token = credentials
                    .pointer("/claudeAiOauth/accessToken")
                    .and_then(|token| token.as_str())
                    .filter(|token| !token.is_empty())
                    .ok_or(ProbeError::NeedsSignIn)?;
                self.claude_probe_account(token)
                    .await
                    .ok_or_else(unverified)
            }
            HarnessId::Codex => codex_probe_account(&credentials).ok_or_else(unverified),
            _ => Err(unverified()),
        }
    }

    /// Provider pool and credential generation a new Default run would
    /// use. Overrides need a separately verified provider route.
    pub(crate) async fn quota_default_account(
        &self,
        harness: HarnessId,
    ) -> Result<ProbeAccount, ProbeError> {
        let unverified = || ProbeError::Unavailable("the account could not be verified".into());
        let overridden = |names: &[&str]| {
            names.iter().any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
        };
        match harness {
            HarnessId::ClaudeCode
                if !overridden(&[
                    "ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN",
                    "ANTHROPIC_BASE_URL", "CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX",
                    "CLAUDE_CODE_USE_FOUNDRY",
                ]) =>
            {
                let (credentials, warning) = self.read_claude_quota_credentials().await;
                let Some(credentials) = credentials else {
                    // A read/parse failure is indeterminate, not sign-out.
                    return Err(if warning.is_some() {
                        ProbeError::KeychainUnreadable
                    } else {
                        ProbeError::NeedsSignIn
                    });
                };
                let access = credentials.pointer("/claudeAiOauth/accessToken")
                    .and_then(|token| token.as_str())
                    .filter(|token| !token.is_empty())
                    .ok_or(ProbeError::NeedsSignIn)?;
                (|| {
                    let identity = read_json(&self.inner.config.claude_config_file)?;
                    claude_quota_account(
                        identity
                            .pointer("/oauthAccount/organizationUuid")?
                            .as_str()?,
                        identity.pointer("/oauthAccount/accountUuid")?.as_str()?,
                        quota_login_generation(access),
                    )
                })()
                .ok_or_else(unverified)
            }
            HarnessId::Codex
                if !overridden(&["OPENAI_API_KEY", "CODEX_API_KEY", "OPENAI_BASE_URL", "CODEX_BASE_URL"]) =>
            {
                let auth =
                    read_json(&self.inner.config.codex_auth_file()).ok_or_else(unverified)?;
                if auth
                    .get("OPENAI_API_KEY")
                    .and_then(|key| key.as_str())
                    .is_some_and(|key| !key.is_empty())
                {
                    return Err(unverified());
                }
                codex_probe_account(&auth).ok_or_else(unverified)
            }
            HarnessId::Antigravity if !antigravity_env_overridden() => {
                Ok(antigravity_default_probe_account())
            }
            _ => Err(unverified()),
        }
    }

    /// The OAuth profile establishes the account and subscription organization
    /// for the same bearer that fetched usage. Local display metadata alone
    /// cannot bind a reading to a quota pool.
    async fn claude_probe_account(&self, access_token: &str) -> Option<ProbeAccount> {
        if lock(&self.inner.usage_urls).0 != CLAUDE_USAGE_URL {
            return None;
        }
        let generation = quota_login_generation(access_token);
        if let Some(account) = lock(&self.inner.claude_quota_account).get(&generation) {
            return Some(*account);
        }
        let profile: serde_json::Value = self
            .inner
            .http
            .get(CLAUDE_PROFILE_URL)
            .bearer_auth(access_token)
            .header("anthropic-beta", "oauth-2025-04-20")
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        let account = claude_profile_quota_account(&profile, generation)?;
        let mut cache = lock(&self.inner.claude_quota_account);
        if cache.len() >= QUOTA_ACCOUNT_CACHE {
            cache.clear();
        }
        cache.insert(generation, account);
        Some(account)
    }

    /// Usage windows for a managed (project) account, probed with the token
    /// in its own home. Same endpoints and cache as the global slots, but the
    /// token is never refreshed: the CLI is the only writer of a managed home,
    /// and a second refresh would burn its single-use refresh token. A
    /// rejected token just means "unavailable" until the CLI refreshes it.
    /// Non-forced calls answer from the cache only (no network).
    pub fn managed_usage_note(&self, harness: HarnessId, account_id: &str) -> Option<String> {
        let key = format!("managed:{}:{account_id}", harness_slug(harness));
        lock(&self.inner.usage_notes).get(&key).cloned()
    }

    pub async fn managed_usage(
        &self,
        harness: HarnessId,
        account_id: &str,
        credentials: &serde_json::Value,
        force: bool,
    ) -> Option<(Vec<AgentUsageWindow>, Option<String>)> {
        let key = format!("managed:{}:{account_id}", harness_slug(harness));
        if let Some((usage, at)) = lock(&self.inner.usage_cache).get(&key)
            && (at.elapsed() < USAGE_TTL || !force)
        {
            return usage.clone().map(|u| (u.flat_windows(), u.plan_label));
        }
        if !force {
            return None;
        }
        let probed: Result<UsageSnapshot, String> = match harness {
            HarnessId::ClaudeCode => {
                let oauth = credentials.get("claudeAiOauth");
                match oauth.and_then(|o| str_field(o, "accessToken")) {
                    Some(token) => match self.claude_usage_request(&token).await {
                        Ok(Some(usage)) => Ok(usage),
                        Ok(None) => Err("no usage data returned".to_string()),
                        Err(reason) => Err(reason),
                    },
                    None => Err("the sign-in has no access token".to_string()),
                }
            }
            HarnessId::Codex => self
                .codex_probe(credentials)
                .await
                .and_then(CodexProbe::display),
            _ => Err("usage is not available for this harness".to_string()),
        };
        let usage = match probed {
            Ok(usage) => {
                match usage.stale_for {
                    Some(age) => lock(&self.inner.usage_notes).insert(key.clone(), stale_note(age)),
                    None => lock(&self.inner.usage_notes).remove(&key),
                };
                Some(usage)
            }
            Err(reason) => {
                tracing::debug!(target: "usage", account = account_id, harness = harness_slug(harness), %reason, "managed usage unavailable");
                lock(&self.inner.usage_notes).insert(key.clone(), reason);
                None
            }
        };
        lock(&self.inner.usage_cache).insert(key, (usage.clone(), Instant::now()));
        usage.map(|u| (u.flat_windows(), u.plan_label))
    }

    async fn claude_usage(&self, slot: &Slot, is_active: bool) -> Option<UsageSnapshot> {
        let oauth = slot.credentials.get("claudeAiOauth")?;
        let access_token = str_field(oauth, "accessToken")?;
        let note_key = format!("{}:{}", harness_slug(HarnessId::ClaudeCode), slot.account_key);
        let result = self.claude_usage_request(&access_token).await;
        if result.as_ref().is_err_and(|reason| reason == TOKEN_REJECTED) {
            self.forget_reading(&note_key);
        }
        match result {
            Ok(usage) => {
                match usage.as_ref().and_then(|usage| usage.stale_for) {
                    Some(age) => lock(&self.inner.usage_notes).insert(note_key, stale_note(age)),
                    None => lock(&self.inner.usage_notes).remove(&note_key),
                };
                usage
            }
            // The stored expiry metadata can lie (a Claude Code regression
            // wrote `expiresAt: 0` for fresh logins), so probe with the
            // stored token first and rotate the slot-owned pair only after
            // the endpoint actually rejected it. The active login is never
            // rotated: the running CLI may hold its single-use refresh token.
            Err(reason) if reason == TOKEN_REJECTED && !is_active && !slot.is_promoted() => {
                let fresh = self.refresh_claude_slot(slot).await?;
                self.claude_usage_request(&fresh).await.ok().flatten()
            }
            Err(reason) => {
                tracing::warn!(target: "usage", harness = "claude-code", %reason, "usage unavailable");
                lock(&self.inner.usage_notes).insert(note_key, reason);
                None
            }
        }
    }

    /// One usage probe: GET the endpoint and parse windows, through the
    /// token's gate. `Err(TOKEN_REJECTED)` (401/403) is the only case worth a
    /// refresh.
    async fn claude_usage_request(
        &self, access_token: &str,
    ) -> Result<Option<UsageSnapshot>, String> {
        self.claude_usage_request_typed(access_token).await.map_err(ClaudeUsageError::message)
    }

    async fn claude_usage_request_typed(
        &self,
        access_token: &str,
    ) -> Result<Option<UsageSnapshot>, ClaudeUsageError> {
        if let Some(gate) = lock(&self.inner.claude_usage_gates).get(access_token) {
            if let Some((usage, at)) = &gate.last_good
                && at.elapsed() < CLAUDE_USAGE_MIN_GAP
            {
                return Ok(Some(UsageSnapshot { observed_age: at.elapsed(), ..usage.clone() }));
            }
            if gate.blocked_until.is_some_and(|until| Instant::now() < until) {
                return gate.while_limited();
            }
        }
        let url = lock(&self.inner.usage_urls).0.clone();
        let response = self
            .inner
            .http
            .get(url)
            .bearer_auth(access_token)
            .header("anthropic-beta", "oauth-2025-04-20")
            .send()
            .await
            .map_err(|_| ClaudeUsageError::Other("usage service unreachable".to_string()))?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED
            || response.status() == reqwest::StatusCode::FORBIDDEN
        {
            // Nothing read before the rejection is served after it.
            lock(&self.inner.claude_usage_gates).remove(access_token);
            return Err(ClaudeUsageError::Other(TOKEN_REJECTED.to_string()));
        }
        if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            // Capped, so a token the service revokes meanwhile is asked, and
            // its rejection seen, within the longest back-off.
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()?.trim().parse::<u64>().ok())
                .map_or(Duration::ZERO, Duration::from_secs)
                .min(CLAUDE_BACKOFF_MAX);
            let mut gates = lock(&self.inner.claude_usage_gates);
            let gate = gates.entry(access_token.to_string()).or_default();
            gate.backoff = (gate.backoff * 2).clamp(CLAUDE_BACKOFF_MIN, CLAUDE_BACKOFF_MAX);
            gate.blocked_until = Some(Instant::now() + gate.backoff.max(retry_after));
            return gate.while_limited();
        }
        let status = response.status();
        let body: serde_json::Value = response
            .error_for_status()
            .map_err(|_| ClaudeUsageError::Other(format!("usage service returned {status}")))?
            .json()
            .await
            .map_err(|_| ClaudeUsageError::Other("usage response unreadable".to_string()))?;
        let usage = claude_usage_windows(&body);
        if let Some(usage) = &usage {
            let mut gates = lock(&self.inner.claude_usage_gates);
            // Tokens rotate; drop gates nobody can still be served from.
            gates.retain(|_, gate| {
                gate.blocked_until.is_some_and(|until| Instant::now() < until)
                    || gate.last_good.as_ref().is_some_and(|(_, at)| at.elapsed() < CLAUDE_STALE_LIMIT)
            });
            gates.insert(
                access_token.to_string(),
                ClaudeUsageGate { last_good: Some((usage.clone(), Instant::now())), ..Default::default() },
            );
        }
        Ok(usage)
    }

    async fn codex_usage(&self, credentials: &serde_json::Value) -> Option<UsageSnapshot> {
        self.codex_probe(credentials)
            .await
            .and_then(CodexProbe::display)
            .ok()
    }

    /// The Codex usage probe with the reason it found nothing. The payload's
    /// shape decides completeness: a window the plan lacks is absent or null,
    /// so it is skipped; a window object with no finite `used_percent` is a
    /// broken reading, which the quota paths treat as incomplete.
    async fn codex_probe(&self, credentials: &serde_json::Value) -> Result<CodexProbe, String> {
        let no_login = || "no ChatGPT sign-in (API key login, or not signed in)".to_string();
        let tokens = credentials.get("tokens").ok_or_else(no_login)?;
        // api-key mode has no ChatGPT rate windows.
        let access_token = str_field(tokens, "access_token").ok_or_else(no_login)?;
        let url = lock(&self.inner.usage_urls).1.clone();
        let response = self
            .inner
            .http
            .get(url)
            .bearer_auth(&access_token)
            .header(
                "chatgpt-account-id",
                str_field(tokens, "account_id").unwrap_or_default(),
            )
            .send()
            .await
            .map_err(|_| "usage service unreachable".to_string())?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Err(TOKEN_REJECTED.to_string());
        }
        let body: serde_json::Value = response
            .error_for_status()
            .map_err(|_| format!("usage service returned {status}"))?
            .json()
            .await
            .map_err(|_| "usage response unreadable".to_string())?;
        let no_data = || "no usage data returned".to_string();
        let rl = body.get("rate_limit").ok_or_else(no_data)?;

        let mut windows = Vec::new();
        let mut broken = Vec::new();
        for key in ["primary_window", "secondary_window"] {
            let Some(w) = rl.get(key).filter(|w| !w.is_null()) else {
                continue;
            };
            let Some(used) = w
                .get("used_percent")
                .and_then(|v| v.as_f64())
                .filter(|used| used.is_finite() && *used >= 0.0)
            else {
                broken.push(key);
                continue;
            };
            let span = w
                .get("limit_window_seconds")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            windows.push(AgentUsageWindow {
                label: codex_window_label(span).to_string(),
                used_fraction: (used / 100.0) as f32,
                resets_at: parse_when(w.get("reset_at")),
            });
        }
        if windows.is_empty() && broken.is_empty() {
            return Err(no_data());
        }
        // Live plan ("free"/"plus"/"pro"…) — beats the login-time JWT claim,
        // so a plan change shows up on the next forced refresh without a
        // re-login.
        let plan_label = codex_plan(str_field(&body, "plan_type").as_deref());
        Ok(CodexProbe {
            usage: UsageSnapshot::account_wide(windows, plan_label),
            broken,
        })
    }

    /// A Codex probe as the quota broker reads it: complete, or incomplete
    /// with the plan and the windows that did arrive.
    async fn codex_quota_usage(
        &self,
        credentials: &serde_json::Value,
        rejected: impl FnOnce(String) -> ProbeError,
    ) -> Result<UsageSnapshot, ProbeError> {
        let probe = self.codex_probe(credentials).await.map_err(rejected)?;
        if !probe.broken.is_empty() {
            return Err(ProbeError::Incomplete(Some(reading_detail(
                &probe.usage,
                &probe.broken,
            ))));
        }
        Ok(probe.usage)
    }

    async fn cursor_usage(&self, slot: &Slot) -> Option<UsageSnapshot> {
        // The SDK key tracks identity/expiry but has no quota view — the
        // account numbers live on the dashboard API the Cursor app itself
        // calls, reachable with a session minted from the key.
        let api_key = str_field(&slot.credentials, "apiKey")?;
        let backend = str_field(&slot.credentials, "backendUrl")
            .unwrap_or_else(|| CURSOR_DEFAULT_BACKEND.to_string())
            .trim_end_matches('/')
            .to_string();
        let session: serde_json::Value = self
            .inner
            .http
            .post(format!("{backend}/auth/exchange_user_api_key"))
            .bearer_auth(api_key)
            .json(&serde_json::json!({}))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        let access_token = str_field(&session, "accessToken")?;
        let body: serde_json::Value = self
            .inner
            .http
            .post(format!("{backend}/{CURSOR_CURRENT_PERIOD_USAGE}"))
            .bearer_auth(&access_token)
            .header("Connect-Protocol-Version", "1")
            .json(&serde_json::json!({}))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        cursor_usage_window(&body).map(|window| UsageSnapshot::account_wide(vec![window], None))
    }

    async fn antigravity_usage(&self) -> Option<UsageSnapshot> {
        #[cfg(test)]
        if let Ok(fake_json) = std::env::var("MAST_TEST_ANTIGRAVITY_USAGE_JSON")
            && let Ok(val) = serde_json::from_str(&fake_json) {
            return parse_antigravity_usage(&val);
        }

        if crate::driver_hooks::fake_usage().is_some() {
            return None;
        }

        let exe = mast_harness::antigravity_cli_path()?;
        #[allow(clippy::disallowed_methods)] // absolute path from mast_harness::antigravity_cli_path
        let mut cmd = tokio::process::Command::new(exe);
        cmd.args(["--output-format", "json", "--print", "/usage"]);
        let child = cmd.output();
        let output = tokio::time::timeout(Duration::from_secs(15), child)
            .await
            .ok()?
            .ok()?;
        if !output.status.success() {
            tracing::debug!(target: "usage", status = ?output.status, "agy /usage failed");
            return None;
        }
        let body: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
        parse_antigravity_usage(&body)
    }

    /// Refresh a saved Claude slot's expired access token so its usage stays
    /// queryable. NEVER called for the active login. Single-flight per slot:
    /// OAuth refresh tokens are commonly single-use, and a concurrent second
    /// POST of the same one would revoke the family and brick the slot.
    async fn refresh_claude_slot(&self, slot: &Slot) -> Option<String> {
        if !lock(&self.inner.inflight_refreshes).insert(slot.id.clone()) {
            return None;
        }
        let result = self.refresh_claude_slot_once(slot).await;
        lock(&self.inner.inflight_refreshes).remove(&slot.id);
        result
    }

    async fn refresh_claude_slot_once(&self, slot: &Slot) -> Option<String> {
        let oauth = slot.credentials.get("claudeAiOauth")?.clone();
        let refresh_token = str_field(&oauth, "refreshToken")?;
        let body: serde_json::Value = self
            .inner
            .http
            .post(CLAUDE_TOKEN_URL)
            .json(&serde_json::json!({
                "grant_type": "refresh_token",
                "refresh_token": refresh_token,
                "client_id": CLAUDE_CLIENT_ID,
            }))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        let access_token = str_field(&body, "access_token")?;
        let expires_in = body
            .get("expires_in")
            .and_then(|v| v.as_i64())
            .unwrap_or(3600);
        let mut updated = oauth;
        if let Some(map) = updated.as_object_mut() {
            map.insert("accessToken".into(), serde_json::json!(access_token));
            map.insert(
                "refreshToken".into(),
                serde_json::json!(str_field(&body, "refresh_token").unwrap_or(refresh_token)),
            );
            map.insert(
                "expiresAt".into(),
                serde_json::json!(now_ms() + expires_in * 1000),
            );
        }
        let mut refreshed = slot.clone();
        // Keep sibling keys (mcpOAuth, pluginSecrets, …) — rewriting the blob
        // as oauth-only would drop them, and a later activate of this slot
        // would have nothing to merge if live credentials were also empty.
        refreshed.credentials = with_claude_ai_oauth(&slot.credentials, updated);
        refreshed.saved_at = now_ms();
        if let Err(err) = self.write_slot(&refreshed) {
            tracing::warn!(slot = %slot.id, error = %err, "refreshed slot write failed");
        }
        Some(access_token)
    }
}

/// A probe's rejected-token reason as a broker error. A token the CLI can
/// still refresh is a confirmed expiry, kept apart from a generic outage;
/// one with no refresh token needs a new sign-in.
fn rejection(reason: String, refreshable: bool) -> ProbeError {
    if reason != TOKEN_REJECTED {
        ProbeError::Unavailable(reason)
    } else if refreshable {
        ProbeError::TokenExpired
    } else {
        ProbeError::NeedsSignIn
    }
}

fn gap_error(gap: crate::managed_accounts::CredentialsGap) -> ProbeError {
    match gap {
        crate::managed_accounts::CredentialsGap::Removed => ProbeError::AccountRemoved,
        crate::managed_accounts::CredentialsGap::Unreadable(_) => ProbeError::KeychainUnreadable,
    }
}

fn quota_windows_complete(harness: HarnessId, usage: &UsageSnapshot) -> bool {
    let has = |label: &str| {
        usage.windows.iter().any(|window| {
            window.label == label
                && window.scope == UsageWindowScope::AccountWide
                && window.used_fraction.is_finite()
                && window.used_fraction >= 0.0
        })
    };
    match harness {
        // Which windows exist depends on the plan (Free has only a Month,
        // some business plans only a Week), so an unknown plan is complete
        // with any finite account-wide set. The plans known to carry a
        // 5-hour limit must still deliver their Session window, or the cap
        // would ignore that limit. The broker's cap applies to what arrives.
        HarnessId::Codex => {
            !usage.windows.is_empty()
                && usage.windows.iter().all(|window| {
                    window.scope == UsageWindowScope::AccountWide
                        && window.used_fraction.is_finite()
                        && window.used_fraction >= 0.0
                })
                && (!codex_plan_has_session(usage.plan_label.as_deref()) || has("Session"))
        }
        // A plan without a 5-hour limit, or an idle one, sends no Session window;
        // the Week alone is a complete reading and the broker caps what arrives.
        HarnessId::ClaudeCode => has("Week"),
        HarnessId::Antigravity => {
            !usage.windows.is_empty()
                && usage.windows.iter().all(|window| {
                    window.used_fraction.is_finite()
                        && (0.0..=1.0).contains(&window.used_fraction)
                        && !window.label.trim().is_empty()
                })
        }
        _ => !usage.windows.is_empty(),
    }
}

/// Deterministic single-default account for local `agy` billing (`~/.gemini`).
pub(crate) fn antigravity_default_probe_account() -> ProbeAccount {
    let pool: [u8; 32] = Sha256::digest(b"antigravity-local-default-account").into();
    let generation: [u8; 32] = Sha256::digest(b"antigravity-local-default-generation").into();
    ProbeAccount::new(pool, generation)
}

/// Whether a single `(key, value)` environment entry overrides Antigravity's
/// default local account.
fn is_antigravity_override_var(key: &std::ffi::OsStr, value: &std::ffi::OsStr) -> bool {
    !value.is_empty()
        && key
            .to_str()
            .is_some_and(|name| name.starts_with("GEMINI_") || name.starts_with("GOOGLE_"))
}

/// Any non-empty `GEMINI_*` or `GOOGLE_*` environment override prevents binding
/// to the single local default Antigravity account so quota fails closed.
fn antigravity_env_overridden() -> bool {
    std::env::vars_os().any(|(key, value)| is_antigravity_override_var(&key, &value))
}

fn quota_login_generation(access_token: &str) -> [u8; 32] {
    Sha256::digest(access_token.as_bytes()).into()
}

pub(crate) fn claude_profile_quota_account(
    profile: &serde_json::Value,
    generation: [u8; 32],
) -> Option<ProbeAccount> {
    let organization = profile.get("organization")?;
    if !matches!(
        organization.get("organization_type")?.as_str()?,
        // Team's included usage windows are per member of the organization.
        "claude_pro" | "claude_max" | "claude_team"
    ) {
        return None;
    }
    claude_quota_account(
        organization.get("uuid")?.as_str()?,
        profile.pointer("/account/uuid")?.as_str()?,
        generation,
    )
}

fn claude_quota_account(
    organization: &str,
    account: &str,
    generation: [u8; 32],
) -> Option<ProbeAccount> {
    let organization = uuid::Uuid::parse_str(organization).ok()?;
    let account = uuid::Uuid::parse_str(account).ok()?;
    let mut pool = Sha256::new();
    pool.update(b"claude-oauth-subscription");
    pool.update(organization.as_bytes());
    pool.update(account.as_bytes());
    Some(ProbeAccount::new(pool.finalize().into(), generation))
}

fn codex_probe_account(credentials: &serde_json::Value) -> Option<ProbeAccount> {
    let tokens = credentials.get("tokens")?;
    // The usage request carries this workspace in chatgpt-account-id, using
    // the same bearer from the same auth.json snapshot.
    let workspace = uuid::Uuid::parse_str(tokens.get("account_id")?.as_str()?).ok()?;
    let access = tokens.get("access_token")?.as_str()?;
    if access.is_empty() {
        return None;
    }
    let generation = quota_login_generation(access);
    let mut pool = Sha256::new();
    pool.update(b"codex-chatgpt-workspace");
    pool.update(workspace.as_bytes());
    Some(ProbeAccount::new(pool.finalize().into(), generation))
}

// ── macOS Keychain (documented here; compiled only on macOS) ────────────────
//
// Claude Code stores its credentials in the login Keychain under the service
// `Claude Code-credentials`, account = the current username. Reads use
// `security find-generic-password` — two-step (existence probe needs no
// authorization, then `-w` for the secret) so a user denial is distinguishable
// from "not logged in". Writes use `add-generic-password -U` (update in place).
// Every call is bounded at 15s: an unanswered Keychain consent dialog blocks
// `security` INDEFINITELY, and this runs on every list.
fn claude_credentials_shape_valid(credentials: &serde_json::Value) -> bool {
    credentials.is_object() && credentials.get("claudeAiOauth").is_none_or(|oauth| {
        oauth.is_object() && oauth.get("accessToken").is_none_or(serde_json::Value::is_string)
    })
}

#[cfg(any(target_os = "macos", test))]
fn claude_keychain_presence(exit_code: Option<i32>) -> Result<bool, String> {
    match exit_code {
        Some(0) => Ok(true),
        Some(44) => Ok(false),
        _ => Err("The Claude Code Keychain lookup could not be completed.".into()),
    }
}

#[cfg(target_os = "macos")]
mod keychain {
    use super::*;

    const EXEC_TIMEOUT: Duration = Duration::from_secs(15);

    pub(super) async fn credential_presence() -> LocalSignInStatus {
        let mut command = mast_harness::command_async("security");
        command.args(["find-generic-password", "-s", KEYCHAIN_SERVICE])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        match tokio::time::timeout(Duration::from_secs(2), command.status()).await {
            Ok(Ok(status)) if status.success() => LocalSignInStatus::SignedIn,
            Ok(Ok(status)) if status.code() == Some(44) => LocalSignInStatus::SignedOut,
            _ => LocalSignInStatus::Unknown,
        }
    }

    async fn exec(args: &[&str]) -> (Option<i32>, String, String) {
        let run = mast_harness::command_async("security")
            .args(args)
            .stdin(std::process::Stdio::null())
            .output();
        match tokio::time::timeout(EXEC_TIMEOUT, run).await {
            Ok(Ok(out)) => (
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).to_string(),
                String::from_utf8_lossy(&out.stderr).to_string(),
            ),
            _ => (None, String::new(), "security timed out".into()),
        }
    }

    fn account() -> String {
        std::env::var("USER").unwrap_or_else(|_| "unknown".into())
    }

    pub(super) async fn read_credentials() -> (Option<serde_json::Value>, Option<String>) {
        let (probe_code, ..) = exec(&["find-generic-password", "-s", KEYCHAIN_SERVICE]).await;
        match claude_keychain_presence(probe_code) {
            Ok(false) => return (None, None),
            Err(reason) => return (None, Some(reason)),
            Ok(true) => {},
        }
        let (ok, stdout, _) = exec(&[
            "find-generic-password",
            "-a",
            &account(),
            "-s",
            KEYCHAIN_SERVICE,
            "-w",
        ])
        .await;
        if ok != Some(0) {
            return (
                None,
                Some(
                    "A Claude Code login exists, but macOS Keychain denied access to it — \
                     approve the prompt (choose “Always Allow”) and refresh to enable switching."
                        .into(),
                ),
            );
        }
        match serde_json::from_str(stdout.trim()) {
            Ok(creds) => (Some(creds), None),
            Err(_) => (
                None,
                Some("The Claude Code Keychain entry could not be parsed.".into()),
            ),
        }
    }

    pub(super) async fn write_credentials(json: &str) -> Result<(), EngineError> {
        let (ok, _, stderr) = exec(&[
            "add-generic-password",
            "-U",
            "-a",
            &account(),
            "-s",
            KEYCHAIN_SERVICE,
            "-w",
            json,
        ])
        .await;
        if ok == Some(0) {
            Ok(())
        } else {
            Err(EngineError::Other(format!(
                "Keychain write failed: {}",
                if stderr.trim().is_empty() {
                    "unknown error"
                } else {
                    stderr.trim()
                }
            )))
        }
    }
}

// ── helpers ─────────────────────────────────────────────────────────────────

pub(crate) fn harness_slug(harness: HarnessId) -> &'static str {
    match harness {
        HarnessId::ClaudeCode => "claude-code",
        HarnessId::Codex => "codex",
        HarnessId::Cursor => "cursor",
        HarnessId::Devin => "devin",
        HarnessId::Grok => "grok",
        HarnessId::Hermes => "hermes",
        HarnessId::Pi => "pi",
        HarnessId::Opencode => "opencode",
        HarnessId::Antigravity => "antigravity",
        HarnessId::Mock => "mock",
    }
}

pub(crate) fn read_json(file: &Path) -> Option<serde_json::Value> {
    let raw = std::fs::read_to_string(file).ok()?;
    serde_json::from_str(&raw)
        .ok()
        .filter(serde_json::Value::is_object)
}

pub(crate) fn str_field(value: &serde_json::Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Decode a JWT payload without verifying — we only mine identity claims from a
/// token the user's own CLI already trusts.
pub(crate) fn jwt_claims(jwt: &str) -> Option<serde_json::Value> {
    let payload = jwt.split('.').nth(1)?;
    let bytes = BASE64_URL
        .decode(payload)
        .or_else(|_| BASE64.decode(payload))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn slot_id_for(harness: HarnessId, account_key: &str) -> String {
    let digest = Sha256::digest(format!("{}:{account_key}", harness_slug(harness)).as_bytes());
    crate::repos::hex(&digest)[..16].to_string()
}

/// Pretty plan label from Claude's org type + rate-limit tier ("Max 20×").
fn claude_plan(org_type: Option<&str>, tier: Option<&str>) -> Option<String> {
    let base = match org_type {
        Some("claude_max") => "Max",
        Some("claude_pro") => "Pro",
        Some("claude_team") => "Team",
        Some("claude_enterprise") => "Enterprise",
        _ => return None,
    };
    // "…_20x" style tiers carry a multiplier suffix.
    let mult = tier.and_then(|t| {
        let stem = t.strip_suffix('x')?;
        let digits: String = stem
            .chars()
            .rev()
            .take_while(char::is_ascii_digit)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let preceded = stem.len() > digits.len()
            && stem.as_bytes().get(stem.len() - digits.len() - 1) == Some(&b'_');
        (!digits.is_empty() && preceded).then_some(digits)
    });
    Some(match mult {
        Some(mult) => format!("{base} {mult}×"),
        None => base.to_string(),
    })
}

fn codex_plan(plan: Option<&str>) -> Option<String> {
    let plan = plan?;
    let mut chars = plan.chars();
    let first = chars.next()?;
    Some(format!(
        "ChatGPT {}{}",
        first.to_uppercase(),
        chars.as_str()
    ))
}

/// Plans known to report a 5-hour Session window beside the Week. Matched on
/// the whole label, so `ChatGPT Self_serve_business_prolite` is not Pro.
fn codex_plan_has_session(plan_label: Option<&str>) -> bool {
    matches!(plan_label, Some("ChatGPT Plus" | "ChatGPT Pro"))
}

/// A parsed Codex usage payload. `broken` names the window objects that
/// arrived without a finite `used_percent`; a window the plan does not have
/// is absent or null and is not listed.
struct CodexProbe {
    usage: UsageSnapshot,
    broken: Vec<&'static str>,
}

impl CodexProbe {
    /// The reading as the accounts UI shows it: the windows that parsed.
    fn display(self) -> Result<UsageSnapshot, String> {
        if self.usage.windows.is_empty() {
            return Err("no usage data returned".to_string());
        }
        Ok(self.usage)
    }
}

/// The plan and the windows that arrived with a reading, plus any window
/// objects that came without a usable figure. Carries nothing secret.
fn reading_detail(usage: &UsageSnapshot, broken: &[&str]) -> String {
    let labels = usage
        .windows
        .iter()
        .map(|window| window.label.as_str())
        .collect::<Vec<_>>();
    let mut detail = format!(
        "plan {}; windows received: {}",
        usage.plan_label.as_deref().unwrap_or("unknown"),
        if labels.is_empty() {
            "none".to_string()
        } else {
            labels.join(", ")
        },
    );
    if !broken.is_empty() {
        detail.push_str(&format!("; no usable reading in: {}", broken.join(", ")));
    }
    detail
}

/// Meter label for a Codex rate-limit window from its `limit_window_seconds`:
/// the free tier's window is a 30-day month (2_592_000s), Plus runs a 5-hour
/// primary (~18_000s) with a weekly secondary (604_800s). A bare "> 1 day =
/// week" rule mislabeled the monthly window "Week"; thresholds in seconds
/// leave the middle gaps to the nearest label rather than guessing a plan.
fn codex_window_label(span_seconds: i64) -> &'static str {
    const DAY: i64 = 86_400;
    if span_seconds >= 28 * DAY {
        "Month"
    } else if span_seconds >= 5 * DAY {
        "Week"
    } else {
        "Session"
    }
}

/// Compose a target Claude login with the machine's current shared fields.
///
/// `claudeAiOauth` (and any other slot-owned sibling, including
/// `trustedDeviceToken`) come from `target`. Allowlisted shared keys come
/// from `live`, presence and absence alike — a key the live blob no longer
/// holds is not resurrected from the slot. When there is no live JSON object
/// (or the target is not a Claude OAuth blob), `target` is returned unchanged.
fn compose_claude_credentials(
    target: &serde_json::Value,
    live: Option<&serde_json::Value>,
) -> serde_json::Value {
    let Some(live_obj) = live.and_then(|v| v.as_object()) else {
        return target.clone();
    };
    let Some(target_obj) = target.as_object() else {
        return target.clone();
    };
    if !target_obj.contains_key("claudeAiOauth") {
        return target.clone();
    }
    let unrecognized: Vec<&str> = live_obj
        .keys()
        .map(String::as_str)
        .filter(|key| {
            *key != "claudeAiOauth"
                && *key != "trustedDeviceToken"
                && !CLAUDE_SHARED_CREDENTIAL_KEYS.contains(key)
        })
        .collect();
    if !unrecognized.is_empty() {
        tracing::debug!(
            keys = ?unrecognized,
            "live Claude credentials have sibling keys we don't recognize; treating them as slot-owned"
        );
    }
    let mut composed = serde_json::Map::new();
    for (key, value) in target_obj {
        if !CLAUDE_SHARED_CREDENTIAL_KEYS.contains(&key.as_str()) {
            composed.insert(key.clone(), value.clone());
        }
    }
    for key in CLAUDE_SHARED_CREDENTIAL_KEYS {
        if let Some(value) = live_obj.get(*key) {
            composed.insert((*key).to_string(), value.clone());
        }
    }
    serde_json::Value::Object(composed)
}

/// Replace `claudeAiOauth` without dropping sibling keys on the same blob.
fn with_claude_ai_oauth(
    credentials: &serde_json::Value,
    oauth: serde_json::Value,
) -> serde_json::Value {
    let mut creds = credentials.clone();
    match creds.as_object_mut() {
        Some(map) => {
            map.insert("claudeAiOauth".into(), oauth);
            creds
        }
        None => serde_json::json!({ "claudeAiOauth": oauth }),
    }
}

/// Parse a codex `auth.json` (the live one or a fresh login's).
fn parse_codex_auth(auth: serde_json::Value) -> Option<Detected> {
    if let Some(id_token) = auth
        .get("tokens")
        .and_then(|t| t.get("id_token"))
        .and_then(|v| v.as_str())
    {
        let claims = jwt_claims(id_token).unwrap_or_else(|| serde_json::json!({}));
        let oa = claims
            .get("https://api.openai.com/auth")
            .cloned()
            .unwrap_or_default();
        let email = str_field(&claims, "email")?;
        return Some(Detected {
            account_key: str_field(&oa, "chatgpt_account_id").unwrap_or_else(|| email.clone()),
            profile: SlotProfile {
                email,
                display_name: str_field(&claims, "name"),
                organization: None,
                plan: codex_plan(str_field(&oa, "chatgpt_plan_type").as_deref()),
                auth_kind: AgentAuthKind::Oauth,
            },
            credentials: Some(auth),
            claude_config: None,
        });
    }
    let api_key = str_field(&auth, "OPENAI_API_KEY")?;
    let digest = Sha256::digest(api_key.as_bytes());
    let tail: String = api_key
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    Some(Detected {
        account_key: format!("api-key:{}", &crate::repos::hex(&digest)[..12]),
        profile: SlotProfile {
            email: format!("API key ·…{tail}"),
            display_name: None,
            organization: None,
            plan: Some("API key".into()),
            auth_kind: AgentAuthKind::ApiKey,
        },
        credentials: Some(auth),
        claude_config: None,
    })
}

/// ISO string (Claude) or unix seconds (Codex) → timestamp.
/// The Cursor SDK's credential store (`StoredSdkCredentials`, version 1):
/// the named user API key its browser login minted, plus identity/expiry.
fn parse_cursor_auth(auth: serde_json::Value) -> Option<Detected> {
    let api_key = str_field(&auth, "apiKey")?;
    let email = str_field(&auth, "email");
    let account_key = email.clone().unwrap_or_else(|| {
        let digest = Sha256::digest(api_key.as_bytes());
        format!("api-key:{}", &crate::repos::hex(&digest)[..12])
    });
    let expires_at = auth.get("apiKeyExpiresAtMs").and_then(|v| v.as_i64());
    // The key's expiry doubles as the plan chip — with 90-day keys it is the
    // one fact worth showing on the card.
    let plan = expires_at.and_then(|ms| {
        let when = DateTime::<Utc>::from_timestamp_millis(ms)?;
        Some(if ms < now_ms() {
            "Key expired".to_string()
        } else {
            format!("Key expires {}", when.format("%b %-d"))
        })
    });
    Some(Detected {
        account_key,
        profile: SlotProfile {
            email: email.unwrap_or_else(|| {
                let tail: String = api_key
                    .chars()
                    .skip(api_key.len().saturating_sub(4))
                    .collect();
                format!("API key ·…{tail}")
            }),
            display_name: None,
            organization: None,
            plan,
            auth_kind: AgentAuthKind::Oauth,
        },
        credentials: Some(auth),
        claude_config: None,
    })
}

/// Present, parseable, and unexpired — what a run can actually use.
fn cursor_key_usable(auth: &serde_json::Value) -> bool {
    str_field(auth, "apiKey").is_some()
        && auth
            .get("apiKeyExpiresAtMs")
            .and_then(|v| v.as_i64())
            .is_none_or(|ms| ms > now_ms())
}

fn parse_when(value: Option<&serde_json::Value>) -> Option<DateTime<Utc>> {
    match value? {
        serde_json::Value::Number(n) => DateTime::<Utc>::from_timestamp(n.as_i64()?, 0),
        serde_json::Value::String(s) => DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|t| t.with_timezone(&Utc)),
        _ => None,
    }
}

/// Windows from Claude's `/api/oauth/usage`: the 5-hour session and weekly
/// buckets (each a 0-100 `utilization` with an RFC3339 `resets_at`), every
/// further `seven_day_*` bucket, and the `extra_usage` credit budget.
///
/// `seven_day_opus` / `seven_day_sonnet` / a Fable bucket are scoped to their
/// model family (`"Opus Week"`); `seven_day_overage_included` is the
/// account-wide weekly pool that includes overage. Any other `seven_day_<x>`
/// bucket is kept as a window scoped to `<x>` rather than dropped. A bucket
/// that is `null` or has no numeric `utilization` is skipped.
fn claude_usage_windows(body: &serde_json::Value) -> Option<UsageSnapshot> {
    let window = |w: &serde_json::Value, label: String, scope: UsageWindowScope| {
        let utilization = w.get("utilization").and_then(|v| v.as_f64())?;
        Some(ScopedUsageWindow {
            label,
            used_fraction: (utilization / 100.0) as f32,
            resets_at: parse_when(w.get("resets_at")),
            scope,
            credit_budget_fraction: None,
            models: Vec::new(),
        })
    };
    let mut windows = Vec::new();
    for (key, label) in [("five_hour", "Session"), ("seven_day", "Week")] {
        if let Some(w) = body
            .get(key)
            .and_then(|w| window(w, label.to_string(), UsageWindowScope::AccountWide))
        {
            windows.push(w);
        }
    }
    // Sorted so the order never depends on the JSON map's iteration order.
    let mut weekly: Vec<(&str, &serde_json::Value)> = body
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| Some((key.strip_prefix("seven_day_")?, value)))
        .collect();
    weekly.sort_by_key(|(suffix, _)| *suffix);
    for (suffix, value) in weekly {
        let (label, scope) = if suffix == "overage_included" {
            ("Week (overage included)".to_string(), UsageWindowScope::AccountWide)
        } else {
            let family = suffix
                .split('_')
                .filter(|word| !word.is_empty())
                .map(|word| {
                    let mut chars = word.chars();
                    chars
                        .next()
                        .map(|c| c.to_ascii_uppercase().to_string() + chars.as_str())
                        .unwrap_or_default()
                })
                .collect::<Vec<_>>()
                .join(" ");
            (format!("{family} Week"), UsageWindowScope::ModelFamily(family))
        };
        if let Some(w) = window(value, label, scope) {
            windows.push(w);
        }
    }
    claude_limit_windows(body, &mut windows);
    // The credit budget rides along with rate windows; alone it is not a
    // snapshot (the UI then says "Usage unavailable").
    if !windows.is_empty()
        && let Some(extra) = body
            .get("extra_usage")
            .filter(|e| e.get("is_enabled").and_then(|v| v.as_bool()) != Some(false))
    {
        let spent = extra
            .get("utilization")
            .and_then(|v| v.as_f64())
            .map(|percent| percent / 100.0)
            .or_else(|| {
                let limit = extra.get("monthly_limit").and_then(|v| v.as_f64())?;
                let used = extra.get("used_credits").and_then(|v| v.as_f64())?;
                (limit > 0.0).then_some(used / limit)
            });
        if let Some(spent) = spent {
            windows.push(ScopedUsageWindow {
                label: "Extra usage".to_string(),
                used_fraction: spent as f32,
                resets_at: parse_when(extra.get("resets_at")),
                scope: UsageWindowScope::AccountWide,
                credit_budget_fraction: Some(spent as f32),
                models: Vec::new(),
            });
        }
    }
    (!windows.is_empty()).then_some(UsageSnapshot {
        windows,
        plan_label: None,
        stale_for: None,
        observed_age: Duration::ZERO,
    })
}

/// Weekly windows that Claude's usage endpoint reports only in its `limits`
/// list, appended to `windows`. A model-scoped weekly limit, such as Fable's
/// (`{"kind": "weekly_scoped", "scope": {"model": {"display_name": "Fable"}},
/// "percent_precise": 2.9}`, seen 2026-12-03 with no `seven_day_fable` key),
/// becomes a `"Fable Week"` window scoped to that family, so Fable chats are
/// capped on it and other models are not. A family that a `seven_day_<x>` bucket
/// already gave is not added twice. `weekly_all` fills in `"Week"` only when
/// `seven_day` was missing. The limit is read whatever its `is_active` says, because
/// an inactive limit can still fill. A limit with no model scope (a surface-only
/// one, say) is skipped, because nothing yet says which work it limits.
/// The family word of a Claude model name or id, capitalized: "Opus 4" and
/// "claude-fable-5-1" give "Opus" and "Fable", so a limit matches every
/// version of its family. `None` when the name has no word but "claude".
fn claude_family_word(name: &str) -> Option<String> {
    let word = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .find(|tok| {
            !tok.is_empty()
                && tok.chars().any(|c| c.is_ascii_alphabetic())
                && !tok.eq_ignore_ascii_case("claude")
                && !(tok.starts_with(['v', 'V']) && tok[1..].chars().all(|c| c.is_ascii_digit()))
        })?
        .to_ascii_lowercase();
    let mut chars = word.chars();
    let first = chars.next()?.to_ascii_uppercase();
    Some(std::iter::once(first).chain(chars).collect())
}

fn claude_limit_windows(body: &serde_json::Value, windows: &mut Vec<ScopedUsageWindow>) {
    let Some(limits) = body.get("limits").and_then(|v| v.as_array()) else {
        return;
    };
    for limit in limits {
        let Some(used) = limit
            .get("percent_precise")
            .and_then(|v| v.as_f64())
            .or_else(|| limit.get("percent").and_then(|v| v.as_f64()))
        else {
            continue;
        };
        let (label, scope) = match limit.get("kind").and_then(|v| v.as_str()) {
            Some("weekly_all") => {
                if windows.iter().any(|w| w.label == "Week") {
                    continue;
                }
                ("Week".to_string(), UsageWindowScope::AccountWide)
            }
            Some("weekly_scoped") => {
                let model = limit.get("scope").and_then(|s| s.get("model"));
                let Some(family) = model
                    .and_then(|m| m.get("display_name").or_else(|| m.get("id")))
                    .and_then(|v| v.as_str())
                    .and_then(claude_family_word)
                else {
                    continue;
                };
                let family = family.as_str();
                let known = windows.iter().any(|w| {
                    matches!(&w.scope, UsageWindowScope::ModelFamily(f) if f.eq_ignore_ascii_case(family))
                });
                if known {
                    continue;
                }
                (format!("{family} Week"), UsageWindowScope::ModelFamily(family.to_string()))
            }
            _ => continue,
        };
        windows.push(ScopedUsageWindow {
            label,
            used_fraction: (used / 100.0) as f32,
            resets_at: parse_when(limit.get("resets_at")),
            scope,
            credit_budget_fraction: None,
            models: Vec::new(),
        });
    }
}

/// The billing-cycle window from Cursor's `GetCurrentPeriodUsage`. The blended
/// percent is derived from spend/limit in cents: the payload's own
/// `totalPercentUsed` disagrees with the number Cursor's UI narrates ("You've
/// used 72% of your included usage" against `totalSpend`/`limit`, not the
/// precomputed 11.5). proto3 JSON omits zero-valued fields, so an absent
/// `limit` means unusable, not 0% — a synthetic 0% would render a healthy bar
/// for an account whose usage nobody knows.
fn cursor_usage_window(body: &serde_json::Value) -> Option<AgentUsageWindow> {
    let plan = body.get("planUsage")?;
    let limit = plan.get("limit").and_then(|v| v.as_f64())?;
    if limit <= 0.0 {
        return None;
    }
    let used = plan
        .get("totalSpend")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    Some(AgentUsageWindow {
        label: "Month".to_string(),
        used_fraction: (used / limit) as f32,
        resets_at: json_ms(body.get("billingCycleEnd")),
    })
}

/// Extract member model names from an Antigravity group's `description`, e.g.
/// `"Models within this group: Gemini 4 Neon, Gemini 4 Carbon"`.
fn parse_antigravity_group_models(description: Option<&str>) -> Vec<String> {
    let Some(desc) = description else {
        return Vec::new();
    };
    let Some((_, list)) = desc.split_once(':') else {
        return Vec::new();
    };
    list.split(',')
        .map(|entry| entry.trim().trim_end_matches('.').trim())
        .filter(|entry| !entry.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// Normalize Antigravity's sentinel epoch-zero timestamp (`1970-01-01T00:00:00Z`)
/// on untouched buckets to `None`, while preserving real non-zero past reset
/// timestamps so stale-window checks still fire.
fn parse_antigravity_reset(value: Option<&serde_json::Value>) -> Option<DateTime<Utc>> {
    let dt = parse_when(value)?;
    if dt == DateTime::<Utc>::UNIX_EPOCH {
        None
    } else {
        Some(dt)
    }
}

/// Windows from `agy /usage`. Every Antigravity group (e.g. `Gemini Models`,
/// `Claude and GPT models`, or per-model groups if split further) is scoped to
/// its own `UsageWindowScope::ModelFamily` with its member models preserved so
/// an exhausted group does not block models in another group.
fn parse_antigravity_usage(body: &serde_json::Value) -> Option<UsageSnapshot> {
    let groups = body
        .get("command")
        .and_then(|c| c.get("data"))
        .and_then(|d| d.get("groups"))
        .and_then(|g| g.as_array())?;

    let mut windows = Vec::new();

    for group in groups {
        let group_name = group
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        let Some(buckets) = group.get("buckets").and_then(|v| v.as_array()) else {
            continue;
        };
        if buckets.is_empty() {
            continue;
        }
        let models = parse_antigravity_group_models(
            group.get("description").and_then(|v| v.as_str()),
        );
        let scope = if group_name.is_empty() {
            // An unnamed group cannot be scoped to a model family; fail closed.
            UsageWindowScope::AccountWide
        } else {
            UsageWindowScope::ModelFamily(group_name.to_string())
        };

        let mut five_hour = Vec::new();
        let mut weekly = Vec::new();
        let mut other = Vec::new();

        for bucket in buckets {
            // Fail closed on missing, non-numeric, non-finite, or out-of-range
            // remaining_fraction rather than silently defaulting to 1.0 (0% used).
            let remaining = bucket.get("remaining_fraction").and_then(|v| v.as_f64())?;
            if !remaining.is_finite() || !(0.0..=1.0).contains(&remaining) {
                return None;
            }
            let used_fraction = (1.0 - remaining).clamp(0.0, 1.0) as f32;
            let resets_at = parse_antigravity_reset(bucket.get("reset_time"));
            let window_str = bucket.get("window").and_then(|v| v.as_str()).unwrap_or("");
            let bucket_name = bucket
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            let contains_group = !group_name.is_empty()
                && bucket_name
                    .to_ascii_lowercase()
                    .contains(&group_name.to_ascii_lowercase());

            let label = match window_str {
                "5h" if !group_name.is_empty() && !contains_group => {
                    format!("{group_name} · 5h")
                }
                "5h" if group_name.is_empty() => "5h".to_string(),
                "weekly" if !group_name.is_empty() && !contains_group => {
                    format!("{group_name} · Week")
                }
                "weekly" if group_name.is_empty() => "Week".to_string(),
                _ if bucket_name.is_empty() => group_name.to_string(),
                _ if group_name.is_empty() || contains_group => bucket_name.to_string(),
                _ => format!("{group_name} · {bucket_name}"),
            };
            if label.trim().is_empty() {
                return None;
            }

            let entry = ScopedUsageWindow {
                label,
                used_fraction,
                resets_at,
                scope: scope.clone(),
                credit_budget_fraction: None,
                models: models.clone(),
            };
            match window_str {
                "5h" => five_hour.push(entry),
                "weekly" => weekly.push(entry),
                _ => other.push(entry),
            }
        }

        windows.extend(five_hour);
        windows.extend(weekly);
        windows.extend(other);
    }

    (!windows.is_empty()).then_some(UsageSnapshot {
        windows,
        plan_label: None,
        stale_for: None,
        observed_age: Duration::ZERO,
    })
}

fn detect_antigravity_email() -> Option<String> {
    let gemini_home = mast_harness::antigravity_home().ok()?;
    let cli_dir = gemini_home.join("antigravity-cli");
    let mut log_paths = Vec::new();
    let cli_log = cli_dir.join("cli.log");
    if cli_log.exists() {
        log_paths.push(cli_log);
    }
    if let Ok(entries) = std::fs::read_dir(cli_dir.join("log")) {
        let mut log_files: Vec<_> = entries
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("cli-") && n.ends_with(".log"))
            })
            .collect();
        log_files.sort_by_key(|e| std::cmp::Reverse(e.metadata().and_then(|m| m.modified()).ok()));
        for file in log_files.into_iter().take(5) {
            log_paths.push(file.path());
        }
    }

    for path in log_paths {
        if let Ok(file) = std::fs::File::open(&path) {
            use std::io::{BufRead, BufReader};
            let reader = BufReader::new(file);
            for line in reader.lines().map_while(Result::ok).take(500) {
                if let Some(email) = extract_email_from_log_line(&line) {
                    return Some(email);
                }
            }
        }
    }
    None
}

fn extract_email_from_log_line(line: &str) -> Option<String> {
    for prefix in [
        "OAuth: authenticated successfully as ",
        "consumerOAuth: authenticated successfully as ",
        "applyAuthResult: email=",
    ] {
        if let Some(idx) = line.find(prefix) {
            let rest = &line[idx + prefix.len()..];
            let email: String = rest
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != ',')
                .collect();
            if email.contains('@') && email.contains('.') {
                return Some(email);
            }
        }
    }
    None
}

/// Unix-millis timestamp arriving as a JSON number or proto3 int64 string.
fn json_ms(value: Option<&serde_json::Value>) -> Option<DateTime<Utc>> {
    let ms = match value? {
        serde_json::Value::Number(n) => n.as_i64()?,
        serde_json::Value::String(s) => s.parse::<i64>().ok()?,
        _ => return None,
    };
    DateTime::<Utc>::from_timestamp_millis(ms)
}

pub(crate) fn scan_openai_url(output: &str) -> Option<String> {
    let start = output.find("https://auth.openai.com/")?;
    let rest = &output[start..];
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    Some(rest[..end].to_string())
}

/// Path of the no-op "browser" script `start_codex_login` hands the CLI via
/// `BROWSER` so `codex login` doesn't open a second authorization tab (the
/// app opens the one tab). Unix only — `webbrowser` only consults `BROWSER`
/// on unix; elsewhere the CLI's own open is left as-is.
#[cfg(unix)]
pub(crate) fn ensure_noop_browser(root: &Path) -> Option<PathBuf> {
    const SCRIPT: &str = "#!/bin/sh\nexit 0\n";
    let path = root.join(".noop-browser");
    if std::fs::read_to_string(&path).ok().as_deref() != Some(SCRIPT) {
        std::fs::write(&path, SCRIPT).ok()?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).ok()?;
    }
    Some(path)
}

/// First JSONL frame with the given `ev` in a cursor-shim output accumulator.
fn scan_shim_event(output: &str, ev: &str) -> Option<serde_json::Value> {
    output.lines().find_map(|line| {
        let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
        (v.get("ev").and_then(|e| e.as_str()) == Some(ev)).then_some(v)
    })
}

fn scan_cursor_url(output: &str) -> Option<String> {
    str_field(&scan_shim_event(output, "auth-url")?, "url")
}

fn scan_shim_fatal(output: &str) -> Option<String> {
    str_field(&scan_shim_event(output, "fatal")?, "message")
}

pub(crate) type LoginChildHandles = (
    Arc<Mutex<Option<mast_harness::process::Child>>>,
    Arc<Mutex<String>>,
    Arc<Mutex<Option<Option<i32>>>>,
);

/// Wire a spawned login child: both pipes accumulate into one output buffer
/// (the URL can land on either stream), and a monitor polls `try_wait` so the
/// child is reaped without owning it — the cancel path needs concurrent kill
/// access.
pub(crate) fn wire_login_child(mut child: mast_harness::process::Child) -> LoginChildHandles {
    let output = Arc::new(Mutex::new(String::new()));
    for pipe in [
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Send + Unpin>),
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Send + Unpin>),
    ]
    .into_iter()
    .flatten()
    {
        let sink = output.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut pipe = pipe;
            let mut buf = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                lock(&sink).push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        });
    }
    let child = Arc::new(Mutex::new(Some(child)));
    let exit: Arc<Mutex<Option<Option<i32>>>> = Arc::new(Mutex::new(None));
    {
        let child = child.clone();
        let exit = exit.clone();
        tokio::spawn(async move {
            loop {
                {
                    let mut slot = lock(&child);
                    match slot.as_mut().map(|c| c.try_wait()) {
                        None => break,
                        Some(Ok(Some(status))) => {
                            *lock(&exit) = Some(status.code());
                            *slot = None;
                            break;
                        }
                        Some(Ok(None)) => {}
                        Some(Err(_)) => {
                            *lock(&exit) = Some(None);
                            *slot = None;
                            break;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        });
    }
    (child, output, exit)
}

/// Wait briefly for the login child to print its authorize URL (empty when it
/// exits or stays silent past the deadline — the flow still completes via
/// poll; the UI just can't offer an open-browser button).
async fn await_login_url(
    output: &Arc<Mutex<String>>,
    exit: &Arc<Mutex<Option<Option<i32>>>>,
    scan: fn(&str) -> Option<String>,
) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(url) = scan(&lock(output)) {
            break url;
        }
        if lock(exit).is_some() || Instant::now() > deadline {
            break String::new();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Minimal percent-encoding for OAuth query params (matches `encodeURIComponent`
/// for the constant inputs used here).
fn urlencode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 3);
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Atomic write via a same-dir temp file + rename; `secret` = 0600 from birth.
pub(crate) fn write_file_atomic(
    file: &Path,
    bytes: &[u8],
    secret: bool,
) -> Result<(), EngineError> {
    let tmp = file.with_extension(format!("tmp-{}", std::process::id()));
    {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        if secret {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut handle = options.open(&tmp)?;
        handle.write_all(bytes)?;
    }
    std::fs::rename(&tmp, file)?;
    Ok(())
}

#[cfg(test)]
impl AgentAccounts {
    pub(crate) fn quota_test_slot(&self, harness: HarnessId) -> String {
        let key = "quota-fixture";
        let id = slot_id_for(harness, key);
        self.write_slot(&Slot {
            id: id.clone(),
            harness,
            account_key: key.into(),
            profile: SlotProfile {
                email: "quota-fixture@example.test".into(),
                display_name: None,
                organization: None,
                plan: None,
                auth_kind: AgentAuthKind::Oauth,
            },
            credentials: serde_json::json!({}),
            claude_config: None,
            saved_at: now_ms(),
            created_at: None,
            promoted_to: None,
        })
        .unwrap();
        id
    }

    pub(crate) fn quota_test_cache(
        &self,
        harness: HarnessId,
        managed_id: Option<&str>,
        windows: Vec<AgentUsageWindow>,
        expired: bool,
    ) {
        let slug = harness_slug(harness);
        let key = match managed_id {
            Some(id) => format!("managed:{slug}:{id}"),
            None => format!("{slug}:quota-fixture"),
        };
        let now = Instant::now();
        let at = if expired { now - USAGE_TTL } else { now };
        lock(&self.inner.usage_cache).insert(
            key,
            (
                Some(UsageSnapshot::account_wide(windows, None)),
                at,
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broker_usage_bindings_require_identified_provider_pools() {
        let first_id = "741e2d08-eae4-40c1-bc4b-415edc19371f";
        let second_id = "8c1bdfdc-5ca8-4378-9376-d0be07b2aada";
        let account = |kind| serde_json::json!({
            "account": {"uuid": first_id},
            "organization": {"uuid": second_id, "organization_type": kind}
        });
        let generation = quota_login_generation("synthetic-claude-token");
        let personal = claude_profile_quota_account(&account("claude_max"), generation).unwrap();
        assert!(claude_profile_quota_account(&account("claude_pro"), generation) == Some(personal));
        let team = account("claude_team");
        let seat = claude_profile_quota_account(&team, generation).unwrap();
        assert!(seat == personal);
        let rotated = claude_profile_quota_account(&team, quota_login_generation("renewed")).unwrap();
        assert!(seat != rotated && seat.same_pool(&rotated));
        let mut teammate = team.clone();
        teammate["account"]["uuid"] = serde_json::json!(second_id);
        let teammate = claude_profile_quota_account(&teammate, generation).unwrap();
        assert!(!seat.same_pool(&teammate));
        let mut malformed = team;
        malformed["organization"]["uuid"] = serde_json::json!("invalid");
        assert!(claude_profile_quota_account(&malformed, generation).is_none());
        assert!(claude_profile_quota_account(&account("claude_enterprise"), generation).is_none());
        assert!(claude_profile_quota_account(&serde_json::Value::Null, generation).is_none());

        let auth = |workspace, access| serde_json::json!({
            "tokens": {"account_id": workspace, "access_token": access}
        });
        let first = codex_probe_account(&auth(first_id, "synthetic-codex-token")).unwrap();
        let other_pool = codex_probe_account(&auth(second_id, "synthetic-codex-token")).unwrap();
        let rotated = codex_probe_account(&auth(first_id, "synthetic-new-token")).unwrap();
        assert!(first != other_pool);
        assert!(first != rotated);
        assert!(codex_probe_account(&auth("unverified", "synthetic-codex-token")).is_none());
    }

    /// A local usage service answering with `reply` (status, body, Retry-After
    /// seconds), counting requests.
    async fn fake_claude_usage(
        reply: Arc<Mutex<(u16, &'static str, u64)>>,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/usage", listener.local_addr().unwrap());
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = count.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buffer = [0u8; 4096];
                let _ = stream.read(&mut buffer).await;
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (status, body, retry_after) = *lock(&reply);
                let response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\nretry-after: {retry_after}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        (url, count)
    }

    const USAGE_OK: &str = r#"{"five_hour":{"utilization":40.0,"resets_at":null},"seven_day":{"utilization":20.0,"resets_at":null}}"#;
    const USAGE_LIMITED: &str = r#"{"error":{"type":"rate_limit_error"}}"#;

    /// Accounts probing a fake usage service, and its request count.
    async fn gated_accounts(
        home: &Path,
        reply: Arc<Mutex<(u16, &'static str, u64)>>,
    ) -> (AgentAccounts, Arc<std::sync::atomic::AtomicUsize>) {
        let accounts = AgentAccounts::new(AgentAccountsConfig {
            data_dir: home.join("data"),
            claude_config_dir: home.join("claude"),
            claude_config_file: home.join("claude.json"),
            codex_home: home.join("codex"),
            cursor_sdk_auth_file: home.join("cursor.json"),
        });
        let (url, asked) = fake_claude_usage(reply).await;
        accounts.set_usage_urls(&url, &url);
        (accounts, asked)
    }

    /// Make the token's last good reading `age` old.
    fn age_reading(accounts: &AgentAccounts, token: &str, age: Duration) {
        let at = Instant::now().checked_sub(age).unwrap();
        lock(&accounts.inner.claude_usage_gates).get_mut(token).unwrap().last_good.as_mut().unwrap().1 = at;
    }

    #[tokio::test]
    async fn a_rate_limited_claude_token_backs_off_and_keeps_its_last_reading() {
        let home = tempfile::tempdir().unwrap();
        let reply = Arc::new(Mutex::new((429, USAGE_LIMITED, 0)));
        let (accounts, asked) = gated_accounts(home.path(), reply.clone()).await;
        let asked = || asked.load(std::sync::atomic::Ordering::SeqCst);

        // No reading yet: the 429 says why, and the token is left alone.
        let err = accounts.claude_usage_request("cold").await.unwrap_err();
        assert!(err.contains("rate limited"), "{err}");
        assert!(accounts.claude_usage_request("cold").await.is_err());
        assert_eq!(asked(), 1, "a backed-off token is not asked again");

        // A fresh reading is reused instead of asking again.
        *lock(&reply) = (200, USAGE_OK, 0);
        let first = accounts.claude_usage_request("warm").await.unwrap().unwrap();
        assert_eq!(first.windows.len(), 2);
        assert!(first.stale_for.is_none());
        age_reading(&accounts, "warm", Duration::from_secs(50));
        *lock(&reply) = (429, USAGE_LIMITED, 0);
        let cached = accounts.claude_usage_request("warm").await.unwrap().unwrap();
        assert!(cached.observed_age >= Duration::from_secs(50));
        assert!(cached.stale_for.is_none());
        assert_eq!(asked(), 2);

        // Once it is due again, a 429 serves the last good reading, marked
        // with its age, and backs off.
        age_reading(&accounts, "warm", CLAUDE_USAGE_MIN_GAP);
        let kept = accounts.claude_usage_request("warm").await.unwrap().unwrap();
        assert_eq!(kept.windows[0].used_fraction, 0.4);
        assert!(kept.stale_for.is_some_and(|age| age >= CLAUDE_USAGE_MIN_GAP));
        assert_eq!(asked(), 3);
        assert!(accounts.claude_usage_request("warm").await.unwrap().unwrap().stale_for.is_some());
        assert_eq!(asked(), 3, "the back-off holds the next read");

        // Past the stale limit the back-off reports the limit instead.
        age_reading(&accounts, "warm", CLAUDE_STALE_LIMIT);
        assert!(accounts.claude_usage_request("warm").await.unwrap_err().contains("rate limited"));
        assert_eq!(asked(), 3);
    }

    #[tokio::test]
    async fn a_managed_probe_never_serves_a_stale_rate_limited_reading_as_current() {
        let home = tempfile::tempdir().unwrap();
        let reply = Arc::new(Mutex::new((200, USAGE_OK, 0)));
        let (accounts, _) = gated_accounts(home.path(), reply.clone()).await;
        // Never the real Keychain: the credentials come from the home's file.
        #[derive(Debug)]
        struct NoKeychain;
        impl crate::managed_accounts::HomeCredentialStore for NoKeychain {
            fn available(&self) -> bool {
                false
            }
            fn put(&self, _service: &str, _secret: &str) -> Result<(), EngineError> {
                Ok(())
            }
            fn delete(&self, _service: &str) {}
        }
        let mut config = crate::managed_accounts::ManagedAccountsConfig::new(
            home.path(),
            home.path().join("default-claude"),
            home.path().join("default-codex"),
        );
        config.credential_store = Arc::new(NoKeychain);
        let managed = ManagedAccounts::new(config);
        let id = managed.create(HarnessId::ClaudeCode, "Work").unwrap().id;
        let login = managed.home_of(HarnessId::ClaudeCode, &id);
        std::fs::create_dir_all(&login).unwrap();
        std::fs::write(
            login.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"managed-token","refreshToken":"r"}}"#,
        )
        .unwrap();

        // A good read fills the token's gate; the probe's own result is not the point.
        let _ = accounts
            .quota_probe_managed(&managed, HarnessId::ClaudeCode, &id)
            .await;
        *lock(&reply) = (429, USAGE_LIMITED, 0);
        age_reading(&accounts, "managed-token", CLAUDE_USAGE_MIN_GAP);
        let probed = accounts
            .quota_probe_managed(&managed, HarnessId::ClaudeCode, &id)
            .await;
        assert!(matches!(
            probed,
            Err(ProbeError::ClaudeUsageRateLimited(_)
                | ProbeError::ClaudeUsageRateLimitedCached { .. })
        ));
    }

    #[tokio::test]
    async fn a_cached_list_serves_the_last_reading_across_a_restart() {
        let home = tempfile::tempdir().unwrap();
        let reply = Arc::new(Mutex::new((200, USAGE_OK, 0)));
        let (accounts, asked) = gated_accounts(home.path(), reply.clone()).await;
        let asked = || asked.load(std::sync::atomic::Ordering::SeqCst);
        let slot = claude_test_slot("team", "token");
        let key = "claude-code:team";
        let cached = |accounts: &AgentAccounts| {
            let accounts = accounts.clone();
            let slot = slot.clone();
            async move { accounts.usage_for(HarnessId::ClaudeCode, &slot, true, false).await }
        };

        assert!(cached(&accounts).await.is_none(), "nothing read yet");

        // Past the list cache's TTL a cached list still shows the forced
        // reading, marked with its age.
        let forced = accounts.usage_for(HarnessId::ClaudeCode, &slot, true, true).await.unwrap();
        assert_eq!(forced.windows.len(), 2);
        lock(&accounts.inner.usage_cache).clear();
        let kept = cached(&accounts).await.unwrap();
        assert_eq!(kept.windows[0].used_fraction, 0.4);
        assert!(kept.stale_for.is_some());

        // A restarted engine still has it, without asking the service.
        assert_eq!(asked(), 1);
        let (restarted, restarted_asked) = gated_accounts(home.path(), reply.clone()).await;
        assert_eq!(cached(&restarted).await.unwrap().windows.len(), 2);
        assert_eq!(restarted_asked.load(std::sync::atomic::Ordering::SeqCst), 0);

        // A window that has reset since is dropped.
        lock(&restarted.inner.last_readings).get_mut(key).unwrap().windows[0].resets_at = Some(Utc::now() - chrono::Duration::seconds(1));
        assert_eq!(cached(&restarted).await.unwrap().windows.len(), 1);

        // Past the limit it is not served.
        lock(&restarted.inner.last_readings).get_mut(key).unwrap().read_at_ms -= LAST_READING_LIMIT.as_millis() as i64;
        assert!(cached(&restarted).await.is_none());

        // The quota broker's probes go through the token gate, which a cached
        // list reads too.
        restarted.claude_usage_request("token").await.unwrap().unwrap();
        assert_eq!(cached(&restarted).await.unwrap().windows.len(), 2);

        // A rejected token forgets its saved reading, on disk too.
        restarted.usage_for(HarnessId::ClaudeCode, &slot, true, true).await.unwrap();
        lock(&restarted.inner.usage_cache).clear();
        age_reading(&restarted, "token", CLAUDE_USAGE_MIN_GAP);
        *lock(&reply) = (401, "{}", 0);
        assert!(restarted.usage_for(HarnessId::ClaudeCode, &slot, true, true).await.is_none());
        lock(&restarted.inner.usage_cache).clear();
        assert!(cached(&restarted).await.is_none());
        let (again, _) = gated_accounts(home.path(), reply).await;
        assert!(cached(&again).await.is_none());
    }

    #[tokio::test]
    async fn a_huge_retry_after_is_capped_at_the_longest_back_off() {
        let home = tempfile::tempdir().unwrap();
        let reply = Arc::new(Mutex::new((429, USAGE_LIMITED, 86_400)));
        let (accounts, _) = gated_accounts(home.path(), reply).await;
        assert!(accounts.claude_usage_request("token").await.is_err());
        let until = lock(&accounts.inner.claude_usage_gates)["token"].blocked_until.unwrap();
        assert!(until <= Instant::now() + CLAUDE_BACKOFF_MAX, "a day-long Retry-After is capped");
    }

    #[tokio::test]
    async fn a_rejected_token_is_reported_through_the_gate_and_forgets_its_reading() {
        let home = tempfile::tempdir().unwrap();
        let reply = Arc::new(Mutex::new((200, USAGE_OK, 0)));
        let (accounts, asked) = gated_accounts(home.path(), reply.clone()).await;
        assert!(accounts.claude_usage_request("token").await.unwrap().is_some());

        // Due again and rejected: the rejection is returned, never the old reading.
        age_reading(&accounts, "token", CLAUDE_USAGE_MIN_GAP);
        *lock(&reply) = (401, "{}", 0);
        assert_eq!(accounts.claude_usage_request("token").await.unwrap_err(), TOKEN_REJECTED);
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 2);

        // A later 429 has no reading from before the rejection to serve.
        *lock(&reply) = (429, USAGE_LIMITED, 0);
        assert!(accounts.claude_usage_request("token").await.unwrap_err().contains("rate limited"));
        *lock(&reply) = (403, "{}", 0);
        lock(&accounts.inner.claude_usage_gates).get_mut("token").unwrap().blocked_until = None;
        assert_eq!(accounts.claude_usage_request("token").await.unwrap_err(), TOKEN_REJECTED);
    }

    #[tokio::test]
    async fn local_sign_in_status_cache_is_invalidated() {
        let home = tempfile::tempdir().unwrap();
        let config = AgentAccountsConfig {
            data_dir: home.path().join("data"),
            claude_config_dir: home.path().join("claude"),
            claude_config_file: home.path().join("claude.json"),
            codex_home: home.path().join("codex"),
            cursor_sdk_auth_file: home.path().join("cursor.json"),
        };
        std::fs::create_dir_all(&config.codex_home).unwrap();
        let accounts = AgentAccounts::new(config.clone());
        assert_eq!(accounts.local_sign_in_status(HarnessId::Codex).await, LocalSignInStatus::SignedOut);
        std::fs::write(config.codex_auth_file(), r#"{"tokens":{"id_token":"fixture"}}"#).unwrap();
        assert_eq!(accounts.local_sign_in_status(HarnessId::Codex).await, LocalSignInStatus::SignedOut);
        accounts.invalidate_local_sign_in_status();
        assert_eq!(accounts.local_sign_in_status(HarnessId::Codex).await, LocalSignInStatus::SignedIn);
        std::fs::write(config.codex_auth_file(), "{").unwrap();
        accounts.invalidate_local_sign_in_status();
        assert_eq!(accounts.local_sign_in_status(HarnessId::Codex).await, LocalSignInStatus::Unknown);
        assert_eq!(accounts.local_sign_in_status(HarnessId::ClaudeCode).await, LocalSignInStatus::SignedOut);
        std::fs::create_dir_all(&config.claude_config_dir).unwrap();
        std::fs::write(&config.claude_config_file, r#"{"oauthAccount":{"emailAddress":"fixture@example.test"}}"#).unwrap();
        std::fs::write(config.claude_creds_file(), r#"{"claudeAiOauth":{"accessToken":"fixture"}}"#).unwrap();
        accounts.invalidate_local_sign_in_status();
        assert_eq!(accounts.local_sign_in_status(HarnessId::ClaudeCode).await, LocalSignInStatus::SignedIn);
    }

    fn claude_test_accounts() -> (tempfile::TempDir, AgentAccounts, AgentAccountsConfig) {
        let home = tempfile::tempdir().unwrap();
        let config = AgentAccountsConfig {
            data_dir: home.path().join("data"),
            claude_config_dir: home.path().join("claude"),
            claude_config_file: home.path().join("claude.json"),
            codex_home: home.path().join("codex"),
            cursor_sdk_auth_file: home.path().join("cursor.json"),
        };
        std::fs::create_dir_all(&config.claude_config_dir).unwrap();
        std::fs::write(&config.claude_config_file, serde_json::json!({
            "oauthAccount": {"accountUuid": "active", "emailAddress": "active@example.test"},
            "userID": "fixture-user", "other": "preserved"
        }).to_string()).unwrap();
        std::fs::write(config.claude_creds_file(), serde_json::json!({
            "claudeAiOauth": {"accessToken": "expired"},
            "trustedDeviceToken": "device", "mcpOAuth": {"server": "shared"}
        }).to_string()).unwrap();
        let accounts = AgentAccounts::new(config.clone());
        (home, accounts, config)
    }

    fn claude_test_slot(key: &str, token: &str) -> Slot {
        Slot {
            id: slot_id_for(HarnessId::ClaudeCode, key),
            harness: HarnessId::ClaudeCode,
            account_key: key.into(),
            profile: SlotProfile {
                email: format!("{key}@example.test"), display_name: None,
                organization: None, plan: None, auth_kind: AgentAuthKind::Oauth,
            },
            credentials: serde_json::json!({"claudeAiOauth": {"accessToken": token}}),
            claude_config: None, saved_at: now_ms(), created_at: None, promoted_to: None,
        }
    }

    #[tokio::test]
    async fn claude_reauthentication_updates_live_login_and_snapshot() {
        let (_home, accounts, config) = claude_test_accounts();
        accounts.list(false).await.unwrap();
        accounts.save_claude_login(&claude_test_slot("active", "renewed")).await.unwrap();
        let snapshot = accounts.list(false).await.unwrap();
        assert!(snapshot.accounts.iter().any(|account| account.active && account.id == slot_id_for(HarnessId::ClaudeCode, "active")));
        let live = read_json(&config.claude_creds_file()).unwrap();
        assert_eq!(live["claudeAiOauth"]["accessToken"], "renewed");
        assert_eq!(live["trustedDeviceToken"], "device");
        assert_eq!(live["mcpOAuth"]["server"], "shared");
        let slot = accounts.read_slots(HarnessId::ClaudeCode).pop().unwrap();
        assert_eq!(slot.credentials, live);
        let identity = read_json(&config.claude_config_file).unwrap();
        assert_eq!(identity["userID"], "fixture-user");
        assert_eq!(identity["other"], "preserved");
    }

    #[tokio::test]
    async fn claude_sign_in_for_another_account_preserves_switching() {
        let (_home, accounts, config) = claude_test_accounts();
        accounts.list(false).await.unwrap();
        accounts.save_claude_login(&claude_test_slot("other", "other-token")).await.unwrap();
        accounts.list(false).await.unwrap();
        assert_eq!(read_json(&config.claude_creds_file()).unwrap()["claudeAiOauth"]["accessToken"], "expired");
        accounts.activate(HarnessId::ClaudeCode, &slot_id_for(HarnessId::ClaudeCode, "other")).await.unwrap();
        let live = read_json(&config.claude_creds_file()).unwrap();
        assert_eq!(live["claudeAiOauth"]["accessToken"], "other-token");
        assert_eq!(live["mcpOAuth"]["server"], "shared");
        accounts.activate(HarnessId::ClaudeCode, &slot_id_for(HarnessId::ClaudeCode, "active")).await.unwrap();
        let live = read_json(&config.claude_creds_file()).unwrap();
        assert_eq!(live["claudeAiOauth"]["accessToken"], "expired");
        assert_eq!(live["mcpOAuth"]["server"], "shared");
        assert_eq!(live["trustedDeviceToken"], "device");
    }

    #[test]
    fn plan_labels() {
        assert_eq!(
            claude_plan(Some("claude_max"), Some("default_claude_max_20x")).as_deref(),
            Some("Max 20×")
        );
        assert_eq!(
            claude_plan(Some("claude_pro"), None).as_deref(),
            Some("Pro")
        );
        assert_eq!(
            claude_plan(Some("claude_team"), Some("weird")).as_deref(),
            Some("Team")
        );
        assert_eq!(claude_plan(Some("free"), None), None);
        assert_eq!(codex_plan(Some("plus")).as_deref(), Some("ChatGPT Plus"));
        assert_eq!(codex_plan(Some("free")).as_deref(), Some("ChatGPT Free"));
        assert_eq!(codex_plan(None), None);
    }

    #[test]
    fn codex_window_labels_track_the_window_span() {
        // Codex free tier: one 30-day window (observed live:
        // limit_window_seconds = 2_592_000) — NOT a week.
        assert_eq!(codex_window_label(2_592_000), "Month");
        // Plus: 5-hour primary + weekly secondary.
        assert_eq!(codex_window_label(18_000), "Session");
        assert_eq!(codex_window_label(604_800), "Week");
        // Unknown/absent span falls back to the shortest label.
        assert_eq!(codex_window_label(0), "Session");
    }

    const CODEX_PROLITE_WEEK_ONLY: &str = r#"{"plan_type":"self_serve_business_prolite","rate_limit":{"primary_window":null,"secondary_window":{"used_percent":0,"limit_window_seconds":604800,"reset_at":null}}}"#;
    const CODEX_PLUS_BROKEN_WEEK: &str = r#"{"plan_type":"plus","rate_limit":{"primary_window":{"used_percent":25.0,"limit_window_seconds":18000},"secondary_window":{}}}"#;
    const CODEX_FREE_MONTH_ONLY: &str = r#"{"plan_type":"free","rate_limit":{"primary_window":{"used_percent":3.0,"limit_window_seconds":2592000}}}"#;
    const CODEX_NO_WINDOWS: &str = r#"{"plan_type":"plus","rate_limit":{"primary_window":null}}"#;

    /// The broker's Codex probe of `body`, served by a local usage service.
    async fn codex_quota_probe(
        body: &'static str,
    ) -> Result<Vec<ScopedUsageWindow>, ProbeError> {
        let home = tempfile::tempdir().unwrap();
        let reply = Arc::new(Mutex::new((200, body, 0)));
        let (accounts, _) = gated_accounts(home.path(), reply).await;
        std::fs::create_dir_all(home.path().join("codex")).unwrap();
        std::fs::write(
            home.path().join("codex").join("auth.json"),
            r#"{"tokens":{"access_token":"tok","account_id":"acct"}}"#,
        )
        .unwrap();
        accounts
            .quota_probe(HarnessId::Codex)
            .await
            .map(|(windows, _)| windows)
    }

    #[tokio::test]
    async fn a_codex_plan_with_only_a_week_window_probes_complete() {
        let windows = codex_quota_probe(CODEX_PROLITE_WEEK_ONLY).await.unwrap();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].label, "Week");
        assert_eq!(windows[0].used_fraction, 0.0);
        assert_eq!(windows[0].scope, UsageWindowScope::AccountWide);
    }

    #[tokio::test]
    async fn other_codex_plans_probe_complete_with_whatever_windows_they_have() {
        let free = codex_quota_probe(CODEX_FREE_MONTH_ONLY).await.unwrap();
        assert_eq!(free.iter().map(|w| w.label.as_str()).collect::<Vec<_>>(), ["Month"]);
        let plus = codex_quota_probe(CODEX_BODY_BOTH).await.unwrap();
        assert_eq!(plus.iter().map(|w| w.label.as_str()).collect::<Vec<_>>(), ["Session", "Week"]);
    }

    const CODEX_BODY_BOTH: &str = r#"{"plan_type":"plus","rate_limit":{"primary_window":{"used_percent":25.0,"limit_window_seconds":18000},"secondary_window":{"used_percent":10.0,"limit_window_seconds":604800}}}"#;

    #[tokio::test]
    async fn a_codex_window_without_a_figure_is_incomplete_and_says_what_arrived() {
        let error = codex_quota_probe(CODEX_PLUS_BROKEN_WEEK).await.unwrap_err();
        let ProbeError::Incomplete(Some(detail)) = error else {
            panic!("expected an incomplete reading, got {error:?}");
        };
        assert!(detail.contains("plan ChatGPT Plus"), "{detail}");
        assert!(detail.contains("windows received: Session"), "{detail}");
        assert!(detail.contains("secondary_window"), "{detail}");
    }

    #[tokio::test]
    async fn a_plus_payload_without_its_session_window_is_incomplete() {
        let body = r#"{"plan_type":"plus","rate_limit":{"primary_window":null,"secondary_window":{"used_percent":0,"limit_window_seconds":604800}}}"#;
        let error = codex_quota_probe(body).await.unwrap_err();
        let ProbeError::Incomplete(Some(detail)) = error else {
            panic!("expected an incomplete reading, got {error:?}");
        };
        assert!(detail.contains("plan ChatGPT Plus; windows received: Week"), "{detail}");
    }

    #[tokio::test]
    async fn a_codex_window_with_a_negative_string_or_null_figure_is_incomplete() {
        for body in [
            r#"{"plan_type":"free","rate_limit":{"primary_window":{"used_percent":-5.0,"limit_window_seconds":2592000}}}"#,
            r#"{"plan_type":"free","rate_limit":{"primary_window":{"used_percent":"25","limit_window_seconds":2592000}}}"#,
            r#"{"plan_type":"free","rate_limit":{"primary_window":{"used_percent":null,"limit_window_seconds":2592000}}}"#,
        ] {
            let error = codex_quota_probe(body).await.unwrap_err();
            let ProbeError::Incomplete(Some(detail)) = error else {
                panic!("expected an incomplete reading for {body}, got {error:?}");
            };
            assert!(detail.contains("windows received: none"), "{detail}");
            assert!(detail.contains("primary_window"), "{detail}");
        }
    }

    #[tokio::test]
    async fn a_codex_payload_with_no_windows_at_all_is_no_data_not_incomplete() {
        let error = codex_quota_probe(CODEX_NO_WINDOWS).await.unwrap_err();
        assert!(matches!(error, ProbeError::Unavailable(_)), "{error:?}");
    }

    #[test]
    fn codex_completeness_needs_only_finite_account_wide_windows() {
        let snapshot = |plan: &str, windows: Vec<(&str, f32)>| {
            UsageSnapshot::account_wide(
                windows
                    .into_iter()
                    .map(|(label, used)| AgentUsageWindow {
                        label: label.into(),
                        used_fraction: used,
                        resets_at: None,
                    })
                    .collect(),
                Some(plan.into()),
            )
        };
        let unknown = "ChatGPT Self_serve_business_prolite";
        for windows in [vec![("Week", 0.0)], vec![("Month", 0.3)], vec![("Session", 0.2), ("Week", 0.1)]] {
            assert!(quota_windows_complete(HarnessId::Codex, &snapshot(unknown, windows)));
        }
        for windows in [vec![], vec![("Week", f32::NAN)], vec![("Week", -0.1)], vec![("Session", 0.1), ("Week", f32::INFINITY)]] {
            assert!(!quota_windows_complete(HarnessId::Codex, &snapshot(unknown, windows)));
        }
        // Plans with a 5-hour limit must deliver their Session window.
        for plan in ["ChatGPT Plus", "ChatGPT Pro"] {
            assert!(!quota_windows_complete(HarnessId::Codex, &snapshot(plan, vec![("Week", 0.0)])));
            assert!(quota_windows_complete(
                HarnessId::Codex,
                &snapshot(plan, vec![("Session", 0.1), ("Week", 0.0)])
            ));
        }
        // Claude needs its Week; the Session is optional (plans without a 5-hour window).
        assert!(quota_windows_complete(HarnessId::ClaudeCode, &snapshot("", vec![("Week", 0.1)])));
        assert!(!quota_windows_complete(HarnessId::ClaudeCode, &snapshot("", vec![("Session", 0.1)])));
        assert!(quota_windows_complete(
            HarnessId::ClaudeCode,
            &snapshot("", vec![("Session", 0.1), ("Week", 0.1)])
        ));
    }

    #[test]
    fn claude_usage_windows_map_buckets_and_percent() {
        let body = serde_json::json!({
            "five_hour": { "utilization": 6.0, "resets_at": "2026-04-08T18:59:59Z" },
            "seven_day": { "utilization": 35.0, "resets_at": "2026-04-14T16:59:59Z" },
            "extra_usage": { "is_enabled": true },
        });
        let snapshot = claude_usage_windows(&body).expect("windows");
        assert_eq!(snapshot.plan_label, None);
        let labels: Vec<_> = snapshot.windows.iter().map(|w| w.label.as_str()).collect();
        assert_eq!(labels, ["Session", "Week"]);
        assert!((snapshot.windows[0].used_fraction - 0.06).abs() < 1e-6);
        assert!((snapshot.windows[1].used_fraction - 0.35).abs() < 1e-6);
        assert_eq!(
            snapshot.windows[1].resets_at,
            Some(
                "2026-04-14T16:59:59Z"
                    .parse::<chrono::DateTime<Utc>>()
                    .unwrap()
            )
        );
    }

    #[test]
    fn claude_usage_windows_keep_every_model_bucket_and_the_credit_budget() {
        let body = serde_json::json!({
            "five_hour": { "utilization": 10.0, "resets_at": "2026-11-27T20:00:00Z" },
            "seven_day": { "utilization": 55.0, "resets_at": "2026-12-01T00:00:00Z" },
            "seven_day_opus": { "utilization": 80.0, "resets_at": "2026-12-01T00:00:00Z" },
            "seven_day_sonnet": { "utilization": 12.5, "resets_at": "2026-12-01T00:00:00Z" },
            "seven_day_overage_included": { "utilization": 40.0, "resets_at": "2026-12-01T00:00:00Z" },
            "seven_day_fable": { "utilization": 3.0, "resets_at": "2026-12-02T00:00:00Z" },
            "seven_day_oauth_apps": null,
            "seven_day_cowork": { "resets_at": "2026-12-01T00:00:00Z" },
            "extra_usage": {
                "is_enabled": true, "monthly_limit": 5000, "used_credits": 1250.0, "utilization": 25.0
            },
        });
        let snapshot = claude_usage_windows(&body).expect("windows");
        let rows: Vec<_> = snapshot
            .windows
            .iter()
            .map(|w| (w.label.as_str(), (w.used_fraction * 1000.0).round() / 1000.0, &w.scope))
            .collect();
        let family = |name: &str| UsageWindowScope::ModelFamily(name.to_string());
        assert_eq!(
            rows,
            [
                ("Session", 0.1, &UsageWindowScope::AccountWide),
                ("Week", 0.55, &UsageWindowScope::AccountWide),
                ("Fable Week", 0.03, &family("Fable")),
                ("Opus Week", 0.8, &family("Opus")),
                ("Week (overage included)", 0.4, &UsageWindowScope::AccountWide),
                ("Sonnet Week", 0.125, &family("Sonnet")),
                ("Extra usage", 0.25, &UsageWindowScope::AccountWide),
            ],
            "null and utilization-less buckets are skipped"
        );
        let extra = snapshot.windows.last().unwrap();
        assert_eq!(extra.credit_budget_fraction, Some(0.25));
        assert!(snapshot.windows[..6].iter().all(|w| w.credit_budget_fraction.is_none()));
        assert_eq!(
            snapshot.windows[3].resets_at,
            Some("2026-12-01T00:00:00Z".parse::<chrono::DateTime<Utc>>().unwrap())
        );
        // The UI still gets every window, flattened under its own label.
        let flat = snapshot.flat_windows();
        assert_eq!(flat.len(), 7);
        assert_eq!(flat[3].label, "Opus Week");
        // A disabled credit budget, or one with no figures, adds nothing.
        for extra in [
            serde_json::json!({ "is_enabled": false, "utilization": 90.0 }),
            serde_json::json!({ "is_enabled": true }),
        ] {
            let body = serde_json::json!({ "five_hour": { "utilization": 1.0 }, "extra_usage": extra });
            assert_eq!(claude_usage_windows(&body).unwrap().windows.len(), 1);
        }
        // The budget alone, without a rate window, is still not a snapshot.
        assert!(claude_usage_windows(&serde_json::json!({
            "extra_usage": { "is_enabled": true, "utilization": 50.0 }
        }))
        .is_none());
    }

    /// The 2026-12-03 live shape: Fable's weekly limit appears only in
    /// `limits`, not as a `seven_day_fable` bucket.
    #[test]
    fn claude_usage_windows_read_a_model_scoped_weekly_limit_from_limits() {
        let body = serde_json::json!({
            "five_hour": null,
            "seven_day": { "utilization": 23.0, "resets_at": "2026-12-04T07:00:00Z" },
            "seven_day_opus": { "utilization": 40.0, "resets_at": "2026-12-04T07:00:00Z" },
            "seven_day_sonnet": null,
            "limits": [
                { "kind": "weekly_all", "group": "weekly", "percent": 23, "percent_precise": 22.5,
                  "resets_at": "2026-12-04T07:00:00Z", "scope": null, "is_active": true },
                { "kind": "weekly_scoped", "group": "weekly", "percent": 3, "percent_precise": 2.9,
                  "resets_at": "2026-12-04T06:59:59Z", "is_active": false,
                  "scope": { "model": { "id": null, "display_name": "Fable" }, "surface": null } },
                // Already given by `seven_day_opus`: not added twice.
                { "kind": "weekly_scoped", "percent": 41,
                  "scope": { "model": { "display_name": "opus" } } },
                // No model scope, unknown kind, or no figure: skipped.
                { "kind": "weekly_scoped", "percent": 5, "scope": { "model": null, "surface": "x" } },
                { "kind": "monthly_scoped", "percent": 5, "scope": { "model": { "display_name": "Haiku" } } },
                { "kind": "weekly_scoped", "scope": { "model": { "display_name": "Haiku" } } },
            ],
        });
        let snapshot = claude_usage_windows(&body).expect("windows");
        let rows: Vec<_> = snapshot
            .windows
            .iter()
            .map(|w| (w.label.as_str(), (w.used_fraction * 1000.0).round() / 1000.0, &w.scope))
            .collect();
        let family = |name: &str| UsageWindowScope::ModelFamily(name.to_string());
        assert_eq!(
            rows,
            [
                ("Week", 0.23, &UsageWindowScope::AccountWide),
                ("Opus Week", 0.4, &family("Opus")),
                ("Fable Week", 0.029, &family("Fable")),
            ]
        );
        assert_eq!(
            snapshot.windows[2].resets_at,
            Some("2026-12-04T06:59:59Z".parse::<chrono::DateTime<Utc>>().unwrap())
        );
        // A versioned name or the id fallback is cut to its family word.
        for (model, label) in [
            (serde_json::json!({ "display_name": "Opus 4" }), "Opus Week"),
            (serde_json::json!({ "id": "claude-fable-5-1" }), "Fable Week"),
        ] {
            let body = serde_json::json!({
                "limits": [{ "kind": "weekly_scoped", "percent": 7, "scope": { "model": model } }]
            });
            let snapshot = claude_usage_windows(&body).expect("windows");
            assert_eq!(snapshot.windows[0].label, label);
            assert_eq!(
                snapshot.windows[0].scope,
                family(label.trim_end_matches(" Week"))
            );
        }
        assert_eq!(claude_family_word("claude v2"), None);
        // Without `seven_day`, `weekly_all` stands in for the all-model week.
        let body = serde_json::json!({
            "limits": [{ "kind": "weekly_all", "percent": 23, "percent_precise": 22.5, "scope": null }]
        });
        let snapshot = claude_usage_windows(&body).expect("windows");
        assert_eq!(snapshot.windows.len(), 1);
        assert_eq!(snapshot.windows[0].label, "Week");
        assert_eq!(snapshot.windows[0].scope, UsageWindowScope::AccountWide);
    }

    #[test]
    fn claude_usage_windows_none_without_any_bucket() {
        // A 200 with only `extra_usage` (no rate windows) is not a snapshot —
        // the UI then says "Usage unavailable" instead of showing nothing.
        assert!(claude_usage_windows(&serde_json::json!({ "extra_usage": {} })).is_none());
        assert!(claude_usage_windows(&serde_json::json!({ "five_hour": {} })).is_none());
    }

    #[test]
    fn cursor_usage_window_derives_percent_from_spend_not_total_percent() {
        // Real payload flavor (observed shape): proto3 JSON with string int64
        // cycle bounds. `totalPercentUsed` (11.53) contradicts the derived
        // 28846/40000 = 72.1% that Cursor's own UI narrates — derive.
        let body = serde_json::json!({
            "billingCycleStart": "1768399334000",
            "billingCycleEnd": "1771077734000",
            "planUsage": {
                "totalSpend": 28846,
                "includedSpend": 23222,
                "bonusSpend": 5624,
                "remaining": 11154,
                "limit": 40000,
                "totalPercentUsed": 11.5384,
            },
            "displayMessage": "You've used 72% of your included usage",
        });
        let window = cursor_usage_window(&body).expect("window");
        assert_eq!(window.label, "Month");
        assert!((window.used_fraction - 0.72115).abs() < 1e-5);
        assert_eq!(
            window.resets_at,
            Some(chrono::DateTime::<Utc>::from_timestamp_millis(1_771_077_734_000).unwrap())
        );
    }

    #[test]
    fn cursor_usage_window_absent_limit_is_unusable_not_zero() {
        // proto3 JSON omits zero-valued fields: an account with no usage-based
        // spend simply lacks `limit` — never render a synthetic 0% bar.
        assert!(cursor_usage_window(&serde_json::json!({ "planUsage": {} })).is_none());
        assert!(cursor_usage_window(&serde_json::json!({ "planUsage": { "limit": 0 } })).is_none());
    }

    #[test]
    fn cursor_usage_window_no_spend_is_zero_percent() {
        let window = cursor_usage_window(&serde_json::json!({
            "billingCycleEnd": 1771077734000i64,
            "planUsage": { "limit": 40000 },
        }))
        .expect("window");
        assert_eq!(window.used_fraction, 0.0);
    }

    #[test]
    fn antigravity_usage_windows_map_session_and_week() {
        let body = serde_json::json!({
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                {
                                    "id": "gemini-weekly",
                                    "name": "Weekly Limit Remaining",
                                    "window": "weekly",
                                    "remaining_fraction": 0.8147699236869812,
                                    "reset_time": "2026-11-18T22:02:26Z"
                                },
                                {
                                    "id": "gemini-5h",
                                    "name": "Five Hour Limit Remaining",
                                    "window": "5h",
                                    "remaining_fraction": 0.42276158928871155,
                                    "reset_time": "2026-11-12T19:17:38Z"
                                }
                            ]
                        },
                        {
                            "name": "Gemini 4 Argon",
                            "buckets": [
                                {
                                    "id": "gemini-argon-wtu-weekly",
                                    "name": "Gemini 4 Argon Weekly Limit",
                                    "window": "weekly",
                                    "remaining_fraction": 0.42724573612213135,
                                    "reset_time": "2026-11-18T21:47:13Z"
                                }
                            ]
                        }
                    ]
                }
            }
        });

        let snapshot = parse_antigravity_usage(&body).expect("snapshot");
        assert_eq!(snapshot.windows.len(), 3);
        assert_eq!(snapshot.windows[0].label, "Gemini Models · 5h");
        assert_eq!(
            snapshot.windows[0].scope,
            UsageWindowScope::ModelFamily("Gemini Models".into())
        );
        assert!((snapshot.windows[0].used_fraction - (1.0 - 0.42276158928871155) as f32).abs() < 1e-5);
        assert_eq!(snapshot.windows[1].label, "Gemini Models · Week");
        assert_eq!(
            snapshot.windows[1].scope,
            UsageWindowScope::ModelFamily("Gemini Models".into())
        );
        assert!((snapshot.windows[1].used_fraction - (1.0 - 0.8147699236869812) as f32).abs() < 1e-5);
        assert_eq!(snapshot.windows[2].label, "Gemini 4 Argon Weekly Limit");
        assert_eq!(
            snapshot.windows[2].scope,
            UsageWindowScope::ModelFamily("Gemini 4 Argon".into())
        );
    }

    #[test]
    fn antigravity_usage_keeps_every_model_group_bucket() {
        let bucket = |name: &str, window: &str, remaining: f64| {
            serde_json::json!({
                "id": name, "name": name, "window": window,
                "remaining_fraction": remaining, "reset_time": "2026-11-28T10:00:00Z"
            })
        };
        let body = serde_json::json!({ "command": { "data": { "groups": [
            {
                "name": "Gemini Models",
                "description": "Models within this group: Gemini 4 Neon, Gemini 4 Carbon, Gemini 4 Hydrogen",
                "buckets": [
                    bucket("Weekly Limit Remaining", "weekly", 0.75),
                    bucket("Five Hour Limit Remaining", "5h", 0.5),
                ]
            },
            {
                "name": "Claude and GPT models",
                "description": "Models within this group: Claude Opus 5.5, Claude Sonnet 5.5",
                "buckets": [
                    bucket("Weekly Limit Remaining", "weekly", 0.9),
                    bucket("Five Hour Limit Remaining", "5h", 0.8),
                ]
            },
            { "name": "Gemini 4 Carbon", "buckets": [
                bucket("Five Hour Limit Remaining", "5h", 0.9),
                bucket("Gemini 4 Carbon Weekly Limit", "weekly", 0.2),
            ]},
            { "name": "Gemini 4 Neon", "buckets": [bucket("Weekly Limit Remaining", "weekly", 0.4)] },
            { "name": "Gemini 4 Hydrogen", "buckets": [bucket("Weekly Limit Remaining", "weekly", 0.6)] },
            { "name": "Gemini 4 Argon", "buckets": [bucket("Gemini 4 Argon Weekly Limit", "weekly", 0.1)] },
            { "name": "Gemini 3.8 Flash", "buckets": [bucket("Daily Limit Remaining", "daily", 0.3)] },
            { "name": "Empty", "buckets": [] },
            { "name": "No buckets key" },
        ]}}});
        let snapshot = parse_antigravity_usage(&body).expect("snapshot");
        let rows: Vec<_> = snapshot
            .windows
            .iter()
            .map(|w| (w.label.as_str(), (w.used_fraction * 100.0).round() / 100.0, w.scope.clone()))
            .collect();
        let family = |name: &str| UsageWindowScope::ModelFamily(name.to_string());
        assert_eq!(
            rows,
            [
                ("Gemini Models · 5h", 0.5, family("Gemini Models")),
                ("Gemini Models · Week", 0.25, family("Gemini Models")),
                ("Claude and GPT models · 5h", 0.2, family("Claude and GPT models")),
                ("Claude and GPT models · Week", 0.1, family("Claude and GPT models")),
                ("Gemini 4 Carbon · 5h", 0.1, family("Gemini 4 Carbon")),
                ("Gemini 4 Carbon Weekly Limit", 0.8, family("Gemini 4 Carbon")),
                ("Gemini 4 Neon · Week", 0.6, family("Gemini 4 Neon")),
                ("Gemini 4 Hydrogen · Week", 0.4, family("Gemini 4 Hydrogen")),
                ("Gemini 4 Argon Weekly Limit", 0.9, family("Gemini 4 Argon")),
                ("Gemini 3.8 Flash · Daily Limit Remaining", 0.7, family("Gemini 3.8 Flash")),
            ]
        );
        assert_eq!(
            snapshot.windows[0].models,
            vec!["Gemini 4 Neon", "Gemini 4 Carbon", "Gemini 4 Hydrogen"]
        );
        assert_eq!(
            snapshot.windows[2].models,
            vec!["Claude Opus 5.5", "Claude Sonnet 5.5"]
        );
        assert!(snapshot.windows.iter().all(|w| w.resets_at.is_some()));
        // A payload with no buckets at all is still not a snapshot.
        assert!(parse_antigravity_usage(&serde_json::json!({
            "command": { "data": { "groups": [{ "name": "Gemini Models", "buckets": [] }] } }
        }))
        .is_none());
    }

    #[test]
    fn antigravity_parser_normalizes_epoch_zero_and_fails_closed_on_malformed_buckets() {
        let body = serde_json::json!({ "command": { "data": { "groups": [
            {
                "name": "Claude and GPT models",
                "description": "Models within this group: Claude Opus 5.5, Claude Sonnet 5.5",
                "buckets": [
                    { "id": "3p-5h", "name": "Five Hour Limit Remaining", "window": "5h", "remaining_fraction": 1.0, "reset_time": "1970-01-01T00:00:00Z" },
                    { "id": "3p-weekly", "name": "Weekly Limit Remaining", "window": "weekly", "remaining_fraction": 0.5, "reset_time": "2020-01-01T00:00:00Z" }
                ]
            }
        ]}}});
        let snapshot = parse_antigravity_usage(&body).expect("snapshot");
        // Non-Gemini group is NOT promoted to AccountWide even when Gemini Models is absent.
        assert_eq!(
            snapshot.windows[0].scope,
            UsageWindowScope::ModelFamily("Claude and GPT models".into())
        );
        // Epoch zero on untouched bucket is normalized to None.
        assert!(snapshot.windows[0].resets_at.is_none());
        // Non-zero past timestamp is preserved so stale checks still fire.
        assert!(snapshot.windows[1].resets_at.is_some());
        assert!(quota_windows_complete(HarnessId::Antigravity, &snapshot));

        // Missing remaining_fraction fails closed (never defaults to 1.0 / 0% used).
        assert!(parse_antigravity_usage(&serde_json::json!({ "command": { "data": { "groups": [
            { "name": "Gemini Models", "buckets": [
                { "id": "gemini-5h", "window": "5h", "reset_time": "2026-12-01T19:00:00Z" }
            ]}
        ]}}})).is_none());
        // Non-numeric remaining_fraction fails closed.
        assert!(parse_antigravity_usage(&serde_json::json!({ "command": { "data": { "groups": [
            { "name": "Gemini Models", "buckets": [
                { "id": "gemini-5h", "window": "5h", "remaining_fraction": "0.5" }
            ]}
        ]}}})).is_none());
        // Out-of-range remaining_fraction fails closed.
        assert!(parse_antigravity_usage(&serde_json::json!({ "command": { "data": { "groups": [
            { "name": "Gemini Models", "buckets": [
                { "id": "gemini-5h", "window": "5h", "remaining_fraction": -0.1 }
            ]}
        ]}}})).is_none());
        assert!(parse_antigravity_usage(&serde_json::json!({ "command": { "data": { "groups": [
            { "name": "Gemini Models", "buckets": [
                { "id": "gemini-5h", "window": "5h", "remaining_fraction": 1.5 }
            ]}
        ]}}})).is_none());

        // quota_windows_complete rejects NaN, negative, >1.0, and empty windows.
        let mut bad = snapshot.clone();
        bad.windows[0].used_fraction = f32::NAN;
        assert!(!quota_windows_complete(HarnessId::Antigravity, &bad));
        bad.windows[0].used_fraction = -0.01;
        assert!(!quota_windows_complete(HarnessId::Antigravity, &bad));
        bad.windows[0].used_fraction = 1.01;
        assert!(!quota_windows_complete(HarnessId::Antigravity, &bad));
        bad.windows.clear();
        assert!(!quota_windows_complete(HarnessId::Antigravity, &bad));
    }

    #[test]
    fn antigravity_default_account_is_deterministic_and_env_overrides_fail_closed() {
        let a = antigravity_default_probe_account();
        let b = antigravity_default_probe_account();
        assert!(a == b);
        assert!(a.same_pool(&b));

        use std::ffi::OsStr;
        assert!(is_antigravity_override_var(OsStr::new("GEMINI_API_KEY"), OsStr::new("k")));
        assert!(is_antigravity_override_var(OsStr::new("GEMINI_HOME"), OsStr::new("/tmp/g")));
        assert!(is_antigravity_override_var(OsStr::new("GOOGLE_API_KEY"), OsStr::new("k")));
        assert!(!is_antigravity_override_var(OsStr::new("GEMINI_API_KEY"), OsStr::new("")));
        assert!(!is_antigravity_override_var(OsStr::new("MAST_TEST_ANTIGRAVITY_USAGE_JSON"), OsStr::new("{}")));
    }

    #[tokio::test]
    async fn antigravity_managed_pin_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let accounts = AgentAccounts::new(AgentAccountsConfig {
            data_dir: dir.path().join("data"),
            claude_config_dir: dir.path().join("claude"),
            claude_config_file: dir.path().join("claude-config.json"),
            codex_home: dir.path().join("codex"),
            cursor_sdk_auth_file: dir.path().join("cursor.json"),
        });
        let managed = ManagedAccounts::new(crate::managed_accounts::ManagedAccountsConfig::new(
            &dir.path().join("managed"),
            dir.path().join("default-claude"),
            dir.path().join("default-codex"),
        ));
        assert!(managed.create(HarnessId::Antigravity, "Work").is_err());
        let claude_id = managed.create(HarnessId::ClaudeCode, "Work").unwrap().id;
        assert!(
            accounts
                .quota_managed_account(&managed, HarnessId::Antigravity, &claude_id)
                .await
                .is_err()
        );
        assert!(
            accounts
                .quota_probe_managed(&managed, HarnessId::Antigravity, &claude_id)
                .await
                .is_err()
        );
    }

    #[test]
    fn antigravity_email_extraction_from_log_lines() {
        assert_eq!(
            extract_email_from_log_line("I1112 09:43:42.524340 160 server_oauth.go:226] OAuth: authenticated successfully as test.user@gmail.com"),
            Some("test.user@gmail.com".to_string())
        );
        assert_eq!(
            extract_email_from_log_line("I1111 16:46:30.563846 486 browser.go:167] consumerOAuth: authenticated successfully as test.user@gmail.com"),
            Some("test.user@gmail.com".to_string())
        );
        assert_eq!(
            extract_email_from_log_line("I1112 12:57:41.217415 1 server_oauth.go:221] applyAuthResult: email=test.user@gmail.com, authMethod=consumer, quotaProject="),
            Some("test.user@gmail.com".to_string())
        );
        assert_eq!(extract_email_from_log_line("unrelated log line"), None);
    }

    #[test]
    fn cursor_auth_parses_and_gates_on_expiry() {
        // The SDK's StoredSdkCredentials shape (credential-store.d.ts, 1.0.28).
        let live = serde_json::json!({
            "version": 1,
            "backendUrl": "https://api2.cursor.sh",
            "apiKey": "key_abc123",
            "apiKeyExpiresAtMs": now_ms() + 86_400_000,
            "email": "dev@example.com",
            "createdAtMs": now_ms() - 1000,
        });
        let detected = parse_cursor_auth(live.clone()).expect("parses");
        assert_eq!(detected.account_key, "dev@example.com");
        assert_eq!(detected.profile.email, "dev@example.com");
        assert_eq!(detected.profile.auth_kind, AgentAuthKind::Oauth);
        assert!(
            detected
                .profile
                .plan
                .as_deref()
                .unwrap()
                .starts_with("Key expires")
        );
        assert!(cursor_key_usable(&live));

        let expired = serde_json::json!({
            "version": 1,
            "apiKey": "key_abc123",
            "apiKeyExpiresAtMs": now_ms() - 1000,
        });
        let detected = parse_cursor_auth(expired.clone()).expect("expired still detects");
        assert_eq!(detected.profile.plan.as_deref(), Some("Key expired"));
        // No email → keyed (and labeled) off the key itself, codex-api-key style.
        assert!(detected.account_key.starts_with("api-key:"));
        assert!(!cursor_key_usable(&expired));

        // No expiry field = never expires.
        assert!(cursor_key_usable(&serde_json::json!({"apiKey": "k"})));
        assert!(parse_cursor_auth(serde_json::json!({"version": 1})).is_none());
    }

    #[test]
    fn cursor_shim_output_scan() {
        let output = concat!(
            "npm warn something unrelated\n",
            "{\"ev\":\"auth-url\",\"url\":\"https://cursor.com/loginDeepControl?challenge=x\"}\n",
        );
        assert_eq!(
            scan_cursor_url(output).as_deref(),
            Some("https://cursor.com/loginDeepControl?challenge=x")
        );
        assert_eq!(scan_cursor_url("no frames here"), None);
        assert_eq!(
            scan_shim_fatal("{\"ev\":\"fatal\",\"message\":\"cursor login failed: boom\"}\n")
                .as_deref(),
            Some("cursor login failed: boom")
        );
    }

    #[test]
    fn openai_url_scan() {
        assert_eq!(
            scan_openai_url("open https://auth.openai.com/authorize?x=1 in your browser\n")
                .as_deref(),
            Some("https://auth.openai.com/authorize?x=1")
        );
        assert_eq!(scan_openai_url("nothing here"), None);
    }

    #[cfg(unix)]
    #[test]
    fn noop_browser_script_is_stable_and_executable() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = ensure_noop_browser(root.path()).expect("script");
        assert!(path.ends_with(".noop-browser"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "#!/bin/sh\nexit 0\n"
        );
        {
            use std::os::unix::fs::PermissionsExt;
            assert!(path.metadata().unwrap().permissions().mode() & 0o111 != 0);
        }
        // A second ensure is idempotent (same path, same content).
        assert_eq!(ensure_noop_browser(root.path()), Some(path));
    }

    #[test]
    fn urlencode_matches_encode_uri_component() {
        assert_eq!(
            urlencode("org:create_api_key user:profile"),
            "org%3Acreate_api_key%20user%3Aprofile"
        );
        assert_eq!(urlencode("https://a/b"), "https%3A%2F%2Fa%2Fb");
    }

    #[test]
    fn compose_claude_credentials_live_mcp_wins_over_stale_slot() {
        let target = serde_json::json!({
            "claudeAiOauth": { "accessToken": "alice" },
            "trustedDeviceToken": "alice-device",
            "mcpOAuth": { "github": { "accessToken": "stale" } },
            "pluginSecrets": { "old": true },
        });
        let live = serde_json::json!({
            "claudeAiOauth": { "accessToken": "bob" },
            "trustedDeviceToken": "bob-device",
            "mcpOAuth": { "github": { "accessToken": "live" } },
            "pluginSecrets": { "live": true },
        });
        let composed = compose_claude_credentials(&target, Some(&live));
        assert_eq!(composed["claudeAiOauth"]["accessToken"], "alice");
        assert_eq!(composed["trustedDeviceToken"], "alice-device");
        assert_eq!(composed["mcpOAuth"]["github"]["accessToken"], "live");
        assert_eq!(composed["pluginSecrets"]["live"], true);
        assert!(composed["pluginSecrets"].get("old").is_none());
    }

    #[test]
    fn compose_claude_credentials_does_not_resurrect_absent_live_mcp() {
        let target = serde_json::json!({
            "claudeAiOauth": { "accessToken": "alice" },
            "mcpOAuth": { "github": { "accessToken": "stale" } },
        });
        let live = serde_json::json!({
            "claudeAiOauth": { "accessToken": "bob" },
        });
        let composed = compose_claude_credentials(&target, Some(&live));
        assert_eq!(composed["claudeAiOauth"]["accessToken"], "alice");
        assert!(composed.get("mcpOAuth").is_none());
    }

    #[test]
    fn compose_claude_credentials_passthrough_without_live_or_oauth() {
        let target = serde_json::json!({
            "claudeAiOauth": { "accessToken": "alice" },
            "mcpOAuth": { "github": { "accessToken": "slot" } },
        });
        assert_eq!(compose_claude_credentials(&target, None), target);

        let api_key = serde_json::json!({ "apiKey": "sk-x" });
        let live = serde_json::json!({
            "claudeAiOauth": { "accessToken": "bob" },
            "mcpOAuth": { "github": { "accessToken": "live" } },
        });
        assert_eq!(
            compose_claude_credentials(&api_key, Some(&live)),
            api_key,
            "opaque/API-key shapes activate verbatim"
        );
    }

    #[test]
    fn with_claude_ai_oauth_keeps_sibling_keys() {
        let creds = serde_json::json!({
            "claudeAiOauth": { "accessToken": "old" },
            "mcpOAuth": { "github": { "accessToken": "keep" } },
        });
        let updated = with_claude_ai_oauth(&creds, serde_json::json!({ "accessToken": "new" }));
        assert_eq!(updated["claudeAiOauth"]["accessToken"], "new");
        assert_eq!(updated["mcpOAuth"]["github"]["accessToken"], "keep");
    }
}
