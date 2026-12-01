//! Cached model prices and the cost they give a run.
//!
//! The prices come from LiteLLM's public `model_prices_and_context_window.json`,
//! fetched anonymously, merged with a small model-id override table and cached
//! under `~/.mast/pricing`. A failed fetch never blocks the engine or replaces the
//! last good cache. See `docs/internal/model-fit.md` and
//! `docs/internal/handoff/w5t11-c-b2-scope-and-failure-matrix.md`.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[cfg(test)]
mod tests;

pub const SOURCE_URL: &str =
    "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";
pub const WEEK_MS: i64 = 7 * 24 * 60 * 60 * 1000;
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const LOCK_MARGIN_MS: i64 = 30_000;
const CACHE_SCHEMA: u32 = 1;
const USER_AGENT: &str = "mast-pricing-sync";

/// Mast model ids that LiteLLM files under another key.
const OVERRIDES: &[(&str, &str)] = &[
    ("haiku", "claude-haiku-5-5"),
    ("sonnet", "claude-sonnet-5-5"),
    ("opus", "claude-opus-5-5"),
];

/// Prices in USD per token. A class with no price is `None`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ModelPrice {
    pub input: f64,
    pub output: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<f64>,
}

/// The four billable token counts of a run. `None` means unmeasured.
/// Reasoning tokens are not here: providers report them inside output tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenCounts {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
}

/// A cost together with the snapshot that priced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PricedCost {
    pub micros: i64,
    pub price_version: String,
    pub price_fetched_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct CacheFile {
    schema: u32,
    source_url: String,
    fetched_at_ms: i64,
    snapshot_version: String,
    models: BTreeMap<String, ModelPrice>,
    overrides: BTreeMap<String, String>,
}

/// An immutable view of the last good cache.
#[derive(Debug, Clone, PartialEq)]
pub struct PriceSnapshot {
    cache: CacheFile,
}

impl PriceSnapshot {
    pub fn version(&self) -> &str {
        &self.cache.snapshot_version
    }

    pub fn fetched_at_ms(&self) -> i64 {
        self.cache.fetched_at_ms
    }

    pub fn source_url(&self) -> &str {
        &self.cache.source_url
    }

    pub fn model_count(&self) -> usize {
        self.cache.models.len()
    }

    /// The price of a model, by exact key, override, then the provider-prefixed keys.
    pub fn price(&self, model: &str) -> Option<ModelPrice> {
        let models = &self.cache.models;
        let aliased = self.cache.overrides.get(model).map(String::as_str);
        [Some(model), aliased]
            .into_iter()
            .flatten()
            .find_map(|key| models.get(key).copied())
            .or_else(|| {
                ["anthropic/", "openai/"]
                    .iter()
                    .find_map(|prefix| models.get(&format!("{prefix}{model}")).copied())
            })
    }

    /// Cost of a run on `model`, or `None` when it can't be known: no model, no
    /// price, a count left unmeasured, or a used class the price lacks.
    pub fn cost(&self, model: Option<&str>, counts: &TokenCounts) -> Option<PricedCost> {
        let price = self.price(model?)?;
        let micros = cost_micros(&price, counts)?;
        Some(PricedCost {
            micros,
            price_version: self.cache.snapshot_version.clone(),
            price_fetched_ms: self.cache.fetched_at_ms,
        })
    }
}

/// Total cost in integer millionths of USD, rounded once half up. A zero count
/// needs no price for its class; any unmeasured count or overflow gives `None`.
pub fn cost_micros(price: &ModelPrice, counts: &TokenCounts) -> Option<i64> {
    let classes = [
        (counts.input?, Some(price.input)),
        (counts.output?, Some(price.output)),
        (counts.cache_read?, price.cache_read),
        (counts.cache_write?, price.cache_write),
    ];
    let mut usd = 0.0_f64;
    for (count, unit) in classes {
        if count == 0 {
            continue;
        }
        usd += count as f64 * unit?;
    }
    let micros = (usd * 1e6 + 0.5).floor();
    (micros.is_finite() && micros >= 0.0 && micros < i64::MAX as f64).then_some(micros as i64)
}

/// Read the usable models from LiteLLM's JSON: those with both an input and an
/// output per-token price. Everything else, such as `sample_spec`, is dropped.
pub fn parse_litellm(body: &[u8]) -> Result<BTreeMap<String, ModelPrice>, String> {
    let root: serde_json::Value =
        serde_json::from_slice(body).map_err(|error| format!("unparseable price list: {error}"))?;
    let entries = root.as_object().ok_or("price list is not an object")?;
    let number = |entry: &serde_json::Value, field: &str| {
        entry
            .get(field)
            .and_then(serde_json::Value::as_f64)
            .filter(|value| value.is_finite() && *value >= 0.0)
    };
    let models: BTreeMap<_, _> = entries
        .iter()
        .filter(|(key, _)| key.as_str() != "sample_spec")
        .filter_map(|(key, entry)| {
            Some((
                key.clone(),
                ModelPrice {
                    input: number(entry, "input_cost_per_token")?,
                    output: number(entry, "output_cost_per_token")?,
                    cache_read: number(entry, "cache_read_input_token_cost"),
                    cache_write: number(entry, "cache_creation_input_token_cost"),
                },
            ))
        })
        .collect();
    if models.is_empty() {
        return Err("price list has no usable models".into());
    }
    Ok(models)
}

