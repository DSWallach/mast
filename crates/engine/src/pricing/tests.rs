use super::*;
use std::sync::atomic::AtomicUsize;

const DAY: i64 = 24 * 60 * 60 * 1000;
const T0: i64 = 1_800_000_000_000;

const FIXTURE: &str = r#"{
    "sample_spec": {"input_cost_per_token": 9.0, "output_cost_per_token": 9.0},
    "claude-sonnet-4-5": {
        "input_cost_per_token": 3e-6, "output_cost_per_token": 1.5e-5,
        "cache_read_input_token_cost": 3e-7, "cache_creation_input_token_cost": 3.75e-6,
        "output_cost_per_reasoning_token": 1.0
    },
    "claude-haiku-5-5": {"input_cost_per_token": 1e-6, "output_cost_per_token": 5e-6},
    "anthropic/claude-opus-4-5": {"input_cost_per_token": 5e-6, "output_cost_per_token": 2.5e-5},
    "image-only": {"output_cost_per_image": 0.04},
    "no-output": {"input_cost_per_token": 1e-6}
}"#;

struct Clock(Mutex<i64>);

impl Clock {
    fn at(ms: i64) -> Arc<Self> {
        Arc::new(Self(Mutex::new(ms)))
    }
    fn set(&self, ms: i64) {
        *self.0.lock().unwrap() = ms;
    }
}

impl PriceClock for Clock {
    fn now_ms(&self) -> i64 {
        *self.0.lock().unwrap()
    }
}

struct Fixture {
    body: Mutex<Result<Vec<u8>, String>>,
    calls: AtomicUsize,
    delay: Duration,
}

impl Fixture {
    fn ok(body: &str) -> Self {
        Self {
            body: Mutex::new(Ok(body.as_bytes().to_vec())),
            calls: AtomicUsize::new(0),
            delay: Duration::ZERO,
        }
    }
    fn set(&self, body: Result<Vec<u8>, String>) {
        *self.body.lock().unwrap() = body;
    }
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl PriceSource for Fixture {
    fn fetch(&self) -> Fetched<'_> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            self.body.lock().unwrap().clone()
        })
    }
}

fn store(clock: &Arc<Clock>) -> (tempfile::TempDir, PriceStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = PriceStore::with_clock(dir.path().join("pricing"), clock.clone());
    (dir, store)
}

fn counts(input: u64, output: u64, cache_read: u64, cache_write: u64) -> TokenCounts {
    TokenCounts {
        input: Some(input),
        output: Some(output),
        cache_read: Some(cache_read),
        cache_write: Some(cache_write),
    }
}

fn fixture_snapshot() -> PriceSnapshot {
    PriceSnapshot { cache: build_cache(parse_litellm(FIXTURE.as_bytes()).unwrap(), T0) }
}

#[test]
fn fixture_parse_keeps_only_models_with_input_and_output_prices() {
    let models = parse_litellm(FIXTURE.as_bytes()).unwrap();
    let keys: Vec<_> = models.keys().map(String::as_str).collect();
    assert_eq!(keys, ["anthropic/claude-opus-4-5", "claude-haiku-5-5", "claude-sonnet-4-5"]);
    assert_eq!(models["claude-sonnet-4-5"].cache_write, Some(3.75e-6));
    assert_eq!(models["claude-haiku-5-5"].cache_read, None);
}

