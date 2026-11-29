//! The git commands the merge queue runs.
//!
//! Every command goes through [`mast_harness::git_command`] and the engine's git
//! gate, with hooks, commit signing and rerere off and inherited `GIT_*`
//! location variables removed, so a land runs no repository hook and never acts
//! on another repository than the one named.

use super::MergeQueueError;
use std::{
    fs::File,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::{Output, Stdio},
};

const AUTHOR_NAME: &str = "Mast MergeQueue";
const AUTHOR_EMAIL: &str = "merge-queue@mast.invalid";
const DURABLE_REF_ARGS: &[&str] = &["-c", "core.fsync=reference", "-c", "core.fsyncMethod=fsync"];

#[cfg(test)]
thread_local! {
    pub(super) static FAIL_PIN_DIRECTORY_SYNC: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

fn git_error(args: &[&str], detail: impl std::fmt::Display) -> MergeQueueError {
    MergeQueueError::Git(format!("git {}: {detail}", args.join(" ")))
}

/// Run git in `dir` and return its output whatever the exit status.
pub(super) fn output(dir: &Path, args: &[&str]) -> Result<Output, MergeQueueError> {
    output_with_stdin(dir, args, Stdio::null())
}

fn output_with_stdin(dir: &Path, args: &[&str], stdin: Stdio) -> Result<Output, MergeQueueError> {
    let mut command = mast_harness::git_command();
    command
        .current_dir(dir)
        .stdin(stdin)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "rerere.enabled=false",
            "-c",
            "core.fsmonitor=false",
        ])
        .args(args);
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_NAMESPACE",
    ] {
        command.env_remove(name);
    }
    command
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", AUTHOR_NAME)
        .env("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL)
        .env("GIT_COMMITTER_NAME", AUTHOR_NAME)
        .env("GIT_COMMITTER_EMAIL", AUTHOR_EMAIL);
    let _permit = crate::git_gate::acquire_blocking("merge_queue:git");
    command.output().map_err(|e| git_error(args, e))
}

fn failure(args: &[&str], out: &Output) -> MergeQueueError {
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let detail = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    git_error(args, format!("{} ({})", detail, out.status))
}

/// Run git in `dir`; a non-zero exit is an error. Returns trimmed stdout.
pub(super) fn run(dir: &Path, args: &[&str]) -> Result<String, MergeQueueError> {
    let out = output(dir, args)?;
    if !out.status.success() {
        return Err(failure(args, &out));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Create a durable pin before SQLite can accept a request. Git inherits the
/// queue's pin lock and does not read stdin in this form of update-ref.
pub(super) fn pin_before_acceptance(
    dir: &Path,
    reference: &str,
    sha: &str,
    pin_lock: &File,
) -> Result<(), MergeQueueError> {
    let absent = "0".repeat(sha.len());
    let mut args = DURABLE_REF_ARGS.to_vec();
    args.extend(["update-ref", "--no-deref", reference, sha, &absent]);
    let locked_file = pin_lock.try_clone().map_err(|e| git_error(&args, e))?;
    let out = output_with_stdin(dir, &args, Stdio::from(locked_file))?;
    if !out.status.success() {
        return Err(failure(&args, &out));
    }
    sync_tested_pin_publication(dir, reference)?;
    if tested_pin_oid(dir, reference)?.as_deref() != Some(sha) {
        return Err(git_error(&args, "the tested pin changed before acceptance"));
    }
    Ok(())
}

pub(super) fn tested_pin_oid(dir: &Path, reference: &str) -> Result<Option<String>, MergeQueueError> {
    let args = ["rev-parse", "--verify", "--quiet", "--end-of-options", reference];
    let out = output(dir, &args)?;
    match out.status.code() {
        Some(0) => Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())),
        Some(1) if out.stderr.is_empty() => Ok(None),
        _ => Err(failure(&args, &out)),
    }
}

/// Discard the intended pin if the ref still points to the tested object.
pub(super) fn discard_tested_pin(dir: &Path, reference: &str, sha: &str) -> Result<(), MergeQueueError> {
    if tested_pin_oid(dir, reference)?.as_deref() == Some(sha) {
        let mut args = DURABLE_REF_ARGS.to_vec();
        args.extend(["update-ref", "--no-deref", "-d", reference, sha]);
        run(dir, &args)?;
    }
    sync_ref_publication(dir, reference, true)
}