fn build_cache(models: BTreeMap<String, ModelPrice>, fetched_at_ms: i64) -> CacheFile {
    let overrides: BTreeMap<String, String> = OVERRIDES
        .iter()
        .map(|(id, key)| ((*id).to_owned(), (*key).to_owned()))
        .collect();
    let body = serde_json::to_vec(&(&models, &overrides)).unwrap_or_default();
    CacheFile {
        schema: CACHE_SCHEMA,
        source_url: SOURCE_URL.to_owned(),
        fetched_at_ms,
        snapshot_version: format!("{:x}", Sha256::digest(&body)),
        models,
        overrides,
    }
}

pub type Fetched<'a> = Pin<Box<dyn Future<Output = Result<Vec<u8>, String>> + Send + 'a>>;

/// Where the price list comes from. Tests supply a fixture.
pub trait PriceSource: Send + Sync {
    fn fetch(&self) -> Fetched<'_>;
}

pub trait PriceClock: Send + Sync {
    fn now_ms(&self) -> i64;
}

pub struct SystemPriceClock;

impl PriceClock for SystemPriceClock {
    fn now_ms(&self) -> i64 {
        chrono::Utc::now().timestamp_millis()
    }
}

/// The anonymous HTTP fetch: a fixed generic User-Agent and nothing else.
pub struct HttpPriceSource {
    url: String,
}

impl Default for HttpPriceSource {
    fn default() -> Self {
        Self { url: SOURCE_URL.to_owned() }
    }
}

impl PriceSource for HttpPriceSource {
    fn fetch(&self) -> Fetched<'_> {
        Box::pin(async move {
            let client = reqwest::Client::builder()
                .user_agent(USER_AGENT)
                .timeout(FETCH_TIMEOUT)
                .build()
                .map_err(|error| format!("could not build the client: {error}"))?;
            let mut response = client
                .get(&self.url)
                .send()
                .await
                .map_err(|error| format!("fetch failed: {error}"))?;
            if !response.status().is_success() {
                return Err(format!("fetch returned {}", response.status()));
            }
            let mut body = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|error| format!("fetch failed: {error}"))?
            {
                body.extend_from_slice(&chunk);
                if body.len() > MAX_BODY_BYTES {
                    return Err("price list is too large".into());
                }
            }
            Ok(body)
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriceStatus {
    pub last_attempt_ms: Option<i64>,
    pub last_success_ms: Option<i64>,
    pub last_error: Option<String>,
}

/// What a sync attempt did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncOutcome {
    Updated { price_version: String, models: usize },
    Failed(String),
    /// Another process holds a live lock; nothing changed.
    AlreadyFetching,
    /// A scheduled check found the cache still fresh.
    NotDue,
}

/// The cache directory, its in-memory snapshot and the single-flight guard.
pub struct PriceStore {
    dir: PathBuf,
    clock: Arc<dyn PriceClock>,
    snapshot: Mutex<Option<Arc<PriceSnapshot>>>,
    flight: tokio::sync::Mutex<()>,
    generation: AtomicU64,
    last_outcome: Mutex<Option<SyncOutcome>>,
}

impl PriceStore {
    pub fn open(dir: PathBuf) -> Self {
        Self::with_clock(dir, Arc::new(SystemPriceClock))
    }

    pub fn with_clock(dir: PathBuf, clock: Arc<dyn PriceClock>) -> Self {
        let store = Self {
            dir,
            clock,
            snapshot: Mutex::new(None),
            flight: tokio::sync::Mutex::new(()),
            generation: AtomicU64::new(0),
            last_outcome: Mutex::new(None),
        };
        store.remove_stale_temp_files();
        store
    }

    fn cache_path(&self) -> PathBuf {
        self.dir.join("prices.json")
    }

    fn status_path(&self) -> PathBuf {
        self.dir.join("status.json")
    }

    fn lock_path(&self) -> PathBuf {
        self.dir.join("fetch.lock")
    }

    /// The last good snapshot, read once and kept in memory until a sync replaces
    /// it. A missing, truncated or unknown-schema cache reads as no prices.
    pub fn snapshot(&self) -> Option<Arc<PriceSnapshot>> {
        let mut held = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        if held.is_none() {
            *held = self.read_cache().map(|cache| Arc::new(PriceSnapshot { cache }));
        }
        held.clone()
    }

