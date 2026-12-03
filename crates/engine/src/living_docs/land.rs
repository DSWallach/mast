//! The land step's call into the ledger: read what a landed commit changed
//! from git, then apply it with [`LivingDocStore::on_landed`].

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::time::{Duration, Instant};

use super::{DocStatusChange, KnownSymbols, LivingDocStore, REPO_PREFIX, RepoTree};
use crate::merge_queue::{LandHook, LandMarker, LandedRecord, MergeQueue};

pub(crate) fn git(dir: &Path, args: &[&str]) -> Result<Output, String> {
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

#[derive(Clone)]
struct LandJob {
    request_id: String,
    project: String,
    repo: PathBuf,
    landed: String,
}

/// Applies one land's row changes (git and the store). Swappable in tests.
type ApplyFn = Arc<dyn Fn(&LivingDocStore, &str, &Path, &str) -> Result<(), String> + Send + Sync>;
/// Clears one land's durable marker; `false` when it failed.
type ClearFn = Arc<dyn Fn(&str) -> bool + Send + Sync>;

fn real_apply() -> ApplyFn {
    Arc::new(|store, project, repo, landed| apply_landed_commit(store, project, repo, landed).map(|_| ()))
}

/// Retry delays: `first`, doubling up to `max`.
#[derive(Clone, Copy)]
struct Backoff {
    first: Duration,
    max: Duration,
}

impl Backoff {
    const PRODUCTION: Backoff = Backoff { first: Duration::from_secs(2), max: Duration::from_secs(300) };

    fn after(&self, tries: u32) -> Duration {
        let factor = 1u32.checked_shl(tries.saturating_sub(1).min(16)).unwrap_or(u32::MAX);
        self.first.saturating_mul(factor).min(self.max)
    }
}

/// How often a lane waiting on a retry looks for a release (an exempt).
const RELEASE_POLL: Duration = Duration::from_millis(200);

/// One land at the head of (or held in) its project's lane.
struct Held {
    job: LandJob,
    /// The rows are applied (or the land was released); only the clear is left.
    applied: bool,
    tries: u32,
    next_at: Instant,
}

/// The lands of every project, each lane in landing order. A lane only ever
/// works on its head: a later land of the same project is held until the
/// head is applied (or released) and its durable marker cleared, so lands are
/// applied in the order they landed, even across a failure and a restart.
#[derive(Default)]
struct Lanes {
    lanes: BTreeMap<String, VecDeque<Held>>,
    /// Request ids queued in this process: the startup replay and a late hook
    /// delivery of the same land do not apply it twice.
    seen: HashSet<String>,
}

impl Lanes {
    fn push(&mut self, job: LandJob) {
        if self.seen.insert(job.request_id.clone()) {
            self.lanes.entry(job.project.clone()).or_default().push_back(Held {
                job,
                applied: false,
                tries: 0,
                next_at: Instant::now(),
            });
        }
    }

    /// How long the worker may wait for a new land before it must work again.
    fn wait(&self) -> Option<Duration> {
        let now = Instant::now();
        self.lanes
            .values()
            .filter_map(VecDeque::front)
            .map(|head| {
                let due = head.next_at.saturating_duration_since(now);
                if head.tries > 0 { due.min(RELEASE_POLL) } else { due }
            })
            .min()
    }

    fn run(&mut self, store: &LivingDocStore, apply: &ApplyFn, clear: &ClearFn, backoff: Backoff) {
        for lane in self.lanes.values_mut() {
            while let Some(head) = lane.front_mut() {
                if !step(store, apply, clear, backoff, head) {
                    break;
                }
                lane.pop_front();
            }
        }
        self.lanes.retain(|_, lane| !lane.is_empty());
    }
}

/// Work on a lane's head; `true` when it is done and the lane moves on.
///
/// - A head a Manager or admin released (`living_doc_register` op exempt
///   naming its commit) is dropped without applying.
/// - A failed apply keeps both markers (fail closed: the gate names the
///   commit), holds the lands behind it and is retried with backoff.
/// - After the apply, the durable marker is cleared; a failed clear is
///   retried, never skipped, and the in-memory marker stays until it works.
/// - The structural drift check runs once after a successful apply; its
///   failure only logs.
fn step(store: &LivingDocStore, apply: &ApplyFn, clear: &ClearFn, backoff: Backoff, head: &mut Held) -> bool {
    let job = head.job.clone();
    if !head.applied && store.take_release(&job.project, &job.landed) {
        tracing::warn!(project = %job.project, commit = %job.landed, "a failed doc-debt apply was released by an exemption; not applied");
        store.clear_apply_failed(&job.project, &job.landed);
        head.applied = true;
        head.tries = 0;
        head.next_at = Instant::now();
    }
    if Instant::now() < head.next_at {
        return false;
    }
    if !head.applied {
        let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| apply(store, &job.project, &job.repo, &job.landed)));
        let error = match run {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error),
            Err(_) => Some("the apply panicked".to_owned()),
        };
        if let Some(error) = error {
            head.tries += 1;
            head.next_at = Instant::now() + backoff.after(head.tries);
            store.mark_apply_failed(&job.project, &job.landed, &error);
            tracing::warn!(
                project = %job.project,
                commit = %job.landed,
                tries = head.tries,
                %error,
                "living documents were not updated for a landed commit; holding later lands and retrying"
            );
            return false;
        }
        store.clear_apply_failed(&job.project, &job.landed);
        head.applied = true;
        head.tries = 0;
        let known = known_symbols();
        if let Err(error) = check_drift_at_commit(store, &job.project, &job.repo, &job.landed, &known) {
            tracing::warn!(project = %job.project, commit = %job.landed, %error, "the drift check did not run for a landed commit");
        }
    }
    if !clear(&job.request_id) {
        head.tries += 1;
        head.next_at = Instant::now() + backoff.after(head.tries);
        return false;
    }
    store.clear_apply_pending(&job.project, &job.landed);
    true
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

