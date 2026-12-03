//! The land step's call into the ledger: read what a landed commit changed
//! from git, then apply it with [`LivingDocStore::on_landed`].

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{Arc, Mutex, RwLock, mpsc};

use super::{DocStatusChange, KnownSymbols, LivingDocStore, REPO_PREFIX, RepoTree};
use crate::merge_queue::{LandHook, LandMarker, LandedRecord, MergeQueue};

fn git(dir: &Path, args: &[&str]) -> Result<Output, String> {
    let mut command = mast_harness::git_command();
    command
        .current_dir(dir)
        .args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false"])
        .args(args);
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE"] {
        command.env_remove(name);
    }
    command.env("LC_ALL", "C").env("GIT_TERMINAL_PROMPT", "0");
    let _permit = crate::git_gate::acquire_blocking("living_docs:git");
    command
        .output()
        .map_err(|error| format!("git {}: {error}", args.join(" ")))
}

fn git_ok(dir: &Path, args: &[&str]) -> Result<Output, String> {
    let out = git(dir, args)?;
    if out.status.success() {
        Ok(out)
    } else {
        Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn nul_list(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|b| *b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect()
}

/// The blob id of `path` at `rev`; `None` when the file does not exist there.
/// Any other failure is an error, never a missing file.
fn blob_at(dir: &Path, rev: &str, path: &str) -> Result<Option<String>, String> {
    let spec = format!("{rev}:{path}");
    let out = git(dir, &["rev-parse", "--verify", "--quiet", &spec])?;
    if out.status.success() {
        return Ok(Some(
            String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        ));
    }
    if out.status.code() == Some(1) && out.stderr.is_empty() {
        return Ok(None);
    }
    Err(format!(
        "git rev-parse {spec}: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    ))
}

/// Apply the commit `landed` (first parent = what it landed on) to
/// `project`'s rows. `git_dir` is any directory git can run in: the
/// repository's common git directory or a worktree.
pub fn apply_landed_commit(
    store: &LivingDocStore,
    project: &str,
    git_dir: &Path,
    landed: &str,
) -> Result<Vec<DocStatusChange>, String> {
    let parent_rev = format!("{landed}^1");
    let has_parent = git(git_dir, &["rev-parse", "--verify", "--quiet", &parent_rev])?
        .status
        .success();
    let changed = if has_parent {
        let out = git_ok(
            git_dir,
            &["diff", "--no-renames", "--name-only", "-z", &parent_rev, landed],
        )?;
        nul_list(&out.stdout)
    } else {
        let out = git_ok(git_dir, &["ls-tree", "-r", "--name-only", "-z", landed])?;
        nul_list(&out.stdout)
    };
    store.on_landed(
        project,
        landed,
        &changed,
        |path| {
            if has_parent {
                blob_at(git_dir, &parent_rev, path)
            } else {
                Ok(None)
            }
        },
        |path| blob_at(git_dir, landed, path),
    )
}

static KNOWN_SYMBOLS: RwLock<KnownSymbols> = RwLock::new(KnownSymbols {
    tool_names: BTreeSet::new(),
    cli_subcommands: BTreeSet::new(),
});

/// Set the names the drift check treats as real. The engine does not know the
/// MCP tool catalog or the `mast` command line, so the application supplies
/// them at startup. Until it does, both checks stay off (see [`KnownSymbols`]).
pub fn set_known_symbols(known: KnownSymbols) {
    *KNOWN_SYMBOLS.write().unwrap_or_else(|e| e.into_inner()) = known;
}

pub fn known_symbols() -> KnownSymbols {
    KNOWN_SYMBOLS.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The repository as it is at one commit, read through git: a land's
/// `repo` is a git directory with no checked-out files.
struct GitRepoTree<'a> {
    dir: &'a Path,
    rev: &'a str,
    files: BTreeSet<String>,
    dirs: BTreeSet<String>,
    modules: BTreeSet<String>,
}

impl<'a> GitRepoTree<'a> {
    fn at(dir: &'a Path, rev: &'a str) -> Result<Self, String> {
        let out = git_ok(dir, &["ls-tree", "-r", "--name-only", "-z", rev])?;
        let files: BTreeSet<String> = nul_list(&out.stdout).into_iter().collect();
        let mut dirs = BTreeSet::new();
        let mut modules = BTreeSet::new();
        for file in &files {
            let parts: Vec<&str> = file.split('/').collect();
            for end in 1..parts.len() {
                dirs.insert(parts[..end].join("/"));
            }
            // `crates/<name>/src/...` and `apps/<name>/src/...`: each directory
            // and each `.rs` file stem below `src` is a module name.
            if parts.len() > 3 && matches!(parts[0], "crates" | "apps") && parts[2] == "src" {
                for part in &parts[3..parts.len() - 1] {
                    modules.insert((*part).to_owned());
                }
                if let Some(stem) = parts[parts.len() - 1].strip_suffix(".rs") {
                    modules.insert(stem.to_owned());
                }
            }
        }
        Ok(Self { dir, rev, files, dirs, modules })
    }

    fn read(&self, path: &str) -> Option<Vec<u8>> {
        let spec = format!("{}:{path}", self.rev);
        git_ok(self.dir, &["cat-file", "blob", &spec]).ok().map(|out| out.stdout)
    }
}

impl RepoTree for GitRepoTree<'_> {
    fn is_dir(&self, path: &str) -> bool {
        self.dirs.contains(path)
    }

    fn line_count(&self, path: &str) -> Option<usize> {
        if !self.files.contains(path) {
            return None;
        }
        // A file that exists but cannot be read must not look missing or short.
        let Some(bytes) = self.read(path) else {
            return Some(usize::MAX);
        };
        let newlines = bytes.iter().filter(|byte| **byte == b'\n').count();
        Some(newlines + usize::from(bytes.last().is_some_and(|last| *last != b'\n')))
    }

    fn is_module(&self, name: &str) -> bool {
        self.modules.contains(name)
    }
}

/// Run the structural check over the project's repo documents as they are at
/// `landed`. Documents that are not repo files (artifacts) are not read.
pub fn check_drift_at_commit(
    store: &LivingDocStore,
    project: &str,
    git_dir: &Path,
    landed: &str,
    known: &KnownSymbols,
) -> Result<Vec<DocStatusChange>, String> {
    let tree = GitRepoTree::at(git_dir, landed)?;
    store.check_drift(project, landed, known, &tree, |doc_id| {
        let path = doc_id.strip_prefix(REPO_PREFIX)?;
        tree.files
            .contains(path)
            .then(|| tree.read(path))
            .flatten()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    })
}

/// Apply a landed commit, then check structural drift against it. Only the
/// apply step can fail the call: a drift failure is logged, since the rows
/// are already current and the next land runs the check again.
pub fn process_landed(
    store: &LivingDocStore,
    project: &str,
    git_dir: &Path,
    landed: &str,
    known: &KnownSymbols,
) -> Result<Vec<DocStatusChange>, String> {
    let mut changes = apply_landed_commit(store, project, git_dir, landed)?;
    match check_drift_at_commit(store, project, git_dir, landed, known) {
        Ok(drift) => changes.extend(drift),
        Err(error) => tracing::warn!(
            project,
            commit = landed,
            %error,
            "the drift check did not run for a landed commit"
        ),
    }
    Ok(changes)
}

struct LandJob {
    request_id: String,
    project: String,
    repo: PathBuf,
    landed: String,
}

/// One land on the background worker: apply its row changes (git and the
/// store), then drop its pending marker, then run the structural drift check.
///
/// The in-memory marker clears whether or not the apply worked, so a land
/// whose apply fails (for example a failed blob lookup) cannot block the
/// project forever; that land's debt is then not recorded (known loss). The
/// durable marker clears only after a successful apply, so a restart tries
/// the failed land again. A drift-check failure only logs: the rows are
/// current and the next land runs the check again.
fn run_job(store: &LivingDocStore, clear_durable: &(dyn Fn(&str) + Send + Sync), job: &LandJob) {
    match apply_landed_commit(store, &job.project, &job.repo, &job.landed) {
        Ok(_) => {
            clear_durable(&job.request_id);
            store.clear_apply_pending(&job.project, &job.landed);
        }
        Err(error) => {
            store.clear_apply_pending(&job.project, &job.landed);
            tracing::warn!(
                project = %job.project,
                commit = %job.landed,
                %error,
                "living documents were not updated for a landed commit"
            );
        }
    }
    let known = known_symbols();
    if let Err(error) = check_drift_at_commit(store, &job.project, &job.repo, &job.landed, &known) {
        tracing::warn!(
            project = %job.project,
            commit = %job.landed,
            %error,
            "the drift check did not run for a landed commit"
        );
    }
}

struct DocMarker(Arc<LivingDocStore>);

impl LandMarker for DocMarker {
    fn mark(&self, landing: &LandedRecord) {
        self.0.mark_apply_pending(&landing.project_id, &landing.landed_sha);
    }
    fn unmark(&self, landing: &LandedRecord) {
        self.0.clear_apply_pending(&landing.project_id, &landing.landed_sha);
    }
}

/// Wire `queue` to keep `store` current, and return the land hook.
///
/// - `mark_landed` marks the land pending in `store` (in memory, no git) and
///   saves a durable marker in the same transaction as the land. While any
///   marker is pending for a project, the doc debt gate refuses.
/// - The hook, on the delivery thread, only hands the land to one background
///   worker (`living-docs-land`): no git, no store write runs there. The
///   worker applies the land's row changes, then clears the marker, then runs
///   the drift check, in land order.
/// - Lands whose marker survived a restart are queued again here, and gated
///   until applied.
///
/// The in-memory marker is not durable: it is rebuilt from the durable one
/// when this runs. A failure is logged, never raised: the land has happened.
pub fn merge_queue_hook(queue: &MergeQueue, store: Arc<LivingDocStore>) -> LandHook {
    let worker = Arc::new(LandQueue::start(store.clone(), queue.doc_apply_clearer()));
    queue.set_land_marker(Arc::new(DocMarker(store.clone())));
    match queue.pending_doc_applies() {
        Ok(pending) => {
            for landing in pending {
                store.mark_apply_pending(&landing.project_id, &landing.landed_sha);
                worker.enqueue(&landing.request_id, &landing.project_id, Path::new(&landing.repo), &landing.landed_sha);
            }
        }
        Err(error) => tracing::warn!(%error, "pending living-document applies could not be read"),
    }
    Arc::new(move |request, landed| {
        worker.enqueue(&landed.request_id, &landed.project_id, Path::new(&request.repo), &landed.landed_sha);
    })
}

/// Lands waiting for the background worker, which ends when this is dropped.
struct LandQueue {
    store: Arc<LivingDocStore>,
    sender: Mutex<mpsc::Sender<LandJob>>,
}

impl LandQueue {
    fn start(store: Arc<LivingDocStore>, clear_durable: Arc<dyn Fn(&str) + Send + Sync>) -> Self {
        let (sender, receiver) = mpsc::channel::<LandJob>();
        let worker_store = store.clone();
        let worker = std::thread::Builder::new()
            .name("living-docs-land".into())
            .spawn(move || {
                for job in receiver {
                    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run_job(&worker_store, clear_durable.as_ref(), &job)
                    }));
                    if run.is_err() {
                        worker_store.clear_apply_pending(&job.project, &job.landed);
                        tracing::error!(project = %job.project, commit = %job.landed, "living documents land job panicked");
                    }
                }
            });
        if let Err(error) = worker {
            tracing::error!(%error, "living documents land worker did not start; lands will not be recorded");
        }
        Self { store, sender: Mutex::new(sender) }
    }

    fn enqueue(&self, request_id: &str, project: &str, repo: &Path, landed: &str) {
        let job = LandJob {
            request_id: request_id.to_owned(),
            project: project.to_owned(),
            repo: repo.to_owned(),
            landed: landed.to_owned(),
        };
        if self.sender.lock().unwrap_or_else(|e| e.into_inner()).send(job).is_err() {
            self.store.clear_apply_pending(project, landed);
            tracing::warn!(project, commit = landed, "living documents were not updated for a landed commit");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::living_docs::{
        DocDriftStatus, DriftKind, FsRepoTree, KnownSymbols, default_seed_rules, seed_rows,
    };

    fn run(dir: &Path, args: &[&str]) -> String {
        let out = git_ok(dir, args).unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn commit(repo: &Path, files: &[(&str, &str)], message: &str) -> String {
        for (path, text) in files {
            let full = repo.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, text).unwrap();
        }
        run(repo, &["add", "-A"]);
        run(
            repo,
            &[
                "-c", "user.name=t", "-c", "user.email=t@example.invalid",
                "-c", "commit.gpgsign=false", "commit", "-q", "-m", message,
            ],
        );
        run(repo, &["rev-parse", "HEAD"])
    }

    /// A repository with `docs/mcp.md` and one MCP tool file, ledger seeded.
    fn fixture() -> (tempfile::TempDir, tempfile::TempDir, LivingDocStore) {
        let repo = tempfile::tempdir().unwrap();
        run(repo.path(), &["init", "-q"]);
        let first = commit(
            repo.path(),
            &[
                ("docs/mcp.md", "# MCP\n"),
                ("crates/mcp/src/tools/echo.rs", "// echo\n"),
            ],
            "start",
        );
        let data = tempfile::tempdir().unwrap();
        let store = LivingDocStore::open(data.path()).unwrap();
        store
            .update("p", |ledger| {
                seed_rows(&mut ledger.rows, default_seed_rules(), "item", |path| {
                    blob_at(repo.path(), &first, path).ok().flatten()
                });
            })
            .unwrap();
        (repo, data, store)
    }

    fn status(store: &LivingDocStore, doc: &str) -> DocDriftStatus {
        store
            .ledger("p")
            .rows
            .into_iter()
            .find(|row| row.doc_id == doc)
            .unwrap()
            .drift_status
    }

    #[test]
    fn landing_mcp_tool_code_without_its_doc_owes_the_doc() {
        let (repo, _data, store) = fixture();
        assert_eq!(status(&store, "repo:docs/mcp.md"), DocDriftStatus::Fresh);
        let landed = commit(repo.path(), &[("crates/mcp/src/tools/echo.rs", "// echo 2\n")], "tool");
        let changes = apply_landed_commit(&store, "p", repo.path(), &landed).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(status(&store, "repo:docs/mcp.md"), DocDriftStatus::OwedUpdate);
        let row = &store.ledger("p").rows;
        let row = row.iter().find(|r| r.doc_id == "repo:docs/mcp.md").unwrap();
        assert_eq!(row.owed_since_commit.as_deref(), Some(landed.as_str()));
    }

    #[test]
    fn the_same_land_twice_changes_nothing_the_second_time() {
        let (repo, _data, store) = fixture();
        let landed = commit(repo.path(), &[("crates/mcp/src/tools/echo.rs", "// echo 2\n")], "tool");
        apply_landed_commit(&store, "p", repo.path(), &landed).unwrap();
        let once = store.ledger("p");
        assert!(apply_landed_commit(&store, "p", repo.path(), &landed).unwrap().is_empty());
        assert_eq!(store.ledger("p"), once);
    }

    #[test]
    fn a_failed_ledger_write_is_applied_once_when_the_land_is_replayed() {
        let (repo, data, store) = fixture();
        let landed = commit(repo.path(), &[("crates/mcp/src/tools/echo.rs", "// echo 2\n")], "tool");
        let before = store.ledger("p");
        // The directory is replaced by a file, so the write fails.
        let ledger_dir = data.path().to_path_buf();
        let moved = ledger_dir.with_extension("moved");
        std::fs::rename(&ledger_dir, &moved).unwrap();
        std::fs::write(&ledger_dir, "not a directory").unwrap();
        assert!(apply_landed_commit(&store, "p", repo.path(), &landed).is_err());
        assert_eq!(store.ledger("p"), before, "memory is unchanged when the write fails");
        std::fs::remove_file(&ledger_dir).unwrap();
        std::fs::rename(&moved, &ledger_dir).unwrap();
        assert_eq!(apply_landed_commit(&store, "p", repo.path(), &landed).unwrap().len(), 1);
        assert!(apply_landed_commit(&store, "p", repo.path(), &landed).unwrap().is_empty());
        assert_eq!(status(&store, "repo:docs/mcp.md"), DocDriftStatus::OwedUpdate);
    }

    #[test]
    fn a_land_that_cannot_be_read_leaves_the_rows_alone() {
        let (repo, _data, store) = fixture();
        let before = store.ledger("p");
        assert!(apply_landed_commit(&store, "p", repo.path(), "0123456789012345678901234567890123456789").is_err());
        assert_eq!(store.ledger("p"), before);
    }

    #[test]
    fn a_renamed_or_deleted_watched_file_still_owes_the_doc() {
        let (repo, _data, store) = fixture();
        run(repo.path(), &["mv", "crates/mcp/src/tools/echo.rs", "crates/mcp/src/tools/echo2.rs"]);
        let landed = commit(repo.path(), &[], "rename");
        apply_landed_commit(&store, "p", repo.path(), &landed).unwrap();
        assert_eq!(status(&store, "repo:docs/mcp.md"), DocDriftStatus::OwedUpdate);
    }

    #[test]
    fn landing_the_code_with_its_doc_keeps_the_doc_fresh() {
        let (repo, _data, store) = fixture();
        let landed = commit(
            repo.path(),
            &[
                ("crates/mcp/src/tools/echo.rs", "// echo 2\n"),
                ("docs/mcp.md", "# MCP\nechoes\n"),
            ],
            "tool and doc",
        );
        apply_landed_commit(&store, "p", repo.path(), &landed).unwrap();
        assert_eq!(status(&store, "repo:docs/mcp.md"), DocDriftStatus::Fresh);
    }

    #[test]
    fn a_later_doc_update_clears_the_debt() {
        let (repo, _data, store) = fixture();
        let code = commit(repo.path(), &[("crates/mcp/src/tools/echo.rs", "// 2\n")], "tool");
        apply_landed_commit(&store, "p", repo.path(), &code).unwrap();
        let doc = commit(repo.path(), &[("docs/mcp.md", "# MCP\nnow\n")], "doc");
        apply_landed_commit(&store, "p", repo.path(), &doc).unwrap();
        assert_eq!(status(&store, "repo:docs/mcp.md"), DocDriftStatus::Fresh);
    }

    #[test]
    fn renaming_a_documented_cli_subcommand_is_tier_a_drift() {
        let (repo, _data, store) = fixture();
        let doc = "# CLI\n\nRun `mast daemon install` to set up.\n";
        let landed = commit(repo.path(), &[("docs/mcp.md", doc)], "doc");
        apply_landed_commit(&store, "p", repo.path(), &landed).unwrap();
        let known = |subs: &[&str]| KnownSymbols {
            tool_names: ["echo".to_owned()].into(),
            cli_subcommands: subs.iter().map(|s| (*s).to_owned()).collect(),
        };
        let tree = FsRepoTree::new(repo.path());
        let read = |id: &str| std::fs::read_to_string(repo.path().join(id.strip_prefix("repo:")?)).ok();
        // Before the rename the documented command exists.
        store
            .check_drift("p", &landed, &known(&["daemon", "daemon install", "daemon uninstall"]), &tree, read)
            .unwrap();
        assert_eq!(status(&store, "repo:docs/mcp.md"), DocDriftStatus::Fresh);
        // The subcommand is renamed in code; the doc still says the old name.
        let changes = store
            .check_drift("p", &landed, &known(&["daemon", "daemon setup", "daemon uninstall"]), &tree, read)
            .unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(status(&store, "repo:docs/mcp.md"), DocDriftStatus::DriftDetected);
        let findings = &store.ledger("p").findings["repo:docs/mcp.md"];
        assert!(findings.iter().any(|f| f.kind == DriftKind::UnknownCliSubcommand
            && f.symbol == "mast daemon install"));
    }

    fn known_for(tools: &[&str], subs: &[&str]) -> KnownSymbols {
        KnownSymbols {
            tool_names: tools.iter().map(|s| (*s).to_owned()).collect(),
            cli_subcommands: subs.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    fn drifted_ids(store: &LivingDocStore) -> Vec<DriftKind> {
        store.ledger("p").findings.get("repo:docs/mcp.md").into_iter().flatten().map(|f| f.kind).collect()
    }

    #[test]
    fn a_land_that_leaves_a_doc_naming_a_missing_tool_or_subcommand_is_drift_until_fixed() {
        let (repo, _data, store) = fixture();
        let known = known_for(&["whoami"], &["daemon", "daemon install"]);
        let bad = commit(
            repo.path(),
            &[("docs/mcp.md", "# MCP\n\nCall `mcp__mast-agent__no_such_tool`, then `mast nonesuch`.\n")],
            "doc names things that do not exist",
        );
        process_landed(&store, "p", repo.path(), &bad, &known).unwrap();
        assert_eq!(status(&store, "repo:docs/mcp.md"), DocDriftStatus::DriftDetected);
        let kinds = drifted_ids(&store);
        assert!(kinds.contains(&DriftKind::UnknownTool), "{kinds:?}");
        assert!(kinds.contains(&DriftKind::UnknownCliSubcommand), "{kinds:?}");

        let fixed = commit(
            repo.path(),
            &[("docs/mcp.md", "# MCP\n\nCall `mcp__mast-agent__whoami`, then `mast daemon install`.\n")],
            "fix the doc",
        );
        process_landed(&store, "p", repo.path(), &fixed, &known).unwrap();
        assert_eq!(status(&store, "repo:docs/mcp.md"), DocDriftStatus::Fresh);
        assert!(drifted_ids(&store).is_empty());
    }

    #[test]
    fn fixing_a_drifted_doc_that_is_still_owed_returns_to_owed() {
        let (repo, _data, store) = fixture();
        let with_tool = known_for(&["whoami"], &["daemon"]);
        let without_tool = known_for(&["other"], &["daemon"]);
        let doc = commit(repo.path(), &[("docs/mcp.md", "# MCP\n\n`mcp__mast-agent__whoami`\n")], "doc");
        process_landed(&store, "p", repo.path(), &doc, &with_tool).unwrap();
        assert_eq!(status(&store, "repo:docs/mcp.md"), DocDriftStatus::Fresh);
        // Watched code lands without the doc (owed), and in the same land the
        // tool the doc names stops existing (drifted).
        let code = commit(repo.path(), &[("crates/mcp/src/tools/echo.rs", "// 2\n")], "code");
        process_landed(&store, "p", repo.path(), &code, &without_tool).unwrap();
        assert_eq!(status(&store, "repo:docs/mcp.md"), DocDriftStatus::DriftDetected);
        let row = store.ledger("p").rows.into_iter().find(|r| r.doc_id == "repo:docs/mcp.md").unwrap();
        assert_eq!(row.owed_since_commit.as_deref(), Some(code.as_str()));
        // The tool is back and the doc is untouched: the drift clears, the debt stays.
        let again = commit(repo.path(), &[("crates/mcp/src/tools/echo.rs", "// 3\n")], "code again");
        process_landed(&store, "p", repo.path(), &again, &with_tool).unwrap();
        assert_eq!(status(&store, "repo:docs/mcp.md"), DocDriftStatus::OwedUpdate);
    }

    #[test]
    fn file_references_are_checked_against_the_landed_tree() {
        let (repo, _data, store) = fixture();
        let landed = commit(
            repo.path(),
            &[("docs/mcp.md", "# MCP\n\nSee `crates/mcp/src/tools/echo.rs` and `crates/mcp/src/tools/absent.rs`.\n")],
            "refs",
        );
        process_landed(&store, "p", repo.path(), &landed, &KnownSymbols::default()).unwrap();
        let findings = &store.ledger("p").findings["repo:docs/mcp.md"];
        assert!(findings.iter().any(|f| f.kind == DriftKind::MissingFile && f.symbol.contains("absent.rs")));
        assert!(!findings.iter().any(|f| f.symbol.contains("echo.rs")));
    }

    #[test]
    fn a_drift_failure_leaves_the_applied_land_in_place() {
        let (repo, _data, store) = fixture();
        let landed = commit(repo.path(), &[("crates/mcp/src/tools/echo.rs", "// 2\n")], "tool");
        assert!(check_drift_at_commit(&store, "p", repo.path(), "not-a-rev", &KnownSymbols::default()).is_err());
        let changes = process_landed(&store, "p", repo.path(), &landed, &KnownSymbols::default()).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(status(&store, "repo:docs/mcp.md"), DocDriftStatus::OwedUpdate);
    }

    #[test]
    fn the_queue_applies_the_land_and_checks_drift_on_its_own_thread_in_order() {
        let (repo, _data, store) = fixture();
        let store = Arc::new(store);
        struct ResetSymbols;
        impl Drop for ResetSymbols {
            fn drop(&mut self) {
                set_known_symbols(KnownSymbols::default());
            }
        }
        let _reset = ResetSymbols;
        set_known_symbols(known_for(&["whoami"], &["daemon"]));
        let bad = commit(repo.path(), &[("docs/mcp.md", "# MCP\n\n`mcp__mast-agent__queue_missing`\n")], "bad doc");
        let fixed = commit(repo.path(), &[("docs/mcp.md", "# MCP\n\n`mcp__mast-agent__whoami`\n")], "fixed doc");
        let queue = LandQueue::start(store.clone(), Arc::new(|_: &str| {}));
        store.mark_apply_pending("p", &bad);
        store.mark_apply_pending("p", &fixed);
        queue.enqueue("r1", "p", repo.path(), &bad);
        queue.enqueue("r2", "p", repo.path(), &fixed);
        // Order matters: the drift from the first land must not outlive the second.
        let fixed_blob = blob_at(repo.path(), &fixed, "docs/mcp.md").unwrap().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let ledger = store.ledger("p");
            let row = ledger.rows.iter().find(|r| r.doc_id == "repo:docs/mcp.md").unwrap();
            if row.current_hash == fixed_blob
                && row.drift_status == DocDriftStatus::Fresh
                && ledger.findings.is_empty()
                && store.apply_pending("p").is_empty()
            {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "the worker did not finish both lands");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}