    fn read_cache(&self) -> Option<CacheFile> {
        let bytes = std::fs::read(self.cache_path()).ok()?;
        let cache: CacheFile = serde_json::from_slice(&bytes).ok()?;
        (cache.schema == CACHE_SCHEMA && !cache.models.is_empty()).then_some(cache)
    }

    /// Stored status; a missing or corrupt file reads as never attempted.
    pub fn status(&self) -> PriceStatus {
        std::fs::read(self.status_path())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Whether a scheduled sync should run now. A clock that went backwards, or a
    /// cache stamped in the future, is never trusted to postpone a sync.
    pub fn due(&self) -> bool {
        let now = self.clock.now_ms();
        let status = self.status();
        let Some(cache) = self.snapshot() else {
            return status.last_attempt_ms.is_none_or(|attempt| {
                attempt > now || now >= attempt.saturating_add(WEEK_MS)
            });
        };
        let last_success = status.last_success_ms.unwrap_or(cache.fetched_at_ms());
        let last_attempt = status.last_attempt_ms.unwrap_or(last_success);
        if now < last_attempt || now < last_success || cache.fetched_at_ms() > now {
            return true;
        }
        now >= last_success.max(last_attempt).saturating_add(WEEK_MS)
    }

    /// Fetch if the schedule says so. Used on first use and by the weekly timer.
    pub async fn sync_if_due(&self, source: &dyn PriceSource) -> SyncOutcome {
        if !self.due() {
            return SyncOutcome::NotDue;
        }
        self.refresh(source).await
    }

    /// Fetch now, ignoring the schedule. A caller that arrives while a fetch is
    /// running gets that fetch's outcome instead of starting another.
    pub async fn refresh(&self, source: &dyn PriceSource) -> SyncOutcome {
        let seen = self.generation.load(Ordering::SeqCst);
        let _flight = self.flight.lock().await;
        if self.generation.load(Ordering::SeqCst) != seen
            && let Some(outcome) = self.last_outcome.lock().unwrap_or_else(|e| e.into_inner()).clone()
        {
            return outcome;
        }
        let outcome = self.fetch_and_store(source).await;
        *self.last_outcome.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome.clone());
        self.generation.fetch_add(1, Ordering::SeqCst);
        outcome
    }

    async fn fetch_and_store(&self, source: &dyn PriceSource) -> SyncOutcome {
        if let Err(error) = std::fs::create_dir_all(&self.dir) {
            return SyncOutcome::Failed(format!("could not create the pricing directory: {error}"));
        }
        let Some(_lock) = self.take_lock() else {
            return SyncOutcome::AlreadyFetching;
        };
        let now = self.clock.now_ms();
        let result = async {
            let body = source.fetch().await?;
            if body.len() > MAX_BODY_BYTES {
                return Err("price list is too large".to_owned());
            }
            let cache = build_cache(parse_litellm(&body)?, now);
            let bytes = serde_json::to_vec(&cache).map_err(|e| e.to_string())?;
            write_atomic(&self.cache_path(), &bytes)
                .map_err(|error| format!("could not write the cache: {error}"))?;
            Ok(cache)
        }
        .await;
        let mut status = self.status();
        status.last_attempt_ms = Some(now);
        let outcome = match result {
            Ok(cache) => {
                status.last_success_ms = Some(now);
                status.last_error = None;
                let outcome = SyncOutcome::Updated {
                    price_version: cache.snapshot_version.clone(),
                    models: cache.models.len(),
                };
                *self.snapshot.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(Arc::new(PriceSnapshot { cache }));
                outcome
            }
            Err(error) => {
                status.last_error = Some(error.clone());
                SyncOutcome::Failed(error)
            }
        };
        if let Ok(bytes) = serde_json::to_vec(&status)
            && let Err(error) = write_atomic(&self.status_path(), &bytes)
        {
            tracing::warn!(%error, "could not record the pricing status");
        }
        outcome
    }

