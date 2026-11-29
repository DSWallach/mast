//! Process-wide home isolation, installed before the test harness starts threads.
//!
//! The isolated home lives under `/tmp` (deliberately not an on-disk `TMPDIR`:
//! timing tests depend on tmpfs). A second sibling directory becomes the
//! process `TMPDIR`, so everything that calls `std::env::temp_dir()` (engine
//! command-run dirs, scratch dirs, `tempfile`) lands somewhere this process
//! owns. Both directories are removed by an `atexit` handler. A process that is
//! killed or aborts skips that handler, so later runs sweep stale directories
//! left by dead pids (see `cleanup::sweep_stale`; bounded per pass).

#[cfg(unix)]
mod cleanup {
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    const HOME_PREFIX: &str = "mast-test-home-";
    const TMP_PREFIX: &str = "mast-test-tmp-";
    /// A directory must be at least this old (by name and by mtime) to be swept.
    const STALE_AFTER: Duration = Duration::from_secs(60 * 60);
    /// At most one sweep per this interval, so a nextest run (one process per
    /// test) does not list `/tmp` once per test.
    const SWEEP_INTERVAL: Duration = Duration::from_secs(10 * 60);
    /// One pass stops after this long (or this many removals), so a backlog of
    /// tens of thousands of stale directories never stalls a test's start. A
    /// pass that stops early clears the stamp, so the next process continues.
    const SWEEP_BUDGET: Duration = Duration::from_millis(150);
    const SWEEP_MAX_REMOVALS: usize = 1000;

    static OWNED: OnceLock<Vec<PathBuf>> = OnceLock::new();

    unsafe extern "C" {
        fn atexit(callback: extern "C" fn()) -> std::os::raw::c_int;
    }

