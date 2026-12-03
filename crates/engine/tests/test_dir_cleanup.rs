//! Re-execute the consolidated test binary to exercise normal-exit cleanup
//! inside the parent's isolated scratch.

use super::test_isolation::{EXIT_PROBE_ROOT, test_home};
use std::path::{Path, PathBuf};
use std::process::Command;

const PROBE_MARKER: &str = "MAST_TEST_ISOLATION_EXIT_PROBE";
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
    let Some(root) = std::env::var_os(PROBE_MARKER).map(PathBuf::from) else {
        return;
    };
    assert!(
        std::env::var_os(EXIT_PROBE_ROOT).is_none(),
        "probe root override was not consumed"
    );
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
    let sibling = root.join("sibling-sentinel");
    std::fs::write(&sibling, b"keep sibling").unwrap();

    // This fixture lives beside the probe root in the parent's inherited scratch.
    let inherited = tempfile::tempdir().unwrap();
    let inherited_root = inherited.path().canonicalize().unwrap();
    assert_eq!(inherited_root.parent(), root.parent());
    let inherited_sentinel = inherited_root.join("inherited-sentinel");
    std::fs::write(&inherited_sentinel, b"keep inherited fixture").unwrap();
    let inherited_home = test_home().unwrap();

    #[allow(clippy::disallowed_methods)] // test re-executes its own binary
    let status = Command::new(std::env::current_exe().unwrap())
        .args([PROBE_TEST, "--exact", "--nocapture"])
        .env(EXIT_PROBE_ROOT, &root)
        .env(PROBE_MARKER, &root)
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
    assert_eq!(std::fs::read_to_string(&sibling).unwrap(), "keep sibling");
    assert_eq!(
        std::fs::read_to_string(&inherited_sentinel).unwrap(),
        "keep inherited fixture"
    );
    assert!(
        inherited_home.is_dir(),
        "the parent's isolated home was removed"
    );
}