    fn take_lock(&self) -> Option<LockGuard> {
        let path = self.lock_path();
        let now = self.clock.now_ms();
        for _ in 0..2 {
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    use std::io::Write;
                    let _ = write!(file, "{} {now}", std::process::id());
                    return Some(LockGuard { path });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if !lock_is_stale(&path, now) {
                        return None;
                    }
                    let _ = std::fs::remove_file(&path);
                }
                Err(_) => return None,
            }
        }
        None
    }

    /// Delete temporary files an interrupted write left behind. A live fetch's
    /// file is younger than the timeout and is kept.
    fn remove_stale_temp_files(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let limit = FETCH_TIMEOUT + Duration::from_millis(LOCK_MARGIN_MS as u64);
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "tmp") {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            let old = meta
                .modified()
                .ok()
                .and_then(|time| time.elapsed().ok())
                .is_none_or(|age| age > limit);
            if old || meta.len() as usize > MAX_BODY_BYTES * 2 {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

struct LockGuard {
    path: PathBuf,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A lock is stale when its holder is gone, or it outlived the fetch timeout
/// plus a margin (which also catches a recycled PID).
fn lock_is_stale(path: &Path, now_ms: i64) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return true;
    };
    let mut parts = text.split_whitespace();
    let (Some(pid), Some(started)) = (
        parts.next().and_then(|p| p.parse::<i32>().ok()),
        parts.next().and_then(|s| s.parse::<i64>().ok()),
    ) else {
        return true;
    };
    let limit = FETCH_TIMEOUT.as_millis() as i64 + LOCK_MARGIN_MS;
    if started > now_ms || now_ms - started > limit {
        return true;
    }
    !process_alive(pid)
}

fn process_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    let result = unsafe { libc::kill(pid, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Write to a temporary file in the same directory, fsync it, rename it over
/// the target and fsync the directory, so a reader sees the old or the new file.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let temp = dir.join(format!("{name}.{}.tmp", std::process::id()));
    let result = (|| {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&temp, path)?;
        std::fs::File::open(dir)?.sync_all()
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// How often the background task re-checks the schedule. The weekly rule itself
/// lives in [`PriceStore::due`], so this only bounds how late a sync can start.
const SYNC_POLL: Duration = Duration::from_secs(6 * 60 * 60);

/// The one store per cache directory in this process, so the ledger, the RPC
/// handlers and the background sync all see the same snapshot and single-flight.
pub fn shared(dir: &Path) -> Arc<PriceStore> {
    static STORES: Mutex<BTreeMap<PathBuf, Arc<PriceStore>>> = Mutex::new(BTreeMap::new());
    let mut stores = STORES.lock().unwrap_or_else(|e| e.into_inner());
    stores
        .entry(dir.to_path_buf())
        .or_insert_with(|| Arc::new(PriceStore::open(dir.to_path_buf())))
        .clone()
}

/// Whether this process may fetch prices on its own. A test engine (the isolation
/// marker every test binary sets) and `MAST_PRICE_SYNC=off|0` never do.
fn background_sync_allowed(price_sync: Option<&str>, test_home: bool) -> bool {
    !test_home && !matches!(price_sync, Some("off" | "0"))
}

/// Start the background sync unless this process must not fetch. Returns whether it started.
pub fn start_background_sync(store: Arc<PriceStore>) -> bool {
    let price_sync = std::env::var("MAST_PRICE_SYNC").ok();
    let test_home = std::env::var_os("MAST_TEST_ORIGINAL_HOME").is_some();
    if !background_sync_allowed(price_sync.as_deref(), test_home) {
        return false;
    }
    spawn_background_sync(store);
    true
}

/// First-use sync, then the weekly schedule. A failed fetch is logged and the
/// last good cache stays in force.
fn spawn_background_sync(store: Arc<PriceStore>) {
    tokio::spawn(async move {
        let source = HttpPriceSource::default();
        loop {
            if let SyncOutcome::Failed(error) = store.sync_if_due(&source).await {
                tracing::warn!(%error, "price sync failed; keeping the last good prices");
            }
            tokio::time::sleep(SYNC_POLL).await;
        }
    });
}

/// The cache state as the RPC and MCP surfaces report it.
pub fn status_json(store: &PriceStore) -> serde_json::Value {
    let status = store.status();
    let snapshot = store.snapshot();
    serde_json::json!({
        "price_version": snapshot.as_ref().map(|s| s.version().to_owned()),
        "fetched_at_ms": snapshot.as_ref().map(|s| s.fetched_at_ms()),
        "source_url": snapshot.as_ref().map(|s| s.source_url().to_owned()),
        "model_count": snapshot.as_ref().map(|s| s.model_count()),
        "last_attempt_ms": status.last_attempt_ms,
        "last_success_ms": status.last_success_ms,
        "last_error": status.last_error,
    })
}

/// Fetch now and report the outcome next to the resulting status.
pub async fn refetch_json(store: &PriceStore) -> serde_json::Value {
    let outcome = match store.refresh(&HttpPriceSource::default()).await {
        SyncOutcome::Updated { price_version, models } => {
            serde_json::json!({"result": "updated", "price_version": price_version, "models": models})
        }
        SyncOutcome::Failed(error) => serde_json::json!({"result": "failed", "error": error}),
        SyncOutcome::AlreadyFetching => serde_json::json!({"result": "already_fetching"}),
        SyncOutcome::NotDue => serde_json::json!({"result": "not_due"}),
    };
    serde_json::json!({"outcome": outcome, "status": status_json(store)})
}