/// Wire `queue` to keep `store` current, and return the land hook. Install
/// the returned hook (`MergeQueue::set_land_hook`) before the queue runs.
///
/// - `mark_landed` marks the land pending in `store` (in memory, no git)
///   before it saves the land, and saves a durable marker in the same
///   transaction as the land. While any marker is pending for a project, the
///   doc debt gate refuses.
/// - The hook, on the delivery thread, only hands the land to one background
///   worker (`living-docs-land`): no git and no store write run there.
/// - The worker keeps one lane per project in landing order: it applies the
///   head, runs the drift check, clears the durable then the in-memory marker
///   and moves on. A failed apply fails closed: see [`step`].
/// - Lands whose durable marker survived a restart are queued here, in landing
///   order, before any newer land, and gated until applied.
pub fn merge_queue_hook(queue: &MergeQueue, store: Arc<LivingDocStore>) -> LandHook {
    hook_with(queue, store, real_apply(), Backoff::PRODUCTION)
}

fn hook_with(queue: &MergeQueue, store: Arc<LivingDocStore>, apply: ApplyFn, backoff: Backoff) -> LandHook {
    queue.set_land_marker(Arc::new(DocMarker(store.clone())));
    let replay = match queue.pending_doc_applies() {
        Ok(pending) => pending,
        Err(error) => {
            tracing::warn!(%error, "pending living-document applies could not be read");
            Vec::new()
        }
    };
    let replay: Vec<LandJob> = replay
        .into_iter()
        .map(|landing| {
            store.mark_apply_pending(&landing.project_id, &landing.landed_sha);
            LandJob {
                request_id: landing.request_id,
                project: landing.project_id,
                repo: PathBuf::from(landing.repo),
                landed: landing.landed_sha,
            }
        })
        .collect();
    let worker = Arc::new(LandQueue::start(store, apply, queue.doc_apply_clearer(), backoff, replay));
    Arc::new(move |request, landed| {
        worker.enqueue(LandJob {
            request_id: landed.request_id.clone(),
            project: landed.project_id.clone(),
            repo: PathBuf::from(&request.repo),
            landed: landed.landed_sha.clone(),
        });
    })
}

/// Lands waiting for the background worker, which ends when this is dropped
/// (lands still held stay durable and are replayed on the next start).
struct LandQueue {
    sender: Mutex<mpsc::Sender<LandJob>>,
}