/// A surviving intent may be retrying an interrupted publication flush.
pub(super) fn sync_tested_pin_publication(dir: &Path, reference: &str) -> Result<(), MergeQueueError> {
    sync_ref_publication(dir, reference, false)
}

/// Git flushes the ref contents before rename. Flush the directories that
/// publish those contents, including ancestors a new ref may have created.
/// `dir` is the canonical common Git directory.
fn sync_ref_publication(
    dir: &Path,
    reference: &str,
    after_deletion: bool,
) -> Result<(), MergeQueueError> {
    let args = ["config", "--local", "--get", "extensions.refStorage"];
    let config = output(dir, &args)?;
    let storage = match config.status.code() {
        Some(0) => String::from_utf8_lossy(&config.stdout).trim().to_owned(),
        Some(1) if config.stderr.is_empty() => "files".into(),
        _ => return Err(failure(&args, &config)),
    };
    let publication = match storage.as_str() {
        "files" => {
            let mut folder = dir.join(reference);
            folder.pop();
            folder
        }
        "reftable" => dir.join("reftable"),
        _ => return Err(git_error(&args, format!("unsupported ref storage {storage:?}"))),
    };
    for folder in publication
        .ancestors()
        .take_while(|path| path.starts_with(dir))
    {
        // A ref deletion can also remove its now-empty parent directories.
        match File::open(folder) {
            Ok(file) => {
                #[cfg(test)]
                if FAIL_PIN_DIRECTORY_SYNC.get() {
                    return Err(git_error(&args, "injected pin directory sync failure"));
                }
                file.sync_all()
                    .map_err(|e| git_error(&args, format!("sync {}: {e}", folder.display())))?;
            }
            Err(e) if after_deletion && e.kind() == ErrorKind::NotFound && folder != dir => {}
            Err(e) => return Err(git_error(&args, format!("open {}: {e}", folder.display()))),
        }
    }
    Ok(())
}

fn nul_list(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|b| *b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect()
}

/// The repository's common git directory, canonical: every worktree of one
/// repository maps to the same value, so they share one land lane per ref.
pub(super) fn common_dir(repo: &Path) -> Result<PathBuf, MergeQueueError> {
    let text = run(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    std::fs::canonicalize(&text).map_err(|e| MergeQueueError::Git(format!("{text}: {e}")))
}

/// The full commit id `revision` names, or `None` when it names no commit.
pub(super) fn commit_id(dir: &Path, revision: &str) -> Result<Option<String>, MergeQueueError> {
    let spec = format!("{revision}^{{commit}}");
    let out = output(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &spec,
        ],
    )?;
    match out.status.code() {
        Some(0) => Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())),
        Some(1) => Ok(None),
        _ => Err(failure(&["rev-parse", &spec], &out)),
    }
}

/// Whether `ancestor` is reachable from `descendant`.
pub(super) fn is_ancestor(
    dir: &Path,
    ancestor: &str,
    descendant: &str,
) -> Result<bool, MergeQueueError> {
    let args = ["merge-base", "--is-ancestor", ancestor, descendant];
    let out = output(dir, &args)?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(failure(&args, &out)),
    }
}

/// Merge `theirs` into `ours` in the object database only (no worktree, index
/// or ref is touched). Returns the conflicting paths; empty means clean.
pub(super) fn merge_tree_conflicts(
    dir: &Path,
    ours: &str,
    theirs: &str,
) -> Result<Vec<String>, MergeQueueError> {
    let args = [
        "merge-tree",
        "--write-tree",
        "--name-only",
        "--no-messages",
        "-z",
        ours,
        theirs,
    ];
    let out = output(dir, &args)?;
    match out.status.code() {
        Some(0) => Ok(Vec::new()),
        Some(1) => {
            // The first field is the tree id, the rest are conflicted paths.
            let mut paths: Vec<String> = nul_list(&out.stdout).into_iter().skip(1).collect();
            paths.sort();
            paths.dedup();
            Ok(paths)
        }
        _ => Err(failure(&args, &out)),
    }
}

/// Paths left unmerged in a worktree's index.
pub(super) fn unmerged_paths(worktree: &Path) -> Result<Vec<String>, MergeQueueError> {
    let args = ["diff", "--name-only", "--diff-filter=U", "-z"];
    let out = output(worktree, &args)?;
    if !out.status.success() {
        return Err(failure(&args, &out));
    }
    Ok(nul_list(&out.stdout))
}