    extern "C" fn remove_owned_dirs() {
        if let Some(dirs) = OWNED.get() {
            for dir in dirs {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    /// Remove `dirs` when this process exits normally (including after test
    /// failures, which exit through `process::exit`).
    pub fn remove_at_exit(dirs: Vec<PathBuf>) {
        if OWNED.set(dirs).is_ok() {
            // SAFETY: the callback is `extern "C"` and only touches a `OnceLock`.
            unsafe {
                atexit(remove_owned_dirs);
            }
        }
    }

    /// `mast-test-{home,tmp}-<pid>-<nanos>` -> (pid, nanos).
    fn parse(name: &str) -> Option<(u32, u128)> {
        let rest = name
            .strip_prefix(HOME_PREFIX)
            .or_else(|| name.strip_prefix(TMP_PREFIX))?;
        let (pid, nanos) = rest.split_once('-')?;
        Some((pid.parse().ok()?, nanos.parse().ok()?))
    }

    /// Remove this user's `mast-test-{home,tmp}-*` directories under `root`
    /// whose owning pid is gone and that are older than `STALE_AFTER`.
    /// Never touches other users' entries, symlinks, or anything it did not
    /// name-match. Skipped where `/proc` is unavailable (cannot prove death).
    pub fn sweep_stale(root: &Path, own_uid: u32, own_pid: u32) {
        use std::os::unix::fs::MetadataExt;
        if !Path::new("/proc/self").exists() {
            return;
        }
        let stamp = root.join(format!("mast-test-sweep-{own_uid}"));
        if let Ok(modified) = std::fs::metadata(&stamp).and_then(|m| m.modified())
            && modified.elapsed().is_ok_and(|age| age < SWEEP_INTERVAL)
        {
            return;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        if std::fs::write(&stamp, now.to_string()).is_err() {
            return;
        }
        let Ok(entries) = std::fs::read_dir(root) else {
            return;
        };
        let started = std::time::Instant::now();
        let mut removed = 0;
        for entry in entries.flatten() {
            if started.elapsed() >= SWEEP_BUDGET || removed >= SWEEP_MAX_REMOVALS {
                // More may remain: let the next process continue right away.
                let _ = std::fs::remove_file(&stamp);
                return;
            }
            let name = entry.file_name();
            let Some((pid, nanos)) = name.to_str().and_then(parse) else {
                continue;
            };
            if pid == own_pid || Path::new(&format!("/proc/{pid}")).exists() {
                continue;
            }
            if now.saturating_sub(nanos) < STALE_AFTER.as_nanos() {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.is_dir()
                || meta.uid() != own_uid
                || meta.modified().ok().and_then(|m| m.elapsed().ok()).is_none_or(|age| age < STALE_AFTER)
            {
                continue;
            }
            if std::fs::remove_dir_all(&path).is_ok() {
                removed += 1;
            }
        }
    }
}

#[ctor::ctor(unsafe)]
fn isolate_test_home() {
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    let original_home = std::env::var_os("MAST_TEST_ORIGINAL_HOME")
        .or_else(|| std::env::var_os("HOME"))
        .expect("test isolation requires an original home directory");
    // A test may re-execute its own binary with a deliberately selected fake
    // HOME or with individual config variables unset. Preserve that fixture
    // when the inherited isolation marker is present and its paths are safe.
    if std::env::var_os("MAST_TEST_ORIGINAL_HOME").is_some()
        && let Some(inherited_home) = std::env::var_os("HOME") {
            assert!(
                !std::path::Path::new(&inherited_home)
                    .starts_with(std::path::Path::new(&original_home)),
                "inherited test HOME reaches the original home"
            );
            let original = std::fs::canonicalize(&original_home)
                .unwrap_or_else(|_| PathBuf::from(&original_home));
            let inherited = std::fs::canonicalize(&inherited_home)
                .unwrap_or_else(|_| PathBuf::from(&inherited_home));
            assert!(
                inherited.is_absolute() && !inherited.starts_with(&original),
                "inherited test HOME reaches the original home"
            );
            for key in [
                "CLAUDE_CONFIG_DIR",
                "CODEX_HOME",
                "MAST_DATA_DIR",
            ] {
                if let Some(value) = std::env::var_os(key) {
                    assert!(
                        !std::path::Path::new(&value)
                            .starts_with(std::path::Path::new(&original_home)),
                        "{key} reaches the original home"
                    );
                    let path =
                        std::fs::canonicalize(&value).unwrap_or_else(|_| PathBuf::from(&value));
                    assert!(
                        path.is_absolute() && !path.starts_with(&original),
                        "{key} reaches the original home"
                    );
                }
            }
            return;
        }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before epoch")
        .as_nanos();
    let temporary_root = PathBuf::from("/tmp");
    assert!(
        !temporary_root.starts_with(std::path::Path::new(&original_home)),
        "test temporary directory is inside the original home"
    );
    let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(std::path::Path::parent)
        .expect("workspace root");
    assert!(
        !temporary_root.starts_with(workspace),
        "test temporary directory is inside the workspace"
    );
    let home = temporary_root.join(format!("mast-test-home-{}-{timestamp}", std::process::id()));
    std::fs::create_dir(&home).expect("create isolated test home");
    // A sibling (not a child) of the home, so tests that inspect HOME see no
    // extra entry. Becomes TMPDIR so `std::env::temp_dir()` users are cleaned up.
    let scratch = temporary_root.join(format!("mast-test-tmp-{}-{timestamp}", std::process::id()));
    std::fs::create_dir(&scratch).expect("create isolated test temp dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let own_uid = std::fs::metadata(&home).map_or(u32::MAX, |m| m.uid());
        if own_uid != u32::MAX {
            cleanup::sweep_stale(&temporary_root, own_uid, std::process::id());
        }
        cleanup::remove_at_exit(vec![home.clone(), scratch.clone()]);
    }
    // The `codex` CLI refuses to start when CODEX_HOME names a missing directory.
    std::fs::create_dir(home.join(".codex")).expect("create isolated CODEX_HOME");

    // SAFETY: the constructor runs before the Rust test harness starts threads.
    unsafe {
        std::env::set_var("MAST_TEST_ORIGINAL_HOME", original_home);
        std::env::set_var("HOME", &home);
        std::env::set_var("TMPDIR", &scratch);
        std::env::set_var("CLAUDE_CONFIG_DIR", home.join(".claude"));
        std::env::set_var("CODEX_HOME", home.join(".codex"));
        std::env::set_var("MAST_DATA_DIR", home.join(".mast"));
    }
}
