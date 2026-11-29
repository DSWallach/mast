//! Regressions for normal exit and the Linux orphan sweep. The child and the
//! sweep both operate below scratch directories owned by their test fixture.

use super::test_isolation::{EXIT_PROBE_ROOT, test_home};
use std::path::{Path, PathBuf};
use std::process::Command;

const PROBE_TEST: &str = "test_dir_cleanup::cleanup_probe_child";

fn assert_probe_dir(root: &Path, dir: &Path, prefix: &str) {
    assert_eq!(
        dir.parent(),
        Some(root),
        "{dir:?} is outside the probe root"
    );
    assert!(
        dir.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(prefix),
        "{dir:?} is not a freshly initialized probe directory"
    );
}

#[test]
fn cleanup_probe_child() {
    let Some(root) = std::env::var_os(EXIT_PROBE_ROOT).map(PathBuf::from) else {
        return;
    };
    let tmp = std::env::temp_dir();
    let home = test_home().expect("child has an isolated home");
    assert_probe_dir(&root, &home, "mast-test-home-");
    assert_probe_dir(&root, &tmp, "mast-test-tmp-");
    let runs = tmp.join("mast-command-runs-probe");
    std::fs::create_dir(&runs).unwrap();
    std::fs::write(runs.join("run.log"), "x").unwrap();
    std::fs::write(home.join("file"), "x").unwrap();
    std::fs::write(
        root.join("paths"),
        format!("{}\n{}\n", home.display(), tmp.display()),
    )
    .unwrap();
}

#[test]
fn isolated_home_and_temp_dir_are_removed_at_process_exit() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args([PROBE_TEST, "--exact", "--nocapture"])
        .env(EXIT_PROBE_ROOT, &root)
        .status()
        .unwrap();
    assert!(status.success(), "probe child failed: {status}");

    let recorded = std::fs::read_to_string(root.join("paths")).unwrap();
    let mut lines = recorded.lines().map(PathBuf::from);
    let (home, tmp) = (lines.next().unwrap(), lines.next().unwrap());
    assert_probe_dir(&root, &home, "mast-test-home-");
    assert_probe_dir(&root, &tmp, "mast-test-tmp-");
    assert!(!home.exists(), "isolated home leaked: {home:?}");
    assert!(
        !tmp.exists(),
        "isolated temp dir (command-run dirs) leaked: {tmp:?}"
    );
}

#[cfg(target_os = "linux")]
mod linux {
    use super::super::test_isolation::{create_private_dir, sweep};
    use super::*;
    use std::fs::{self, File};
    use std::os::unix::fs::{MetadataExt, symlink};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    // Linux's process ID limit is well below the maximum signed integer.
    // A reaped child PID could be reused while the test is running.
    const DEAD_PID: i32 = i32::MAX;

    fn stale_dir(root: &Path, prefix: &str, pid: impl std::fmt::Display, nanos: u128) -> PathBuf {
        let dir = root.join(format!("{prefix}-{pid}-{nanos}"));
        create_private_dir(&dir).unwrap();
        age_dir(&dir);
        dir
    }

    fn age_dir(dir: &Path) {
        let old = SystemTime::now() - Duration::from_secs(3 * 60 * 60);
        File::open(dir).unwrap().set_modified(old).unwrap();
    }

    fn sweep_root(fixture: &tempfile::TempDir) -> PathBuf {
        let root = fixture.path().join("sweep-root");
        create_private_dir(&root).unwrap();
        root
    }

    fn control_dir(root: &Path) -> PathBuf {
        let uid = fs::metadata(root).unwrap().uid();
        root.join(format!("mast-test-sweep-private-{uid}"))
    }

    #[test]
    fn stale_dirs_of_dead_processes_are_swept_but_live_or_recent_ones_are_kept() {
        if !sweep::supported() {
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let root = &sweep_root(&fixture);
        let stale = stale_dir(root, "mast-test-home", DEAD_PID, 1);
        let stale_tmp = stale_dir(root, "mast-test-tmp", DEAD_PID, 1);
        create_private_dir(&stale_tmp.join("nested")).unwrap();
        fs::write(stale_tmp.join("nested/log"), "x").unwrap();

        // PID 1 is alive in this PID namespace. This exercises the liveness check.
        let live = stale_dir(root, "mast-test-home", 1, 1);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let recent = stale_dir(root, "mast-test-home", DEAD_PID, now);
        let touched = root.join(format!("mast-test-tmp-{DEAD_PID}-2"));
        create_private_dir(&touched).unwrap();
        let foreign = stale_dir(root, "mast-other", DEAD_PID, 1);
        let link = root.join(format!("mast-test-home-{DEAD_PID}-3"));
        symlink(&foreign, &link).unwrap();
        symlink(&foreign, stale_tmp.join("nested/link")).unwrap();
        age_dir(&stale_tmp);

        sweep::sweep_stale(root);
        assert!(!stale.exists() && !stale_tmp.exists());
        for kept in [live, recent, touched, foreign, link] {
            assert!(kept.exists(), "swept {kept:?}");
        }
    }

    #[test]
    fn orphan_sweep_admission_is_private_exclusive_and_throttled() {
        if !sweep::supported() {
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let sweep_root = sweep_root(&fixture);
        let unrelated = fixture.path().join("unrelated");
        create_private_dir(&unrelated).unwrap();
        let control = control_dir(&sweep_root);
        let first = stale_dir(&sweep_root, "mast-test-home", DEAD_PID, 1);

        symlink(&unrelated, &control).unwrap();
        sweep::sweep_stale(&sweep_root);
        assert!(first.exists());
        assert_eq!(fs::read_dir(&unrelated).unwrap().count(), 0);
        fs::remove_file(&control).unwrap();
        create_private_dir(&control).unwrap();

        let stamp = control.join("last-completed");
        let sentinel = unrelated.join("sentinel");
        fs::write(&sentinel, "keep").unwrap();
        symlink(&sentinel, &stamp).unwrap();
        sweep::sweep_stale(&sweep_root);
        assert!(first.exists());
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "keep");
        fs::remove_file(&stamp).unwrap();

        let lock = File::open(&control).unwrap();
        lock.try_lock().unwrap();
        sweep::sweep_stale(&sweep_root);
        assert!(first.exists());
        drop(lock);

        sweep::sweep_stale(&sweep_root);
        assert!(!first.exists());
        let second = stale_dir(&sweep_root, "mast-test-home", DEAD_PID, 2);
        sweep::sweep_stale(&sweep_root);
        assert!(second.exists());
    }

    #[test]
    fn orphan_sweep_checks_its_budget_inside_a_stale_tree() {
        if !sweep::supported() {
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let root = &sweep_root(&fixture);
        let stale = stale_dir(root, "mast-test-tmp", DEAD_PID, 1);
        for i in 0..32 {
            fs::write(stale.join(i.to_string()), "x").unwrap();
        }
        age_dir(&stale);

        sweep::sweep_with_limit(root, 16);
        let remaining = fs::read_dir(&stale).unwrap().count();
        assert!((1..32).contains(&remaining), "remaining files: {remaining}");
        assert!(!control_dir(root).join("last-completed").exists());

        age_dir(&stale);
        sweep::sweep_stale(root);
        assert!(!stale.exists());
    }
}
