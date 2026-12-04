//! Bound native watcher instances across engine services. Unwatched entries use
//! their existing periodic repair passes.
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Budget {
    used: AtomicUsize,
    limit: usize,
}

impl Budget {
    fn acquire(&'static self) -> Option<Permit> {
        self.used
            .try_update(Ordering::AcqRel, Ordering::Relaxed, |used| {
                (used < self.limit).then_some(used + 1)
            })
            .ok()
            .map(|_| Permit(self))
    }
}

struct Permit(&'static Budget);
impl Drop for Permit {
    fn drop(&mut self) {
        self.0.used.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) struct Watcher {
    watcher: notify::RecommendedWatcher,
    _permit: Permit,
}

impl Watcher {
    pub(crate) fn new(
        callback: impl FnMut(Result<notify::Event, notify::Error>) + Send + 'static,
    ) -> Option<Self> {
        static BUDGET: OnceLock<Budget> = OnceLock::new();
        let budget = BUDGET.get_or_init(|| Budget {
            used: AtomicUsize::new(0),
            limit: watcher_limit(),
        });
        let permit = budget.acquire()?;
        let watcher = notify::recommended_watcher(callback).ok()?;
        Some(Self {
            watcher,
            _permit: permit,
        })
    }

    pub(crate) fn unwatch(&mut self, path: &std::path::Path) -> notify::Result<()> {
        notify::Watcher::unwatch(&mut self.watcher, path)
    }

    pub(crate) fn watch(
        &mut self,
        path: &std::path::Path,
        mode: notify::RecursiveMode,
    ) -> notify::Result<()> {
        notify::Watcher::watch(&mut self.watcher, path, mode)
    }
}

/// A conservative snapshot of visible inotify consumption for this user. Other
/// processes may be inaccessible; the kernel's errors remain the final guard.
#[derive(Clone, Copy, Debug)]
struct InotifyUsage {
    instances: usize,
    watches: usize,
    max_instances: usize,
    max_watches: usize,
}

impl InotifyUsage {
    fn near_limit(self) -> bool {
        self.instances.saturating_mul(10) >= self.max_instances.saturating_mul(9)
            || self.watches.saturating_mul(10) >= self.max_watches.saturating_mul(9)
    }
}

#[cfg(target_os = "linux")]
fn sample_inotify_usage() -> Option<InotifyUsage> {
    use std::os::unix::fs::MetadataExt;
    let read_limit = |name: &str| -> Option<usize> {
        std::fs::read_to_string(format!("/proc/sys/fs/inotify/{name}")).ok()?.trim().parse().ok()
    };
    let mut usage = InotifyUsage {
        instances: 0, watches: 0,
        max_instances: read_limit("max_user_instances")?,
        max_watches: read_limit("max_user_watches")?,
    };
    let uid = unsafe { libc::geteuid() };
    for process in std::fs::read_dir("/proc").ok()?.flatten() {
        if !process.file_name().to_string_lossy().bytes().all(|c| c.is_ascii_digit()) { continue; }
        if process.metadata().ok().is_none_or(|meta| meta.uid() != uid) { continue; }
        let Ok(fds) = std::fs::read_dir(process.path().join("fd")) else { continue };
        for fd in fds.flatten() {
            if std::fs::read_link(fd.path()).ok().is_none_or(|p| p != std::path::Path::new("anon_inode:inotify")) { continue; }
            usage.instances += 1;
            if let Ok(info) = std::fs::read_to_string(process.path().join("fdinfo").join(fd.file_name())) {
                usage.watches += info.lines().filter(|line| line.starts_with("inotify wd:")).count();
            }
        }
    }
    Some(usage)
}

pub(crate) fn inotify_near_limit() -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::sync::Mutex;
        use std::time::{Duration, Instant};
        static CACHE: OnceLock<Mutex<Option<(Instant, Option<InotifyUsage>)>>> = OnceLock::new();
        let mut cache = CACHE.get_or_init(|| Mutex::new(None)).lock().unwrap_or_else(|e| e.into_inner());
        if cache.as_ref().is_none_or(|(at, _)| at.elapsed() >= Duration::from_secs(5)) {
            *cache = Some((Instant::now(), sample_inotify_usage()));
        }
        return cache.as_ref().and_then(|(_, usage)| *usage).is_some_and(InotifyUsage::near_limit);
    }
    #[cfg(not(target_os = "linux"))]
    false
}

fn watcher_limit() -> usize {
    // FSEvents registration serializes through the macOS daemon. Most isolated
    // tests only need the repair path; watcher coverage keeps native watching.
    if std::env::var_os("MAST_TEST_ORIGINAL_HOME").is_some()
        && std::env::var("MAST_TEST_DISABLE_NATIVE_WATCHERS").as_deref() == Ok("1")
    {
        return 0;
    }
    #[cfg(unix)]
    {
        let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) } == 0 {
            let soft = unsafe { limit.assume_init() }.rlim_cur;
            return (soft / 2).min(256) as usize;
        }
    }
    128
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn injected_inotify_limits_trigger_fallback() {
        let mut usage = InotifyUsage { instances: 8, watches: 89, max_instances: 10, max_watches: 100 };
        assert!(!usage.near_limit());
        usage.watches = 90;
        assert!(usage.near_limit());
        usage.watches = 1;
        usage.instances = 9;
        assert!(usage.near_limit());
    }

    #[test]
    fn permits_are_bounded_and_released() {
        static BUDGET: Budget = Budget {
            used: AtomicUsize::new(0),
            limit: 2,
        };
        let first = BUDGET.acquire().unwrap();
        let second = BUDGET.acquire().unwrap();
        assert!(BUDGET.acquire().is_none());
        drop(first);
        assert!(BUDGET.acquire().is_some());
        drop(second);
    }
}
