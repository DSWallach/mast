//! The test isolation in `test_support/isolation.rs` must not leave directories behind in `/tmp`:
//! the isolated home and the process `TMPDIR` are removed when the test process exits, and a later
//! process sweeps stale directories whose owner is gone.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

const PROBE_ENV: &str = "MAST_TEST_DIR_CLEANUP_PROBE";
const PROBE_TEST: &str = "test_dir_cleanup::cleanup_probe_child";

/// Runs only as the re-executed child of the tests below: records where its isolated dirs are and
/// writes into them, then exits normally so the exit handler has work to do.
#[test]
fn cleanup_probe_child() {
    let Some(out) = std::env::var_os(PROBE_ENV) else {
        return;
    };
    let tmp = std::env::temp_dir();
    let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
    // What the engine does for command runs: a directory below `temp_dir()` with files in it.
    let runs = tmp.join("mast-command-runs-probe");
    std::fs::create_dir_all(&runs).unwrap();
    std::fs::write(runs.join("run.log"), "x").unwrap();
    std::fs::write(home.join("file"), "x").unwrap();
    std::fs::write(&out, format!("{}\n{}\n", home.display(), tmp.display())).unwrap();
}

/// Re-executes this binary as a fresh process with no inherited isolation, so it builds (and must
/// clean up) its own isolated directories.
fn run_probe_child(out: &Path) {
    let original_home = std::env::var_os("MAST_TEST_ORIGINAL_HOME").expect("isolation marker");
    let status = Command::new(std::env::current_exe().unwrap())
        .args([PROBE_TEST, "--exact", "--nocapture"])
        .env(PROBE_ENV, out)
        .env("HOME", original_home)
        .env_remove("MAST_TEST_ORIGINAL_HOME")
        .env_remove("TMPDIR")
        .status()
        .unwrap();
    assert!(status.success(), "probe child failed: {status}");
}

#[test]
fn isolated_home_and_temp_dir_are_removed_at_process_exit() {
    let out = std::env::temp_dir().join("cleanup-probe-out");
    run_probe_child(&out);
    let recorded = std::fs::read_to_string(&out).unwrap();
    let mut lines = recorded.lines().map(PathBuf::from);
    let (home, tmp) = (lines.next().unwrap(), lines.next().unwrap());
    assert!(home.starts_with("/tmp") && tmp.starts_with("/tmp"), "{home:?} {tmp:?}");
    assert!(
        tmp.file_name().unwrap().to_string_lossy().starts_with("mast-test-tmp-"),
        "child TMPDIR is its own isolated dir: {tmp:?}"
    );
    assert_ne!(home, tmp);
    assert!(!home.exists(), "isolated home leaked: {home:?}");
    assert!(!tmp.exists(), "isolated temp dir (command-run dirs) leaked: {tmp:?}");
}

#[test]
fn stale_dirs_of_dead_processes_are_swept_but_live_or_recent_ones_are_kept() {
    // A pid that is certainly dead: a child we already waited for.
    let mut finished = Command::new("true").spawn().unwrap();
    let dead_pid = finished.id();
    finished.wait().unwrap();

    let old = SystemTime::now() - Duration::from_secs(3 * 60 * 60);
    let make = |name: String, aged: bool| {
        let dir = PathBuf::from("/tmp").join(name);
        std::fs::create_dir_all(dir.join("inner")).unwrap();
        if aged {
            std::fs::File::open(&dir).unwrap().set_modified(old).unwrap();
        }
        dir
    };
    let unique = std::process::id();
    let stale = make(format!("mast-test-home-{dead_pid}-{unique}"), true);
    let stale_tmp = make(format!("mast-test-tmp-{dead_pid}-{unique}"), true);
    // Live owner: this very process, however old the name says it is.
    let live = make(format!("mast-test-home-{}-{unique}", std::process::id()), true);
    // Dead owner but too recent by name (nanos near now).
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos();
    let recent = make(format!("mast-test-home-{dead_pid}-{now}"), true);
    // Dead owner, old name, but modified recently.
    let touched = make(format!("mast-test-tmp-{dead_pid}-{}", unique + 1), false);
    // Not ours to touch: wrong prefix.
    let foreign = make(format!("mast-other-{dead_pid}-{unique}"), true);

    // Bypass the once-per-interval throttle so the child sweeps.
    let uid = std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&stale).unwrap());
    let _ = std::fs::remove_file(format!("/tmp/mast-test-sweep-{uid}"));
    let out = std::env::temp_dir().join("cleanup-probe-out");
    run_probe_child(&out);

    let swept = (!stale.exists(), !stale_tmp.exists());
    let kept = (live.exists(), recent.exists(), touched.exists(), foreign.exists());
    for dir in [&stale, &stale_tmp, &live, &recent, &touched, &foreign] {
        let _ = std::fs::remove_dir_all(dir);
    }
    assert_eq!(swept, (true, true), "stale dirs of a dead pid are swept");
    assert_eq!(kept, (true, true, true, true), "live, recent, touched and foreign dirs are kept");
}
