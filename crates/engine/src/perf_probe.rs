//! Opt-in engine cost counters: registry lock hold and wait time per call
//! site, thread CPU per named span, and bytes per watch stream. Off by
//! default (one relaxed atomic load per probe); `MAST_PERF_PROBE=1` turns
//! them on and logs the top entries every minute, and benchmarks read them
//! with [`snapshot`]. Built for machines where `perf` is unavailable.

use std::collections::HashMap;
use std::panic::Location;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

static ENABLED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stat {
    pub count: u64,
    /// Wall time spent holding the lock, or inside the span.
    pub busy_ns: u64,
    /// Wall time spent waiting for the lock.
    pub wait_ns: u64,
    /// Thread CPU time inside the span (spans only).
    pub cpu_ns: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    Site(&'static str, u32),
    Span(&'static str),
}

impl Key {
    fn label(self) -> String {
        match self {
            Key::Site(file, line) => format!("lock {file}:{line}"),
            Key::Span(name) => name.to_owned(),
        }
    }
}

static TABLE: LazyLock<Mutex<HashMap<Key, Stat>>> = LazyLock::new(Default::default);

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

fn add(key: Key, f: impl FnOnce(&mut Stat)) {
    let mut table = TABLE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let stat = table.entry(key).or_default();
    stat.count += 1;
    f(stat);
}

/// All entries, labelled, largest busy time first.
pub fn snapshot() -> Vec<(String, Stat)> {
    let table = TABLE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut out: Vec<(String, Stat)> = table.iter().map(|(k, v)| (k.label(), *v)).collect();
    out.sort_by(|a, b| (b.1.busy_ns + b.1.wait_ns).cmp(&(a.1.busy_ns + a.1.wait_ns)));
    out
}

pub fn reset() {
    TABLE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
}

pub fn thread_cpu_ns() -> u64 {
    let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: clock_gettime writes the timespec on success; on failure we
    // report zero instead of reading it.
    if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, time.as_mut_ptr()) } != 0 {
        return 0;
    }
    // SAFETY: initialised by the successful call above.
    let time = unsafe { time.assume_init() };
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}

/// Lock-site timer: started before `lock()`, `locked()` once acquired,
/// recorded on drop (after the guard it measures was dropped).
pub struct LockTimer {
    site: Option<(&'static Location<'static>, Instant)>,
    acquired: Option<Instant>,
}

impl LockTimer {
    #[track_caller]
    pub fn start() -> Self {
        Self::at(Location::caller())
    }

    pub fn at(site: &'static Location<'static>) -> Self {
        Self {
            site: enabled().then(|| (site, Instant::now())),
            acquired: None,
        }
    }

    pub fn locked(&mut self) {
        if self.site.is_some() {
            self.acquired = Some(Instant::now());
        }
    }
}

impl Drop for LockTimer {
    fn drop(&mut self) {
        let Some((site, started)) = self.site else { return };
        let acquired = self.acquired.unwrap_or(started);
        let wait = acquired.duration_since(started).as_nanos() as u64;
        let busy = acquired.elapsed().as_nanos() as u64;
        add(Key::Site(site.file(), site.line()), |s| {
            s.wait_ns += wait;
            s.busy_ns += busy;
        });
    }
}

/// Named span: wall and thread CPU time between creation and drop.
pub struct Span {
    name: &'static str,
    started: Option<(Instant, u64)>,
    bytes: u64,
}

pub fn span(name: &'static str) -> Span {
    Span {
        name,
        started: enabled().then(|| (Instant::now(), thread_cpu_ns())),
        bytes: 0,
    }
}

impl Span {
    pub fn add_bytes(&mut self, bytes: usize) {
        self.bytes += bytes as u64;
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        let Some((started, cpu)) = self.started else { return };
        let busy = started.elapsed().as_nanos() as u64;
        // A span that crossed an await may end on another thread; its CPU
        // reading is then meaningless, so it is left out.
        let cpu = thread_cpu_ns().saturating_sub(cpu).min(busy);
        let bytes = self.bytes;
        add(Key::Span(self.name), |s| {
            s.busy_ns += busy;
            s.cpu_ns += cpu;
            s.bytes += bytes;
        });
    }
}

/// Count one event (no timing).
pub fn count(name: &'static str, bytes: usize) {
    if enabled() {
        add(Key::Span(name), |s| s.bytes += bytes as u64);
    }
}

/// `MAST_PERF_PROBE=1`: enable and log the top entries every minute.
pub fn init_from_env() {
    if mast_proto::env::var("MAST_PERF_PROBE").ok().as_deref() != Some("1") || enabled() {
        return;
    }
    set_enabled(true);
    tokio::spawn(async {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
        tick.tick().await;
        loop {
            tick.tick().await;
            for (label, s) in snapshot().into_iter().take(25) {
                tracing::info!(
                    target: "mast_perf_probe",
                    label,
                    count = s.count,
                    busy_ms = s.busy_ns / 1_000_000,
                    wait_ms = s.wait_ns / 1_000_000,
                    cpu_ms = s.cpu_ns / 1_000_000,
                    bytes = s.bytes,
                    "perf probe"
                );
            }
            reset();
        }
    });
}

static NAMES: LazyLock<Mutex<std::collections::HashSet<&'static str>>> = LazyLock::new(Default::default);

fn intern(full: String) -> &'static str {
    let mut names = NAMES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    match names.get(full.as_str()) {
        Some(name) => name,
        None => {
            let leaked: &'static str = Box::leak(full.into_boxed_str());
            names.insert(leaked);
            leaked
        }
    }
}

/// [`span`] for a runtime name (an RPC method, a tool). Names are interned
/// once; only call this with a bounded set of names.
pub fn span_dyn(prefix: &'static str, name: &str) -> Span {
    if !enabled() {
        return Span { name: "", started: None, bytes: 0 };
    }
    span(intern(format!("{prefix}{name}")))
}

/// [`count`] for a runtime name, interned like [`span_dyn`].
pub fn count_dyn(prefix: &'static str, name: &str) {
    if enabled() {
        add(Key::Span(intern(format!("{prefix}{name}"))), |_| {});
    }
}

/// Times every RPC by method (`rpc.<method>`; for a stream, until its
/// first frame is ready) when the probe is on.
pub struct ProbedService(pub std::sync::Arc<dyn mast_rpc::RpcService>);

#[async_trait::async_trait]
impl mast_rpc::RpcService for ProbedService {
    async fn handle(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<mast_rpc::RpcReply, mast_rpc::RpcError> {
        let _span = span_dyn("rpc.", method);
        self.0.handle(method, params).await
    }
}