/// How some worktree is using the branch `full_ref`, if one is: checked out, or
/// held by a paused rebase or a bisect, which `worktree list` shows only as
/// detached. Moving such a ref would leave that worktree's index and files
/// behind it, or be undone by finishing the operation. `dir` is the common git
/// directory.
///
/// A checkout made after this check and before the ref update is not seen: git
/// has no lock that covers both.
pub(super) fn branch_in_use(dir: &Path, full_ref: &str) -> Result<Option<String>, MergeQueueError> {
    let listing = run(dir, &["worktree", "list", "--porcelain"])?;
    let mut worktree = "";
    for line in listing.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            worktree = path;
        } else if line.strip_prefix("branch ") == Some(full_ref) {
            return Ok(Some(format!("checked out at {worktree}")));
        }
    }
    // The main worktree's git directory, then each linked one's.
    let mut git_dirs = vec![dir.to_path_buf()];
    let linked = dir.join("worktrees");
    match std::fs::read_dir(&linked) {
        Ok(entries) => {
            for entry in entries {
                git_dirs.push(entry.map_err(|e| unreadable(&linked, e))?.path());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(unreadable(&linked, error)),
    }
    let short = full_ref.strip_prefix("refs/heads/").unwrap_or(full_ref);
    for git_dir in git_dirs {
        for (file, operation) in [
            ("rebase-merge/head-name", "a rebase"),
            ("rebase-apply/head-name", "a rebase"),
            ("rebase-merge/update-refs", "a rebase"),
            ("BISECT_START", "a bisect"),
        ] {
            let path = git_dir.join(file);
            let text = match std::fs::read_to_string(&path) {
                Ok(text) => text,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(unreadable(&path, error)),
            };
            if text
                .lines()
                .map(str::trim)
                .any(|line| line == full_ref || line == short)
            {
                return Ok(Some(format!(
                    "in use by {operation} ({})",
                    git_dir.display()
                )));
            }
        }
    }
    Ok(None)
}

fn unreadable(path: &Path, error: std::io::Error) -> MergeQueueError {
    MergeQueueError::Git(format!("{}: {error}", path.display()))
}

/// Compare-and-swap `full_ref` from `expected_old` to `new`. `Ok(Err(why))`
/// means git refused and the ref was not changed.
pub(super) fn compare_and_swap(
    dir: &Path,
    full_ref: &str,
    new: &str,
    expected_old: &str,
    log: &str,
) -> Result<Result<(), String>, MergeQueueError> {
    let args = [
        "update-ref",
        "--no-deref",
        "-m",
        log,
        full_ref,
        new,
        expected_old,
    ];
    let out = output(dir, &args)?;
    if out.status.success() {
        Ok(Ok(()))
    } else {
        Ok(Err(failure(&args, &out).to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nul_lists_drop_empty_fields() {
        assert_eq!(nul_list(b"abc\0x y\0\0"), vec!["abc", "x y"]);
    }

    #[test]
    fn pin_creation_preserves_a_ref_published_after_the_missing_read() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        run(repo, &["init", "-q"]).unwrap();
        run(repo, &["commit", "--allow-empty", "-qm", "writer"]).unwrap();
        let writer = run(repo, &["rev-parse", "HEAD"]).unwrap();
        run(repo, &["commit", "--allow-empty", "-qm", "tested"]).unwrap();
        let tested = run(repo, &["rev-parse", "HEAD"]).unwrap();
        let dir = common_dir(repo).unwrap();
        let lock = File::create(repo.join("queue-pin-lock")).unwrap();
        lock.lock().unwrap();
        let reference = "refs/mast/merge-queue/tested";

        // Interleave the external Git writer at the missing-read/write boundary.
        assert_eq!(tested_pin_oid(&dir, reference).unwrap(), None);
        run(&dir, &["update-ref", reference, &writer]).unwrap();
        assert!(pin_before_acceptance(&dir, reference, &tested, &lock).is_err());
        assert_eq!(tested_pin_oid(&dir, reference).unwrap(), Some(writer));

        run(&dir, &["update-ref", "-d", reference]).unwrap();
        pin_before_acceptance(&dir, reference, &tested, &lock).unwrap();
        assert_eq!(tested_pin_oid(&dir, reference).unwrap(), Some(tested));
    }
}