#[test]
fn unparseable_or_empty_lists_are_errors() {
    assert!(parse_litellm(b"not json").is_err());
    assert!(parse_litellm(b"[1]").is_err());
    assert!(parse_litellm(br#"{"sample_spec": {}}"#).is_err());
}

#[test]
fn lookup_uses_exact_key_override_and_provider_prefix_and_unknown_has_no_price() {
    let snapshot = fixture_snapshot();
    assert!(snapshot.price("claude-sonnet-4-5").is_some());
    assert_eq!(snapshot.price("haiku"), snapshot.price("claude-haiku-5-5"));
    assert!(snapshot.price("haiku").is_some(), "the haiku alias resolves to a priced 5.5 entry");
    assert!(snapshot.price("claude-opus-4-5").is_some());
    assert!(snapshot.price("some-unknown-model").is_none());
    assert!(snapshot.cost(Some("some-unknown-model"), &counts(1, 1, 1, 1)).is_none());
    assert!(snapshot.cost(None, &counts(1, 1, 1, 1)).is_none());
}

#[test]
fn bare_family_names_price_as_the_current_5x_entries() {
    let list = br#"{
        "claude-sonnet-5-5": {"input_cost_per_token": 3e-6, "output_cost_per_token": 1.5e-5},
        "claude-opus-5-5": {"input_cost_per_token": 5e-6, "output_cost_per_token": 2.5e-5},
        "claude-sonnet-4-5": {"input_cost_per_token": 9e-6, "output_cost_per_token": 9e-5}
    }"#;
    let snapshot = PriceSnapshot { cache: build_cache(parse_litellm(list).unwrap(), T0) };
    assert_eq!(snapshot.price("sonnet"), snapshot.price("claude-sonnet-5-5"));
    assert_eq!(snapshot.price("opus"), snapshot.price("claude-opus-5-5"));
    assert_ne!(snapshot.price("sonnet"), snapshot.price("claude-sonnet-4-5"));
}

#[test]
fn a_test_home_or_the_off_switch_never_starts_the_background_sync() {
    assert!(background_sync_allowed(None, false));
    assert!(!background_sync_allowed(None, true));
    assert!(!background_sync_allowed(Some("off"), false));
    assert!(!background_sync_allowed(Some("0"), false));
    // Every test binary carries the isolation marker, so no fetch (and no runtime) starts here.
    assert!(std::env::var_os("MAST_TEST_ORIGINAL_HOME").is_some());
    let dir = tempfile::tempdir().unwrap();
    assert!(!start_background_sync(shared(dir.path())));
}

#[test]
fn cost_rules() {
    let snapshot = fixture_snapshot();
    let model = Some("claude-sonnet-4-5");
    // 1000*3e-6 + 200*1.5e-5 + 4000*3e-7 + 500*3.75e-6 = 0.003+0.003+0.0012+0.001875
    let cost = snapshot.cost(model, &counts(1000, 200, 4000, 500)).unwrap();
    assert_eq!(cost.micros, 9_075);
    assert_eq!(cost.price_version, snapshot.version());
    assert_eq!(cost.price_fetched_ms, T0);
    // A priced model with zero counts costs a real zero, with its version.
    let zero = snapshot.cost(model, &counts(0, 0, 0, 0)).unwrap();
    assert_eq!(zero.micros, 0);
    assert_eq!(zero.price_version, snapshot.version());
    // One unmeasured count makes the whole cost unknown.
    let partial = TokenCounts { cache_write: None, ..counts(1000, 200, 4000, 0) };
    assert!(snapshot.cost(model, &partial).is_none());
    // A zero count of a class the price lacks is fine; a used one is not.
    assert_eq!(
        snapshot.cost(Some("claude-haiku-5-5"), &counts(1000, 1000, 0, 0)).unwrap().micros,
        6_000
    );
    assert!(snapshot.cost(Some("claude-haiku-5-5"), &counts(1000, 1000, 1, 0)).is_none());
}

#[test]
fn reasoning_price_is_ignored_and_the_total_is_rounded_once_half_up() {
    let price = ModelPrice { input: 0.5e-6, output: 0.0, cache_read: None, cache_write: None };
    // Three tokens at half a micro each is 1.5 micros: one rounding of the total
    // gives 2, where rounding each token first would give 0 or 3.
    assert_eq!(cost_micros(&price, &counts(3, 0, 0, 0)), Some(2));
    // The fixture's output_cost_per_reasoning_token of 1.0 must not be used.
    let cost = fixture_snapshot().cost(Some("claude-sonnet-4-5"), &counts(0, 1000, 0, 0)).unwrap();
    assert_eq!(cost.micros, 15_000);
}

#[test]
fn overflow_gives_no_cost() {
    let price = ModelPrice { input: 1e300, output: 0.0, cache_read: None, cache_write: None };
    assert_eq!(cost_micros(&price, &counts(u64::MAX, 0, 0, 0)), None);
}

#[test]
fn identical_content_gives_identical_version() {
    let a = build_cache(parse_litellm(FIXTURE.as_bytes()).unwrap(), T0);
    let b = build_cache(parse_litellm(FIXTURE.as_bytes()).unwrap(), T0 + DAY);
    assert_eq!(a.snapshot_version, b.snapshot_version);
    let changed = FIXTURE.replace("3e-6", "4e-6");
    let c = build_cache(parse_litellm(changed.as_bytes()).unwrap(), T0);
    assert_ne!(a.snapshot_version, c.snapshot_version);
}

#[tokio::test]
async fn first_use_with_no_cache_fetches_once_then_is_fresh() {
    let clock = Clock::at(T0);
    let (_dir, store) = store(&clock);
    let source = Fixture::ok(FIXTURE);
    assert!(store.snapshot().is_none());
    assert!(store.due());
    let SyncOutcome::Updated { models, .. } = store.sync_if_due(&source).await else {
        panic!("first use should fetch")
    };
    assert_eq!(models, 3);
    assert_eq!(store.sync_if_due(&source).await, SyncOutcome::NotDue);
    assert_eq!(source.calls(), 1);
    // A restart inside the week reads the stored cache and doesn't fetch.
    let reopened = PriceStore::with_clock(store.dir.clone(), clock.clone());
    assert!(reopened.snapshot().is_some());
    assert!(!reopened.due());
}

#[tokio::test]
async fn weekly_schedule_and_failure_backoff_floor() {
    let clock = Clock::at(T0);
    let (_dir, store) = store(&clock);
    let source = Fixture::ok(FIXTURE);
    store.refresh(&source).await;
    clock.set(T0 + 7 * DAY - 1);
    assert!(!store.due());
    clock.set(T0 + 7 * DAY);
    assert!(store.due());
    // A failed scheduled attempt moves the next one a week out, never a tight loop.
    source.set(Err("offline".into()));
    assert_eq!(store.sync_if_due(&source).await, SyncOutcome::Failed("offline".into()));
    clock.set(T0 + 13 * DAY);
    assert!(!store.due());
    clock.set(T0 + 14 * DAY);
    assert!(store.due());
    // A manual trigger ignores the floor.
    clock.set(T0 + 8 * DAY);
    source.set(Ok(FIXTURE.as_bytes().to_vec()));
    assert!(matches!(store.refresh(&source).await, SyncOutcome::Updated { .. }));
}

#[tokio::test]
async fn failed_fetch_keeps_the_stale_cache_and_records_the_error() {
    let clock = Clock::at(T0);
    let (_dir, store) = store(&clock);
    let source = Fixture::ok(FIXTURE);
    store.refresh(&source).await;
    let before = store.snapshot().unwrap();
    clock.set(T0 + 8 * DAY);
    for bad in [
        Err("fetch returned 503".to_owned()),
        Ok(b"{truncated".to_vec()),
        Ok(br#"{"sample_spec": {}}"#.to_vec()),
        Ok(vec![b' '; MAX_BODY_BYTES + 1]),
    ] {
        source.set(bad);
        assert!(matches!(store.refresh(&source).await, SyncOutcome::Failed(_)));
        let after = store.snapshot().unwrap();
        assert_eq!(after.version(), before.version());
        assert_eq!(after.fetched_at_ms(), T0);
        let status = store.status();
        assert_eq!(status.last_success_ms, Some(T0));
        assert_eq!(status.last_attempt_ms, Some(T0 + 8 * DAY));
        assert!(status.last_error.is_some());
        let from_disk = PriceStore::with_clock(store.dir.clone(), clock.clone());
        assert_eq!(from_disk.snapshot().unwrap().version(), before.version());
    }
    assert!(before.cost(Some("claude-sonnet-4-5"), &counts(1, 1, 0, 0)).is_some());
}

#[tokio::test]
async fn clock_going_backwards_stays_due_and_a_failed_fetch_keeps_the_cache() {
    let clock = Clock::at(T0);
    let (_dir, store) = store(&clock);
    let source = Fixture::ok(FIXTURE);
    store.refresh(&source).await;
    clock.set(T0 - DAY);
    assert!(store.due());
    source.set(Err("offline".into()));
    store.refresh(&source).await;
    assert!(store.snapshot().is_some());
    // The failed attempt was stamped in the future of this clock, and a later
    // reading still before it does not postpone the next one.
    clock.set(T0 - 2 * DAY);
    assert!(store.due());
}

#[tokio::test]
async fn corrupt_cache_reads_as_missing_and_a_good_fetch_replaces_it() {
    let clock = Clock::at(T0);
    let (_dir, store) = store(&clock);
    std::fs::create_dir_all(&store.dir).unwrap();
    std::fs::write(store.cache_path(), b"{\"schema\":").unwrap();
    std::fs::write(store.status_path(), b"garbage").unwrap();
    assert!(store.snapshot().is_none());
    assert_eq!(store.status(), PriceStatus::default());
    assert!(store.due());
    assert!(store.cache_path().exists(), "a corrupt cache is not deleted");
    let source = Fixture::ok(FIXTURE);
    assert!(matches!(store.refresh(&source).await, SyncOutcome::Updated { .. }));
    assert_eq!(store.status().last_success_ms, Some(T0));
    let unknown_schema = std::fs::read_to_string(store.cache_path())
        .unwrap()
        .replace("\"schema\":1", "\"schema\":9");
    std::fs::write(store.cache_path(), unknown_schema).unwrap();
    assert!(PriceStore::with_clock(store.dir.clone(), clock).snapshot().is_none());
}

#[tokio::test]
async fn concurrent_triggers_coalesce_into_one_fetch() {
    let clock = Clock::at(T0);
    let (_dir, store) = store(&clock);
    let mut source = Fixture::ok(FIXTURE);
    source.delay = Duration::from_millis(50);
    let (a, b) = tokio::join!(store.refresh(&source), store.refresh(&source));
    assert_eq!(source.calls(), 1);
    assert!(matches!(a, SyncOutcome::Updated { .. }));
    assert_eq!(a, b);
}

#[tokio::test]
async fn a_live_lock_means_already_fetching_and_a_stale_one_is_taken_over() {
    let clock = Clock::at(T0);
    let (_dir, store) = store(&clock);
    let source = Fixture::ok(FIXTURE);
    std::fs::create_dir_all(&store.dir).unwrap();
    std::fs::write(store.lock_path(), format!("{} {T0}", std::process::id())).unwrap();
    assert_eq!(store.refresh(&source).await, SyncOutcome::AlreadyFetching);
    assert_eq!(source.calls(), 0);
    assert!(store.snapshot().is_none());
    // Older than the fetch timeout plus margin: a recycled PID is still stale.
    clock.set(T0 + 2 * FETCH_TIMEOUT.as_millis() as i64 + LOCK_MARGIN_MS);
    assert!(matches!(store.refresh(&source).await, SyncOutcome::Updated { .. }));
    assert!(!store.lock_path().exists(), "the lock is released");
    // A holder that is not running is stale at once.
    std::fs::write(store.lock_path(), format!("{} {}", i32::MAX, clock.now_ms())).unwrap();
    assert!(matches!(store.refresh(&source).await, SyncOutcome::Updated { .. }));
    // An unreadable lock is stale.
    std::fs::write(store.lock_path(), "junk").unwrap();
    assert!(matches!(store.refresh(&source).await, SyncOutcome::Updated { .. }));
}

#[test]
fn start_removes_old_temp_files_and_keeps_young_ones() {
    let dir = tempfile::tempdir().unwrap();
    let pricing = dir.path().join("pricing");
    std::fs::create_dir_all(&pricing).unwrap();
    let old = pricing.join("prices.json.1.tmp");
    let young = pricing.join("status.json.2.tmp");
    let keep = pricing.join("prices.json");
    for path in [&old, &young, &keep] {
        std::fs::write(path, b"x").unwrap();
    }
    let long_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
    for path in [&old, &keep] {
        std::fs::File::options().write(true).open(path).unwrap().set_modified(long_ago).unwrap();
    }
    let _store = PriceStore::with_clock(pricing, Clock::at(T0));
    assert!(!old.exists());
    assert!(young.exists());
    assert!(keep.exists(), "only temporary files are removed");
}

#[tokio::test]
async fn the_anonymous_request_carries_only_a_generic_user_agent() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/prices.json", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buffer = vec![0; 4096];
        let read = socket.read(&mut buffer).await.unwrap();
        let reply = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{FIXTURE}",
            FIXTURE.len()
        );
        socket.write_all(reply.as_bytes()).await.unwrap();
        String::from_utf8_lossy(&buffer[..read]).to_lowercase()
    });
    let body = HttpPriceSource { url }.fetch().await.unwrap();
    assert!(parse_litellm(&body).is_ok());
    let request = server.await.unwrap();
    assert!(request.starts_with("get /prices.json "));
    assert!(request.contains("user-agent: mast-pricing-sync"));
    for header in ["authorization", "cookie", "x-", "referer", "from:"] {
        assert!(!request.contains(&format!("\n{header}")), "{request}");
    }
}
