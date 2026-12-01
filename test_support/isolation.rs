//! Process-wide home isolation, installed before the test harness starts threads.
//!
//! The isolated home lives under `/tmp` (deliberately not an on-disk `TMPDIR`:
//! timing tests depend on tmpfs). A second sibling directory becomes the
//! process `TMPDIR`, so everything that calls `std::env::temp_dir()` (engine
//! command-run dirs, scratch dirs, `tempfile`) lands somewhere this process
//! owns. Both directories are removed by an `atexit` handler. Cleanup of
//! directories left by abrupt exit is deferred.

/// A re-executed cleanup probe may initialize inside its parent's isolated scratch.
pub(crate) const EXIT_PROBE_ROOT: &str = "MAST_TEST_ISOLATION_EXIT_PROBE_ROOT";

pub(crate) fn test_home() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME").map(std::path::PathBuf::from)
}

#[cfg(unix)]
mod cleanup {
    use std::path::PathBuf;
    use std::sync::OnceLock;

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
}

#[ctor::ctor(unsafe)]
fn isolate_test_home() {
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    // Fake harnesses have no provider quota to read; the engine skips the gate for them.
    // SAFETY: the constructor runs before the test harness starts threads.
    unsafe { std::env::set_var("MAST_TEST_QUOTA_GATE_OFF", "1") };
    let original_home = std::env::var_os("MAST_TEST_ORIGINAL_HOME")
        .map(PathBuf::from)
        .or_else(test_home)
        .expect("test isolation requires an original home directory");
    // A test may re-execute its own binary with a deliberately selected fake
    // HOME or with individual config variables unset. Preserve that fixture
    // when the inherited isolation marker is present and its paths are safe.
    let probe_root = if std::env::var_os("MAST_TEST_ORIGINAL_HOME").is_some()
        && let Some(inherited_home) = test_home()
    {
        assert!(
            !inherited_home.starts_with(&original_home),
            "inherited test HOME reaches the original home"
        );
        let original =
            std::fs::canonicalize(&original_home).unwrap_or_else(|_| original_home.clone());
        let inherited = std::fs::canonicalize(&inherited_home).unwrap_or(inherited_home);
        assert!(
            inherited.is_absolute() && !inherited.starts_with(&original),
            "inherited test HOME reaches the original home"
        );
        for key in ["CLAUDE_CONFIG_DIR", "CODEX_HOME", "MAST_DATA_DIR"] {
            if let Some(value) = std::env::var_os(key) {
                assert!(
                    !std::path::Path::new(&value).starts_with(&original_home),
                    "{key} reaches the original home"
                );
                let path = std::fs::canonicalize(&value).unwrap_or_else(|_| PathBuf::from(value));
                assert!(
                    path.is_absolute() && !path.starts_with(&original),
                    "{key} reaches the original home"
                );
            }
        }
        let Some(root) = std::env::var_os(EXIT_PROBE_ROOT) else {
            return;
        };
        let root = std::fs::canonicalize(root).expect("resolve cleanup probe root");
        let scratch =
            std::fs::canonicalize(std::env::temp_dir()).expect("resolve inherited scratch");
        assert!(
            root.parent() == Some(scratch.as_path())
                && !root.starts_with(&original)
                && !root.starts_with(&inherited),
            "cleanup probe root must be directly inside the inherited isolated scratch"
        );
        // The consolidated test binary links this constructor more than once.
        // Consume the validated override before changing HOME and TMPDIR so
        // subsequent constructors use the ordinary inherited-isolation path.
        // SAFETY: the constructor runs before the test harness starts threads.
        unsafe { std::env::remove_var(EXIT_PROBE_ROOT) };
        Some(root)
    } else {
        None
    };
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before epoch")
        .as_nanos();
    let temporary_root = probe_root.unwrap_or_else(|| PathBuf::from("/tmp"));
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
    create_private_dir(&home).expect("create isolated test home");
    // A sibling (not a child) of the home, so tests that inspect HOME see no
    // extra entry. Becomes TMPDIR so `std::env::temp_dir()` users are cleaned up.
    let scratch = temporary_root.join(format!("mast-test-tmp-{}-{timestamp}", std::process::id()));
    create_private_dir(&scratch).expect("create isolated test temp dir");
    #[cfg(unix)]
    cleanup::remove_at_exit(vec![home.clone(), scratch.clone()]);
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

fn create_private_dir(path: &std::path::Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}