impl LandQueue {
    fn start(store: Arc<LivingDocStore>, apply: ApplyFn, clear: ClearFn, backoff: Backoff, replay: Vec<LandJob>) -> Self {
        let (sender, receiver) = mpsc::channel::<LandJob>();
        let worker_store = store.clone();
        let mut lanes = Lanes::default();
        for job in replay {
            lanes.push(job);
        }
        let worker = std::thread::Builder::new().name("living-docs-land".into()).spawn(move || {
            loop {
                lanes.run(&worker_store, &apply, &clear, backoff);
                let next = match lanes.wait() {
                    None => receiver.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
                    Some(wait) => receiver.recv_timeout(wait),
                };
                match next {
                    Ok(job) => {
                        lanes.push(job);
                        while let Ok(job) = receiver.try_recv() {
                            lanes.push(job);
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });
        if let Err(error) = worker {
            tracing::error!(%error, "living documents land worker did not start; lands stay pending (gated) until a restart");
        }
        Self { sender: Mutex::new(sender) }
    }

    fn enqueue(&self, job: LandJob) {
        let (project, landed) = (job.project.clone(), job.landed.clone());
        if self.sender.lock().unwrap_or_else(|e| e.into_inner()).send(job).is_err() {
            // The worker is gone: the land stays pending (gated) and durable,
            // and the next start replays it.
            tracing::warn!(project, commit = landed, "living documents land worker is gone; the land stays pending until a restart");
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
        let queue = LandQueue::start(store.clone(), real_apply(), Arc::new(|_: &str| true), Backoff::PRODUCTION, Vec::new());
        store.mark_apply_pending("p", &bad);
        store.mark_apply_pending("p", &fixed);
        queue.enqueue(job("r1", repo.path(), &bad));
        queue.enqueue(job("r2", repo.path(), &fixed));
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

    fn job(id: &str, repo: &Path, landed: &str) -> LandJob {
        LandJob { request_id: id.into(), project: "p".into(), repo: repo.to_owned(), landed: landed.into() }
    }

    const FAST: Backoff = Backoff { first: Duration::from_millis(20), max: Duration::from_millis(80) };

    fn wait_for(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The real apply, failing for `sha` while `fails` lasts (`u32::MAX`:
    /// for ever), recording each attempt.
    fn flaky_apply(sha: String, fails: u32, log: Arc<Mutex<Vec<String>>>) -> ApplyFn {
        let left = Arc::new(std::sync::atomic::AtomicU32::new(fails));
        Arc::new(move |store, project, repo, landed| {
            use std::sync::atomic::Ordering;
            if landed == sha && left.load(Ordering::SeqCst) > 0 {
                if left.load(Ordering::SeqCst) != u32::MAX {
                    left.fetch_sub(1, Ordering::SeqCst);
                }
                log.lock().unwrap().push(format!("fail {landed}"));
                return Err("blob lookup failed".into());
            }
            log.lock().unwrap().push(format!("apply {landed}"));
            apply_landed_commit(store, project, repo, landed).map(|_| ())
        })
    }

    /// Durable markers as the merge queue keeps them: cleared by request id.
    fn durable(ids: &[&str]) -> (Arc<Mutex<Vec<String>>>, ClearFn) {
        let markers = Arc::new(Mutex::new(ids.iter().map(|id| id.to_string()).collect::<Vec<_>>()));
        let held = markers.clone();
        (markers, Arc::new(move |id: &str| {
            held.lock().unwrap().retain(|m| m != id);
            true
        }))
    }

    /// A code land that owes docs/mcp.md, then a land of the doc that pays it.
    fn code_then_doc(repo: &Path) -> (String, String, String) {
        let code = commit(repo, &[("crates/mcp/src/tools/echo.rs", "// echo 2\n")], "code");
        let doc = commit(repo, &[("docs/mcp.md", "# MCP\nUpdated\n")], "doc");
        let doc_blob = blob_at(repo, &doc, "docs/mcp.md").unwrap().unwrap();
        (code, doc, doc_blob)
    }

    fn row(store: &LivingDocStore) -> crate::living_docs::LivingDocRow {
        store.ledger("p").rows.into_iter().find(|r| r.doc_id == "repo:docs/mcp.md").unwrap()
    }

    #[test]
    fn a_failed_apply_holds_later_lands_and_a_restart_keeps_the_order() {
        let (repo, data, store) = fixture();
        let store = Arc::new(store);
        let (code, doc, doc_blob) = code_then_doc(repo.path());
        let before = row(&store).current_hash;
        let (markers, clear) = durable(&["r1", "r2"]);
        store.mark_apply_pending("p", &code);
        store.mark_apply_pending("p", &doc);
        let log = Arc::new(Mutex::new(Vec::new()));
        let queue = LandQueue::start(store.clone(), flaky_apply(code.clone(), u32::MAX, log.clone()), clear.clone(), FAST, Vec::new());
        queue.enqueue(job("r1", repo.path(), &code));
        queue.enqueue(job("r2", repo.path(), &doc));
        wait_for("the code land never failed twice", || log.lock().unwrap().len() >= 2);
        // Fail closed: both lands stay pending, the doc land is held, nothing is cleared.
        assert!(log.lock().unwrap().iter().all(|entry| entry == &format!("fail {code}")), "{:?}", log.lock().unwrap());
        assert_eq!(store.apply_failed("p"), vec![code.clone()]);
        assert_eq!(store.apply_pending("p").len(), 2);
        assert_eq!(row(&store).current_hash, before, "the later land is held");
        assert_eq!(markers.lock().unwrap().len(), 2);
        let text = crate::living_docs::debt_gate::pending_refusal("project closeout", &store, "p").unwrap();
        assert!(text.contains(&format!("doc-debt check failed for {code}")) && text.contains("Manager can exempt"), "{text}");
        drop(queue);

        // Restart: a fresh store rebuilt from the durable markers, replayed in
        // landing order; the apply works now. The doc land comes last, so it
        // pays the debt the code land records: no false debt.
        let restarted = Arc::new(LivingDocStore::open(data.path()).unwrap());
        let replay = vec![job("r1", repo.path(), &code), job("r2", repo.path(), &doc)];
        for job in &replay {
            restarted.mark_apply_pending("p", &job.landed);
        }
        let log = Arc::new(Mutex::new(Vec::new()));
        let _queue = LandQueue::start(restarted.clone(), flaky_apply(code.clone(), 0, log.clone()), clear, FAST, replay);
        wait_for("the replay did not finish", || restarted.apply_pending("p").is_empty());
        assert_eq!(*log.lock().unwrap(), vec![format!("apply {code}"), format!("apply {doc}")]);
        let row = row(&restarted);
        assert_eq!(row.drift_status, DocDriftStatus::Fresh, "no false debt");
        assert_eq!(row.current_hash, doc_blob);
        assert!(markers.lock().unwrap().is_empty());
    }

    #[test]
    fn exempting_a_failed_land_releases_it_and_the_lands_held_behind_it() {
        let (repo, _data, store) = fixture();
        let store = Arc::new(store);
        let (code, doc, doc_blob) = code_then_doc(repo.path());
        let (markers, clear) = durable(&["r1", "r2"]);
        store.mark_apply_pending("p", &code);
        store.mark_apply_pending("p", &doc);
        let log = Arc::new(Mutex::new(Vec::new()));
        let queue = LandQueue::start(store.clone(), flaky_apply(code.clone(), u32::MAX, log.clone()), clear, FAST, Vec::new());
        queue.enqueue(job("r1", repo.path(), &code));
        queue.enqueue(job("r2", repo.path(), &doc));
        wait_for("the code land never failed", || store.apply_failed("p") == vec![code.clone()]);
        // A short prefix names nothing; the commit (or a 7+ prefix) releases it.
        assert_eq!(store.release_failed_apply("p", &code[..4]), None);
        assert_eq!(store.release_failed_apply("p", &code[..10]), Some(code.clone()));
        wait_for("the released lands did not drain", || store.apply_pending("p").is_empty());
        assert!(store.apply_failed("p").is_empty());
        assert!(!log.lock().unwrap().contains(&format!("apply {code}")), "the exempted land is not applied");
        assert!(log.lock().unwrap().contains(&format!("apply {doc}")), "the held land is released");
        assert_eq!(row(&store).current_hash, doc_blob);
        assert_eq!(row(&store).drift_status, DocDriftStatus::Fresh);
        assert!(markers.lock().unwrap().is_empty());
        assert!(crate::living_docs::debt_gate::pending_refusal("x", &store, "p").is_none());
    }

    #[test]
    fn a_failed_apply_is_retried_and_a_failed_clear_is_never_skipped() {
        let (repo, _data, store) = fixture();
        let store = Arc::new(store);
        let (code, doc, doc_blob) = code_then_doc(repo.path());
        let log = Arc::new(Mutex::new(Vec::new()));
        let clears = log.clone();
        let refusals = Arc::new(std::sync::atomic::AtomicU32::new(2));
        let clear: ClearFn = Arc::new(move |id: &str| {
            use std::sync::atomic::Ordering;
            let ok = id != "r1" || refusals.load(Ordering::SeqCst) == 0;
            if !ok {
                refusals.fetch_sub(1, Ordering::SeqCst);
            }
            clears.lock().unwrap().push(format!("clear {id} {ok}"));
            ok
        });
        store.mark_apply_pending("p", &code);
        store.mark_apply_pending("p", &doc);
        let queue = LandQueue::start(store.clone(), flaky_apply(code.clone(), 2, log.clone()), clear, FAST, Vec::new());
        queue.enqueue(job("r1", repo.path(), &code));
        queue.enqueue(job("r2", repo.path(), &doc));
        wait_for("the retries did not finish", || store.apply_pending("p").is_empty());
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                format!("fail {code}"),
                format!("fail {code}"),
                format!("apply {code}"),
                "clear r1 false".to_owned(),
                "clear r1 false".to_owned(),
                "clear r1 true".to_owned(),
                format!("apply {doc}"),
                "clear r2 true".to_owned(),
            ]
        );
        assert!(store.apply_failed("p").is_empty());
        assert_eq!(row(&store).current_hash, doc_blob);
        assert_eq!(row(&store).drift_status, DocDriftStatus::Fresh);
    }

    #[test]
    fn backoff_doubles_up_to_its_cap() {
        let b = Backoff { first: Duration::from_secs(2), max: Duration::from_secs(300) };
        assert_eq!(b.after(1), Duration::from_secs(2));
        assert_eq!(b.after(2), Duration::from_secs(4));
        assert_eq!(b.after(4), Duration::from_secs(16));
        assert_eq!(b.after(40), Duration::from_secs(300));
    }
}
