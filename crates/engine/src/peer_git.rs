//! Branch transfer for a paired peer: the receiving side.
//!
//! A peer sends a branch as a `git bundle`, in chunks over the peer link, and
//! this device files it under the peer's own namespace
//! (`refs/heads/peer/<peer>/<branch>`) in the repository of a Space here, with a
//! worktree Mast creates for it. Nothing outside that namespace is read or
//! written: a peer never pushes to a branch someone has checked out, and it can
//! only bundle back the branches it sent. Bundles are verified, size-capped and
//! fetched with object checks on.
//!
//! Every function here blocks (it shells out to `git` and reads files); the
//! peer gate calls them from `spawn_blocking`.
use std::cell::Cell;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use mast_proto::peer_link::{
    PEER_GIT_CHUNK_BYTES, PEER_GIT_MAX_BUNDLE_BYTES, PeerGitApplyReply, PeerGitBundleReply,
};

/// Bundles are scratch files: anything older than this is deleted on the next transfer.
const TRANSFER_TTL: Duration = Duration::from_secs(15 * 60);
/// Bundle files one peer may hold at once (incoming and outgoing).
const MAX_TRANSFER_FILES: usize = 32;
/// Bytes of bundle files one peer may hold at once.
const MAX_TRANSFER_BYTES: u64 = 2 * PEER_GIT_MAX_BUNDLE_BYTES;
/// Branches (and so worktrees) one peer may have on this device, unless
/// `MAST_PEER_WORKTREE_LIMIT` says otherwise.
const DEFAULT_MAX_PEER_BRANCHES: usize = 32;
/// An unmerged peer worktree unused for this many days may be moved to the
/// trash to make room,
/// unless `MAST_PEER_WORKTREE_IDLE_DAYS` says otherwise.
const DEFAULT_PEER_IDLE_DAYS: u64 = 7;
/// A worktree whose branch has been on main this many hours is moved to the
/// trash on the next apply, unless `MAST_PEER_WORKTREE_MERGED_HOURS` says otherwise.
const DEFAULT_MERGED_HOURS: u64 = 24;
/// A retired worktree stays in the trash this many hours before it is
/// deleted, unless `MAST_PEER_WORKTREE_TRASH_HOURS` says otherwise.
const DEFAULT_TRASH_HOURS: u64 = 24;
/// A worktree used this recently is never retired, even when its branch is merged.
const PRUNE_GRACE: Duration = Duration::from_secs(60 * 60);
/// Folder next to a Space's worktrees that holds retired peer worktrees,
/// one subfolder per peer. Each entry is named `<retired unix secs>-<name>`.
const TRASH_DIR: &str = ".peer-trash";
/// Candidates named in a refusal.
const REFUSAL_CANDIDATES: usize = 3;
/// One git command (a fetch of a large bundle is the slowest) may run this long.
const GIT_COMMAND_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// All the git commands of one apply or bundle job together.
const GIT_JOB_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// One bundle is applied at a time, so a retried apply cannot race the first.
static APPLY: std::sync::Mutex<()> = std::sync::Mutex::new(());
pub fn valid_transfer_id(id: &str) -> bool {
    (8..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// The part of a peer id used in ref and path names.
pub fn peer_slug(peer_id: &str) -> String {
    let slug: String = peer_id.chars().filter(char::is_ascii_alphanumeric).take(12).collect();
    if slug.is_empty() { "peer".to_string() } else { slug }
}

/// Plain branch names only: no option-looking names, no revision syntax, no
/// path tricks. `git check-ref-format` has the final say.
pub fn valid_branch(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && !name.starts_with(['-', '/', '.'])
        && !name.ends_with(['/', '.'])
        && !name.ends_with(".lock")
        && !name.contains("..")
        && !name.contains("//")
        && !name.contains("/.")
        && !name.contains(".lock/")
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
}

/// `peer/<peer>/<branch>`: the branch name on this device.
pub fn peer_branch(peer_id: &str, branch: &str) -> String {
    format!("peer/{}/{}", peer_slug(peer_id), branch)
}

fn transfers_dir(root: &Path, peer_id: &str) -> PathBuf {
    root.join(peer_slug(peer_id))
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn sweep_old(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > TRANSFER_TTL);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Forget a peer's scratch bundles (it was revoked).
pub fn remove_peer_transfers(root: &Path, peer_id: &str) {
    let _ = std::fs::remove_dir_all(transfers_dir(root, peer_id));
}

fn incoming_path(root: &Path, peer_id: &str, transfer_id: &str) -> Result<PathBuf, String> {
    if !valid_transfer_id(transfer_id) {
        return Err("transfer id must be 8 to 64 letters, digits or dashes".into());
    }
    Ok(transfers_dir(root, peer_id).join(format!("{transfer_id}.in.bundle")))
}

fn outgoing_path(root: &Path, peer_id: &str, transfer_id: &str) -> Result<PathBuf, String> {
    if !valid_transfer_id(transfer_id) {
        return Err("transfer id must be 8 to 64 letters, digits or dashes".into());
    }
    Ok(transfers_dir(root, peer_id).join(format!("{transfer_id}.out.bundle")))
}

/// Append a chunk to an incoming bundle. A chunk the file already holds is
/// accepted again (a retry after a lost reply); a gap is refused with the
/// length held, so the sender can resume. Returns the bytes held.
pub fn put_chunk(root: &Path, peer_id: &str, transfer_id: &str, offset: u64, bytes: &[u8]) -> Result<u64, String> {
    if bytes.len() > PEER_GIT_CHUNK_BYTES {
        return Err(format!("a chunk is at most {PEER_GIT_CHUNK_BYTES} bytes"));
    }
    let path = incoming_path(root, peer_id, transfer_id)?;
    let dir = transfers_dir(root, peer_id);
    create_private_dir(root).map_err(|e| format!("could not prepare the transfer area: {e}"))?;
    create_private_dir(&dir).map_err(|e| format!("could not prepare the transfer area: {e}"))?;
    sweep_old(&dir);
    let held = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    if !path.exists() {
        check_transfer_room(&dir)?;
    }
    if offset < held {
        return if offset + bytes.len() as u64 <= held { Ok(held) } else { Err(format!("chunk overlaps what is held; resume at offset {held}")) };
    }
    if offset > held {
        return Err(format!("expected offset {held}"));
    }
    if held + bytes.len() as u64 > PEER_GIT_MAX_BUNDLE_BYTES {
        return Err(format!("bundle is larger than {} MiB", PEER_GIT_MAX_BUNDLE_BYTES / 1024 / 1024));
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path).map_err(|e| format!("could not store the chunk: {e}"))?;
    file.write_all(bytes).map_err(|e| format!("could not store the chunk: {e}"))?;
    Ok(held + bytes.len() as u64)
}

/// Read up to one chunk of an outgoing bundle from `offset`; the flag says it was the last.
pub fn read_chunk(root: &Path, peer_id: &str, transfer_id: &str, offset: u64) -> Result<(Vec<u8>, bool), String> {
    let path = outgoing_path(root, peer_id, transfer_id)?;
    let mut file = std::fs::File::open(&path).map_err(|_| "unknown transfer (it may have expired)".to_string())?;
    let len = file.metadata().map_err(|e| e.to_string())?.len();
    if offset > len {
        return Err("offset is past the end of the bundle".into());
    }
    file.seek(SeekFrom::Start(offset)).map_err(|e| e.to_string())?;
    let mut buffer = vec![0u8; PEER_GIT_CHUNK_BYTES.min((len - offset) as usize)];
    file.read_exact(&mut buffer).map_err(|e| e.to_string())?;
    let end = offset + buffer.len() as u64;
    Ok((buffer, end >= len))
}

thread_local! {
    /// When the job running on this thread must be finished. Jobs run on one
    /// blocking thread each, so the budget follows every `git` call they make.
    static JOB_DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Gives the job on this thread a time budget until dropped.
struct JobBudget(Option<Instant>);

impl JobBudget {
    fn start(budget: Duration) -> Self {
        Self(JOB_DEADLINE.with(|slot| slot.replace(Some(Instant::now() + budget))))
    }
}

impl Drop for JobBudget {
    fn drop(&mut self) {
        JOB_DEADLINE.with(|slot| slot.set(self.0));
    }
}

/// Run `f` with no job budget (clean-up after a job ran out of time still has to run).
fn without_job_budget<T>(f: impl FnOnce() -> T) -> T {
    let previous = JOB_DEADLINE.with(|slot| slot.replace(None));
    let out = f();
    JOB_DEADLINE.with(|slot| slot.set(previous));
    out
}

/// How long the next git command may run: its own limit, cut to what is left of the job's.
fn command_limit() -> Result<Duration, String> {
    match JOB_DEADLINE.with(Cell::get) {
        None => Ok(GIT_COMMAND_TIMEOUT),
        Some(deadline) => match deadline.checked_duration_since(Instant::now()) {
            Some(left) if !left.is_zero() => Ok(left.min(GIT_COMMAND_TIMEOUT)),
            _ => Err(format!("the git job ran out of time ({} s)", GIT_JOB_TIMEOUT.as_secs())),
        },
    }
}

enum Bounded {
    Done(std::process::Output),
    TimedOut,
}

/// Run `command` to completion, or kill it (and the processes it started)
/// after `limit`. Output is captured; stdin is closed.
fn run_bounded(mut command: std::process::Command, limit: Duration) -> std::io::Result<Bounded> {
    use std::process::Stdio;
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own process group, so a timeout reaches git's helpers (pack-objects, hooks) too.
        command.process_group(0);
    }
    let mut child = command.spawn()?;
    fn drain(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        })
    }
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let started = Instant::now();
    let mut pause = Duration::from_millis(1);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() >= limit {
            kill_group(&mut child);
            let _ = child.wait();
            // The readers end with the group; a process that escaped it must not hold this thread.
            return Ok(Bounded::TimedOut);
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(50));
    };
    Ok(Bounded::Done(std::process::Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    }))
}

fn kill_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    if let Ok(pid) = i32::try_from(child.id()) {
        // SAFETY: plain signal to the process group this function's caller created for the child.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    let _ = child.kill();
}

fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    git_with(repo, &[], args)
}

/// `git` with `options` (`-c` settings) in front of the subcommand.
fn git_with(repo: &Path, options: &[&str], args: &[&str]) -> Result<String, String> {
    let limit = command_limit()?;
    let mut command = mast_harness::git_command();
    command.args(options).args(args).current_dir(repo).env("GIT_TERMINAL_PROMPT", "0");
    let subcommand = args.first().copied().unwrap_or("");
    let output = match run_bounded(command, limit).map_err(|e| format!("could not run git: {e}"))? {
        Bounded::Done(output) => output,
        Bounded::TimedOut => return Err(format!("git {subcommand} did not finish within {} s and was stopped", limit.as_secs())),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message = stderr.trim();
        return Err(format!("git {subcommand} failed: {}", if message.is_empty() { "no output" } else { message }));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Refuse a new transfer when the peer already holds too many bundle files.
fn check_transfer_room(dir: &Path) -> Result<(), String> {
    let files: Vec<u64> = std::fs::read_dir(dir).map(|entries| entries.flatten().filter_map(|e| e.metadata().ok()).map(|m| m.len()).collect()).unwrap_or_default();
    if files.len() >= MAX_TRANSFER_FILES || files.iter().sum::<u64>() >= MAX_TRANSFER_BYTES {
        return Err(format!("this peer holds {} bundles on this device already; they are cleared 15 minutes after their last use", files.len()));
    }
    Ok(())
}

/// `git` with repository hooks switched off, for commands that check files out
/// of a peer's commits (a hook path inside the worktree would be the peer's).
fn git_without_hooks(repo: &Path, args: &[&str]) -> Result<String, String> {
    git_with(repo, &["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false"], args)
}

/// Whether `git args` succeeded. A command that timed out did not.
fn git_ok(repo: &Path, args: &[&str]) -> bool {
    let Ok(limit) = command_limit() else { return false };
    let mut command = mast_harness::git_command();
    command.args(args).current_dir(repo).env("GIT_TERMINAL_PROMPT", "0");
    matches!(run_bounded(command, limit), Ok(Bounded::Done(output)) if output.status.success())
}

fn is_commit_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.chars().all(|c| c.is_ascii_hexdigit())
}

/// Worktrees of `repo` as `(path, checked-out branch ref)`.
fn worktrees(repo: &Path) -> Result<Vec<(PathBuf, Option<String>)>, String> {
    let listing = git(repo, &["worktree", "list", "--porcelain"])?;
    let mut out = Vec::new();
    let mut current: Option<(PathBuf, Option<String>)> = None;
    for line in listing.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            if let Some(done) = current.take() {
                out.push(done);
            }
            current = Some((PathBuf::from(path), None));
        } else if let Some(branch) = line.strip_prefix("branch ")
            && let Some((_, slot)) = current.as_mut()
        {
            *slot = Some(branch.to_string());
        }
    }
    out.extend(current);
    Ok(out)
}

/// Turn a fully received bundle into the peer's branch and worktree in `repo`.
///
/// Idempotent: applying the same bundle again returns the same worktree.
/// Refused when the branch already exists with commits the bundle does not
/// contain (the device's copy is ahead: fetch it first), or when its worktree
/// has uncommitted changes to tracked files.
///
/// Every apply also tidies this peer's worktrees (see [`retire_merged`] and
/// [`purge_trash`]). `in_use` lists the folders of this device's live chats,
/// their bound worktrees and the Space's build jobs that are waiting or
/// running; a worktree holding one is not moved to the trash. `None` (they
/// could not be read) moves none. The list only picks candidates: a worktree
/// is never deleted in place, so a chat or build that starts using it after
/// the list was read finds it in the trash, files and all, and sending the
/// branch again brings it back.
pub fn apply_bundle(
    root: &Path,
    peer_id: &str,
    repo: &Path,
    transfer_id: &str,
    branch: &str,
    size: u64,
    in_use: Option<&[PathBuf]>,
) -> Result<PeerGitApplyReply, String> {
    let busy = |dir: &Path| in_use.is_none_or(|held| holds_any(dir, held)) || process_use(dir) == Some(true);
    let process = |dir: &Path| process_use(dir);
    apply_bundle_with(root, peer_id, repo, transfer_id, branch, size, &PeerWorktreePolicy::from_env(), SystemTime::now(), &busy, &process)
}

/// Whether `dir` is, or contains, one of `held` (compared after resolving
/// symlinks where the folder exists).
fn holds_any(dir: &Path, held: &[PathBuf]) -> bool {
    let resolve = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let dir = resolve(dir);
    held.iter().any(|h| resolve(h).starts_with(&dir))
}

/// How many worktrees one peer may hold on this device, when one is moved to
/// the trash, and how long it stays there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerWorktreePolicy {
    pub limit: usize,
    /// An unmerged worktree unused this long may be retired at the limit.
    pub idle_age: Duration,
    /// A worktree whose branch has been on main this long is retired on any apply.
    pub merged_age: Duration,
    /// A retired worktree is deleted this long after it was retired.
    pub trash_age: Duration,
}

const HOUR: u64 = 60 * 60;
const DAY: u64 = 24 * HOUR;

impl Default for PeerWorktreePolicy {
    fn default() -> Self {
        Self {
            limit: DEFAULT_MAX_PEER_BRANCHES,
            idle_age: Duration::from_secs(DEFAULT_PEER_IDLE_DAYS * DAY),
            merged_age: Duration::from_secs(DEFAULT_MERGED_HOURS * HOUR),
            trash_age: Duration::from_secs(DEFAULT_TRASH_HOURS * HOUR),
        }
    }
}

impl PeerWorktreePolicy {
    /// The default, with `MAST_PEER_WORKTREE_LIMIT` (a positive count),
    /// `MAST_PEER_WORKTREE_IDLE_DAYS` (whole days),
    /// `MAST_PEER_WORKTREE_MERGED_HOURS` and `MAST_PEER_WORKTREE_TRASH_HOURS`
    /// (whole hours) applied when set and valid.
    pub fn from_env() -> Self {
        let var = |name: &str| std::env::var(name).ok();
        Self::from_values(
            var("MAST_PEER_WORKTREE_LIMIT").as_deref(),
            var("MAST_PEER_WORKTREE_IDLE_DAYS").as_deref(),
            var("MAST_PEER_WORKTREE_MERGED_HOURS").as_deref(),
            var("MAST_PEER_WORKTREE_TRASH_HOURS").as_deref(),
        )
    }

    fn from_values(limit: Option<&str>, idle_days: Option<&str>, merged_hours: Option<&str>, trash_hours: Option<&str>) -> Self {
        let mut policy = Self::default();
        let number = |v: Option<&str>| v.and_then(|v| v.trim().parse::<u64>().ok());
        if let Some(limit) = limit.and_then(|v| v.trim().parse::<usize>().ok()).filter(|n| *n > 0) {
            policy.limit = limit;
        }
        if let Some(days) = number(idle_days) {
            policy.idle_age = Duration::from_secs(days.saturating_mul(DAY));
        }
        if let Some(hours) = number(merged_hours) {
            policy.merged_age = Duration::from_secs(hours.saturating_mul(HOUR));
        }
        if let Some(hours) = number(trash_hours) {
            policy.trash_age = Duration::from_secs(hours.saturating_mul(HOUR));
        }
        policy
    }

    fn idle_days(&self) -> u64 {
        self.idle_age.as_secs() / DAY
    }
}

/// Whether any process on this device has its working directory inside
/// `dir`, read from `/proc` on Linux. `None` where `/proc` cannot be read
/// (macOS, say): use is unknown. Retiring does not depend on it, since a
/// retired worktree keeps its files; only the trash purge uses it, and falls
/// back to the entry's age.
fn process_use(dir: &Path) -> Option<bool> {
    let entries = std::fs::read_dir("/proc").ok()?;
    let Ok(dir) = std::fs::canonicalize(dir) else { return Some(false) };
    Some(entries.flatten().any(|entry| {
        entry.file_name().to_str().is_some_and(|name| name.bytes().all(|b| b.is_ascii_digit()))
            && std::fs::read_link(entry.path().join("cwd")).is_ok_and(|cwd| cwd.starts_with(&dir))
    }))
}

#[allow(clippy::too_many_arguments)]
fn apply_bundle_with(
    root: &Path,
    peer_id: &str,
    repo: &Path,
    transfer_id: &str,
    branch: &str,
    size: u64,
    policy: &PeerWorktreePolicy,
    now: SystemTime,
    busy: &dyn Fn(&Path) -> bool,
    process: &dyn Fn(&Path) -> Option<bool>,
) -> Result<PeerGitApplyReply, String> {
    if !valid_branch(branch) {
        return Err("branch name has characters or a shape a peer branch cannot have".into());
    }
    // Retiring, restoring and purging happen only here, under this lock: the
    // trash has one owner and needs no other locking.
    let _one_at_a_time = APPLY.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let _budget = JobBudget::start(GIT_JOB_TIMEOUT);
    let file = incoming_path(root, peer_id, transfer_id)?;
    let held = std::fs::metadata(&file).map(|m| m.len()).map_err(|_| "unknown transfer (it may have expired)".to_string())?;
    if held != size {
        return Err(format!("expected {size} bytes, have {held}"));
    }
    if size > PEER_GIT_MAX_BUNDLE_BYTES {
        return Err("bundle is too large".into());
    }
    let repo = repo.to_path_buf();
    let toplevel = git(&repo, &["rev-parse", "--show-toplevel"]).map_err(|_| "the Space is not a git repository".to_string())?;
    let repo = PathBuf::from(toplevel);
    let bundle = file.to_string_lossy().to_string();
    git(&repo, &["bundle", "verify", &bundle]).map_err(|e| {
        format!("{e} (the device may lack the base commit the bundle builds on; send a full bundle or an older base)")
    })?;
    let heads = git(&repo, &["bundle", "list-heads", &bundle])?;
    let wanted = format!("refs/heads/{branch}");
    let refs: Vec<&str> = heads.lines().filter_map(|l| l.split_whitespace().nth(1)).collect();
    if refs != [wanted.as_str()] {
        return Err(format!("the bundle must hold exactly {wanted}; it holds {}", if refs.is_empty() { "nothing".to_string() } else { refs.join(", ") }));
    }

    let slug = peer_slug(peer_id);
    let peer_ref_name = peer_branch(peer_id, branch);
    if !git_ok(&repo, &["check-ref-format", "--branch", &peer_ref_name]) {
        return Err("branch name is not a valid git branch name".into());
    }
    let incoming = format!("refs/peer-incoming/{slug}/{branch}");
    let fetch = format!("+{wanted}:{incoming}");
    git(&repo, &["-c", "transfer.fsckObjects=true", "fetch", "--no-tags", "--quiet", &bundle, &fetch])?;
    let full_ref = format!("refs/heads/{peer_ref_name}");
    if let Ok(trash) = trash_dir(&repo, &slug) {
        purge_trash(&repo, &slug, &trash, policy, now, process);
        retire_merged(&repo, &slug, &trash, &full_ref, policy, now, busy);
    }
    let result = place_branch(&repo, &slug, &peer_ref_name, &incoming, branch, policy, now, busy);
    let _ = without_job_budget(|| git(&repo, &["update-ref", "-d", &incoming]));
    let (head, worktree) = result?;
    Ok(PeerGitApplyReply {
        space_id: String::new(),
        peer_branch: peer_ref_name,
        head,
        worktree_path: worktree.to_string_lossy().to_string(),
    })
}

/// This peer's trash folder, next to the Space's worktrees (so moving into it
/// is a rename on the same filesystem).
fn trash_dir(repo: &Path, slug: &str) -> Result<PathBuf, String> {
    let sample = worktree_target(repo, slug, "trash")?;
    let parent = sample.parent().ok_or("the worktree folder has no parent")?;
    Ok(parent.join(TRASH_DIR).join(slug))
}

/// Whether `path` is an entry of `slug`'s trash folder, however the path to
/// that folder is spelled (git lists worktrees by their resolved path).
fn is_trash_entry_of(path: &Path, slug: &str) -> bool {
    let parent = path.parent();
    parent.and_then(Path::file_name).is_some_and(|n| n == slug)
        && parent.and_then(Path::parent).and_then(Path::file_name).is_some_and(|n| n == TRASH_DIR)
}

/// Whether `path` lies in a peer trash folder.
fn in_trash(path: &Path) -> bool {
    path.components().any(|c| c.as_os_str() == TRASH_DIR)
}

fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// When a trash entry was retired, from its `<unix secs>-<name>` folder name.
fn retired_at(entry: &Path) -> Option<SystemTime> {
    let name = entry.file_name()?.to_str()?;
    let secs = name.split_once('-')?.0.parse::<u64>().ok()?;
    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
}

/// One of a peer's worktrees, as seen when making room for a new one.
struct PeerWorktree {
    path: PathBuf,
    branch_ref: String,
    last_used: SystemTime,
    /// Why it may not be retired; `None` when it may.
    keep: Option<&'static str>,
}

/// The branch a peer branch counts as merged into: the device's `main`, else
/// `master`, else `origin/main`.
fn main_ref(repo: &Path) -> Option<&'static str> {
    ["refs/heads/main", "refs/heads/master", "refs/remotes/origin/main"]
        .into_iter()
        .find(|r| git_ok(repo, &["show-ref", "--verify", "--quiet", r]))
}

/// The tip of `branch_ref` when it is merged into `main`.
fn merged_tip(repo: &Path, branch_ref: &str, main: Option<&str>) -> Option<String> {
    let main = main?;
    let sha = git(repo, &["rev-parse", "--verify", "--quiet", &format!("{branch_ref}^{{commit}}")]).ok()?;
    let sha = sha.trim().to_owned();
    (!sha.is_empty() && git_ok(repo, &["merge-base", "--is-ancestor", &sha, main])).then_some(sha)
}

/// When `tip` (merged) reached `main`: the committer time of the first commit
/// on main's first-parent line that contains it, which is the merge commit
/// when the branch was merged with one. After a fast-forward that is the next
/// commit on main, so the estimate is never early. `now` when the tip is
/// main's head.
fn merged_at(repo: &Path, tip: &str, main: &str, now: SystemTime) -> SystemTime {
    let range = format!("{tip}..{main}");
    let first = git(repo, &["rev-list", "--first-parent", "--ancestry-path", "--reverse", &range])
        .ok()
        .and_then(|list| list.lines().next().map(str::to_owned));
    let Some(first) = first else { return now };
    git(repo, &["log", "-1", "--format=%ct", &first])
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map_or(now, |secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
}

/// The latest sign of use of a worktree: its last commit, its index and HEAD
/// (touched by any checkout, add or status) and its top folder.
fn last_used(worktree: &Path) -> SystemTime {
    let mut latest = SystemTime::UNIX_EPOCH;
    let mut seen = |t: SystemTime| latest = latest.max(t);
    if let Ok(secs) = git(worktree, &["log", "-1", "--format=%ct"]).map(|s| s.trim().parse::<u64>().unwrap_or(0)) {
        seen(SystemTime::UNIX_EPOCH + Duration::from_secs(secs));
    }
    for name in ["index", "HEAD"] {
        if let Ok(path) = git(worktree, &["rev-parse", "--git-path", name]) {
            let path = worktree.join(path.trim());
            if let Ok(modified) = std::fs::metadata(&path).and_then(|m| m.modified()) {
                seen(modified);
            }
        }
    }
    if let Ok(modified) = std::fs::metadata(worktree).and_then(|m| m.modified()) {
        seen(modified);
    }
    latest
}

/// Whether a worktree has no uncommitted changes and no untracked files.
/// Ignored files (build output, a local `.env`) do not keep it: retiring
/// moves them with the worktree and sending the branch again restores them,
/// until the trash is purged. The flags are explicit so repository config
/// such as status.showUntrackedFiles=no cannot hide untracked files. An
/// unreadable status counts as changed.
fn has_no_changes(worktree: &Path) -> bool {
    git(worktree, &["status", "--porcelain", "--untracked-files=all", "--ignore-submodules=none"]).is_ok_and(|s| s.is_empty())
}

/// This peer's worktrees outside the trash, as `(path, branch ref)`.
fn owned_worktrees(all: &[(PathBuf, Option<String>)], slug: &str) -> Vec<(PathBuf, String)> {
    let prefix = format!("refs/heads/peer/{slug}/");
    all.iter()
        .filter(|(p, _)| !in_trash(p))
        .filter_map(|(p, b)| b.as_deref().filter(|b| b.starts_with(&prefix)).map(|b| (p.clone(), b.to_string())))
        .collect()
}

/// This peer's worktrees in its trash, as `(path, branch ref)`.
fn trashed_worktrees(all: &[(PathBuf, Option<String>)], slug: &str, trash: &Path) -> Vec<(PathBuf, String)> {
    let prefix = format!("refs/heads/peer/{slug}/");
    all.iter()
        .filter(|(p, _)| p.parent() == Some(trash) || is_trash_entry_of(p, slug))
        .filter_map(|(p, b)| b.as_deref().filter(|b| b.starts_with(&prefix)).map(|b| (p.clone(), b.to_string())))
        .collect()
}

/// Move a worktree into the trash with `git worktree move` (a rename: every
/// file, ignored ones included, goes with it, and a process inside keeps
/// working). Returns where it went.
fn retire(repo: &Path, worktree: &Path, trash: &Path, now: SystemTime) -> Result<PathBuf, String> {
    let name = worktree.file_name().ok_or("the worktree has no folder name")?.to_string_lossy().into_owned();
    create_private_dir(trash).map_err(|e| format!("could not create the trash folder: {e}"))?;
    let dest = trash.join(format!("{}-{name}", unix_secs(now)));
    if dest.exists() {
        return Err(format!("{} already exists", dest.display()));
    }
    git(repo, &["worktree", "move", &worktree.to_string_lossy(), &dest.to_string_lossy()])?;
    tracing::info!(from = %worktree.display(), to = %dest.display(), "moved an unused peer worktree to the trash");
    Ok(dest)
}

/// Move to the trash each of this peer's worktrees whose branch has been on
/// main for `policy.merged_age`, unless it was used in the last hour, has
/// changes, or is busy. `except` (the branch being placed now) is left alone.
fn retire_merged(
    repo: &Path,
    slug: &str,
    trash: &Path,
    except: &str,
    policy: &PeerWorktreePolicy,
    now: SystemTime,
    busy: &dyn Fn(&Path) -> bool,
) {
    let Some(main) = main_ref(repo) else { return };
    let Ok(all) = worktrees(repo) else { return };
    for (path, branch_ref) in owned_worktrees(&all, slug) {
        if branch_ref == except || !path.exists() {
            continue;
        }
        let Some(tip) = merged_tip(repo, &branch_ref, Some(main)) else { continue };
        let merged_for = now.duration_since(merged_at(repo, &tip, main, now)).unwrap_or_default();
        if merged_for < policy.merged_age
            || now.duration_since(last_used(&path)).unwrap_or_default() < PRUNE_GRACE
            || !has_no_changes(&path)
            || busy(&path)
        {
            continue;
        }
        if let Err(error) = retire(repo, &path, trash, now) {
            tracing::warn!(worktree = %path.display(), %error, "could not move a merged peer worktree to the trash");
        }
    }
}

/// Delete this peer's trash entries retired at least `policy.trash_age` ago.
/// An entry with changes or untracked files (written after it was retired),
/// or with a process in it where that can be told, is kept. Deletion uses
/// `git worktree remove` without --force, so git also refuses one with
/// changes. A merged branch goes with its entry, compared against the tip
/// read here, so a branch that moves at the last moment is kept.
fn purge_trash(repo: &Path, slug: &str, trash: &Path, policy: &PeerWorktreePolicy, now: SystemTime, process: &dyn Fn(&Path) -> Option<bool>) {
    let Ok(all) = worktrees(repo) else { return };
    let main = main_ref(repo);
    for (path, branch_ref) in trashed_worktrees(&all, slug, trash) {
        let Some(retired) = retired_at(&path) else { continue };
        if now.duration_since(retired).unwrap_or_default() < policy.trash_age {
            continue;
        }
        if path.exists() && (process(&path) == Some(true) || !has_no_changes(&path)) {
            tracing::info!(entry = %path.display(), "kept a peer trash entry that is in use or has changes");
            continue;
        }
        let merged = merged_tip(repo, &branch_ref, main);
        let gone = if path.exists() {
            git(repo, &["worktree", "remove", &path.to_string_lossy()]).is_ok()
        } else {
            git(repo, &["worktree", "prune"]).is_ok()
        };
        if !gone {
            continue;
        }
        if let Some(sha) = merged {
            let _ = git(repo, &["update-ref", "-d", &branch_ref, &sha]);
        }
        tracing::info!(entry = %path.display(), "deleted a peer trash entry past its grace period");
    }
}

fn survey_peer_worktrees(
    repo: &Path,
    owned: &[(PathBuf, String)],
    policy: &PeerWorktreePolicy,
    now: SystemTime,
    busy: &dyn Fn(&Path) -> bool,
) -> Vec<PeerWorktree> {
    let main = main_ref(repo);
    let mut out: Vec<PeerWorktree> = owned
        .iter()
        .map(|(path, branch_ref)| {
            let last_used = last_used(path);
            let age = now.duration_since(last_used).unwrap_or_default();
            let merged = merged_tip(repo, branch_ref, main).is_some();
            let keep = if !path.exists() {
                None
            } else if age < PRUNE_GRACE {
                Some("used in the last hour")
            } else if !merged && age < policy.idle_age {
                Some("not merged and used recently")
            } else if !has_no_changes(path) {
                Some("uncommitted changes or untracked files")
            } else if busy(path) {
                Some("a live chat, a waiting or running build job, or a process uses it")
            } else {
                None
            };
            PeerWorktree { path: path.clone(), branch_ref: branch_ref.clone(), last_used, keep }
        })
        .collect();
    out.sort_by_key(|w| w.last_used);
    out
}

/// Move this peer's merged or idle, unchanged, unused worktrees to the trash.
/// Branches stay: sending one again brings its worktree back from the trash,
/// or makes a new one once the trash entry is gone. Returns where each went.
fn retire_candidates(repo: &Path, trash: &Path, candidates: &[PeerWorktree], now: SystemTime) -> Vec<PathBuf> {
    let mut moved = Vec::new();
    for w in candidates.iter().filter(|w| w.keep.is_none()) {
        if !w.path.exists() {
            // Its folder is already gone: drop the stale registration.
            if git(repo, &["worktree", "prune"]).is_ok() {
                moved.push(w.path.clone());
            }
            continue;
        }
        match retire(repo, &w.path, trash, now) {
            Ok(dest) => moved.push(dest),
            Err(error) => tracing::warn!(worktree = %w.path.display(), %error, "could not move a peer worktree to the trash"),
        }
    }
    moved
}

fn days_ago(now: SystemTime, then: SystemTime) -> String {
    let days = now.duration_since(then).unwrap_or_default().as_secs() / DAY;
    match days {
        0 => "today".to_string(),
        1 => "1 day ago".to_string(),
        n => format!("{n} days ago"),
    }
}

fn limit_refusal(policy: &PeerWorktreePolicy, held: usize, survey: &[PeerWorktree], now: SystemTime) -> String {
    let oldest: Vec<String> = survey
        .iter()
        .take(REFUSAL_CANDIDATES)
        .map(|w| {
            format!(
                "{} ({}, last used {}, kept: {})",
                w.path.display(),
                w.branch_ref.trim_start_matches("refs/heads/"),
                days_ago(now, w.last_used),
                w.keep.unwrap_or("could not be moved to the trash"),
            )
        })
        .collect();
    format!(
        "this peer already has {held} worktrees on this device (limit {limit}) and none could be moved to the trash: a worktree is retired \
         only when its branch is merged into main or it has been unused for {days} days, it has no uncommitted changes or untracked files and nothing uses it. \
         Oldest: {list}. Free one by committing or discarding its changes and running `git worktree remove <path>` on this device, \
         or raise MAST_PEER_WORKTREE_LIMIT (or lower MAST_PEER_WORKTREE_IDLE_DAYS) for this device's Mast",
        limit = policy.limit,
        days = policy.idle_days(),
        list = if oldest.is_empty() { "none".to_string() } else { oldest.join("; ") },
    )
}

/// Make room for one more worktree of this peer: when it holds `policy.limit`
/// or more outside the trash, move its merged or idle ones to the trash first
/// and refuse only if it still does. Returns the worktree list as it now stands.
fn make_room(
    repo: &Path,
    slug: &str,
    all: Vec<(PathBuf, Option<String>)>,
    policy: &PeerWorktreePolicy,
    now: SystemTime,
    busy: &dyn Fn(&Path) -> bool,
) -> Result<Vec<(PathBuf, Option<String>)>, String> {
    if owned_worktrees(&all, slug).len() < policy.limit {
        return Ok(all);
    }
    let trash = trash_dir(repo, slug)?;
    retire_candidates(repo, &trash, &survey_peer_worktrees(repo, &owned_worktrees(&all, slug), policy, now, busy), now);
    let all = worktrees(repo)?;
    let held = owned_worktrees(&all, slug);
    if held.len() >= policy.limit {
        let survey = survey_peer_worktrees(repo, &held, policy, now, busy);
        return Err(limit_refusal(policy, held.len(), &survey, now));
    }
    Ok(all)
}

#[allow(clippy::too_many_arguments)]
fn place_branch(
    repo: &Path,
    slug: &str,
    peer_ref_name: &str,
    incoming: &str,
    branch: &str,
    policy: &PeerWorktreePolicy,
    now: SystemTime,
    busy: &dyn Fn(&Path) -> bool,
) -> Result<(String, PathBuf), String> {
    let head = git(repo, &["rev-parse", "--verify", &format!("{incoming}^{{commit}}")])?;
    let full_ref = format!("refs/heads/{peer_ref_name}");
    let all = worktrees(repo)?;
    let mut checked_out = all.iter().find(|(_, b)| b.as_deref() == Some(full_ref.as_str())).map(|(p, _)| p.clone());
    let exists = git_ok(repo, &["show-ref", "--verify", "--quiet", &full_ref]);
    if !exists {
        let all = make_room(repo, slug, all, policy, now, busy)?;
        let target = worktree_target(repo, slug, branch)?;
        if all.iter().any(|(p, _)| p == &target) || target.exists() {
            return Err(format!("{} is already in use by another branch", target.display()));
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("could not create the worktree folder: {e}"))?;
        }
        git_without_hooks(repo, &["worktree", "add", "-b", peer_ref_name, &target.to_string_lossy(), &head])?;
        return Ok((head, target));
    }
    let current = git(repo, &["rev-parse", "--verify", &format!("{full_ref}^{{commit}}")])?;
    if current != head && !git_ok(repo, &["merge-base", "--is-ancestor", &current, &head]) {
        return Err(format!(
            "{peer_ref_name} on this device has commits the bundle does not contain; fetch them first, or send under a new branch name"
        ));
    }
    // Its worktree is in the trash: move it back, files and all, then carry on as for any worktree.
    if let Some(retired) = checked_out.clone().filter(|p| in_trash(p)) {
        let all = make_room(repo, slug, all.clone(), policy, now, busy)?;
        let target = worktree_target(repo, slug, branch)?;
        if all.iter().any(|(p, _)| p == &target) || target.exists() {
            return Err(format!("{} is already in use by another branch", target.display()));
        }
        git(repo, &["worktree", "move", &retired.to_string_lossy(), &target.to_string_lossy()])
            .map_err(|e| format!("could not bring the worktree back from the trash ({}): {e}", retired.display()))?;
        tracing::info!(from = %retired.display(), to = %target.display(), "brought a peer worktree back from the trash");
        checked_out = Some(target);
    }
    if let Some(worktree) = checked_out {
        if current != head {
            if !git(&worktree, &["status", "--porcelain", "--untracked-files=no"])?.is_empty() {
                return Err(format!("the worktree {} has uncommitted changes; commit or discard them first", worktree.display()));
            }
            git_without_hooks(&worktree, &["merge", "--ff-only", "--quiet", &head])?;
        }
        return Ok((head, worktree));
    }
    // The branch is here without a worktree (its trash entry was purged): it needs room again.
    let all = make_room(repo, slug, all, policy, now, busy)?;
    if current != head {
        git(repo, &["update-ref", &full_ref, &head, &current])?;
    }
    let target = worktree_target(repo, slug, branch)?;
    if all.iter().any(|(p, _)| p == &target) || target.exists() {
        return Err(format!("{} is already in use by another branch", target.display()));
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("could not create the worktree folder: {e}"))?;
    }
    git_without_hooks(repo, &["worktree", "add", &target.to_string_lossy(), peer_ref_name])?;
    Ok((head, target))
}

fn worktree_target(repo: &Path, slug: &str, branch: &str) -> Result<PathBuf, String> {
    let flat: String = branch.chars().map(|c| if c == '/' { '-' } else { c }).collect();
    crate::chat_workspace_plan::chat_worktree_target_for_slug(repo, &format!("peer-{slug}-{flat}"))
        .map(|(path, _)| path)
        .map_err(|e| e.to_string())
}

/// Whether a peer limited to its own chats may start a chat in `cwd`: inside
/// the Space's folder, or inside a worktree this peer sent a branch to.
pub fn cwd_allowed(space_dir: &Path, peer_id: &str, cwd: &Path) -> bool {
    allowed_cwd(space_dir, peer_id, cwd).is_some()
}

/// [`cwd_allowed`], returning the resolved path to use instead of the one the
/// peer wrote, so a link changed after the check cannot move the chat.
pub fn allowed_cwd(space_dir: &Path, peer_id: &str, cwd: &Path) -> Option<PathBuf> {
    if !cwd.is_absolute() {
        return None;
    }
    let cwd = std::fs::canonicalize(cwd).ok()?;
    // A retired worktree is waiting to be deleted: sending its branch again
    // brings it back to a place where chats may start.
    if in_trash(&cwd) {
        return None;
    }
    let mine = format!("refs/heads/peer/{}/", peer_slug(peer_id));
    let mut in_own_worktree = false;
    if let Ok(all) = worktrees(space_dir) {
        for (path, branch) in &all {
            let Some(branch) = branch.as_deref().filter(|b| b.starts_with("refs/heads/peer/")) else { continue };
            if std::fs::canonicalize(path).is_ok_and(|root| cwd.starts_with(root)) {
                // A worktree made for any peer is that peer's, even when it sits inside the Space's folder.
                if !branch.starts_with(&mine) {
                    return None;
                }
                in_own_worktree = true;
            }
        }
    }
    (in_own_worktree || std::fs::canonicalize(space_dir).is_ok_and(|space| cwd.starts_with(space))).then_some(cwd)
}

/// Bundle the commits the peer's branch gained since `base` (or all of it),
/// for the peer to fetch. Only a branch the peer sent can be bundled.
pub fn make_bundle(
    root: &Path,
    peer_id: &str,
    repo: &Path,
    branch: &str,
    base: Option<&str>,
) -> Result<PeerGitBundleReply, String> {
    if !valid_branch(branch) {
        return Err("branch name has characters or a shape a peer branch cannot have".into());
    }
    let full_ref = format!("refs/heads/{}", peer_branch(peer_id, branch));
    let _budget = JobBudget::start(GIT_JOB_TIMEOUT);
    let toplevel = git(repo, &["rev-parse", "--show-toplevel"]).map_err(|_| "the Space is not a git repository".to_string())?;
    let repo = PathBuf::from(toplevel);
    if !git_ok(&repo, &["show-ref", "--verify", "--quiet", &full_ref]) {
        return Err(format!("this device has no branch {branch} sent by this peer"));
    }
    let head = git(&repo, &["rev-parse", "--verify", &format!("{full_ref}^{{commit}}")])?;
    let transfer_id = uuid::Uuid::new_v4().to_string();
    let dir = transfers_dir(root, peer_id);
    create_private_dir(root).map_err(|e| format!("could not prepare the transfer area: {e}"))?;
    create_private_dir(&dir).map_err(|e| format!("could not prepare the transfer area: {e}"))?;
    sweep_old(&dir);
    check_transfer_room(&dir)?;
    let out = outgoing_path(root, peer_id, &transfer_id)?;
    let out_arg = out.to_string_lossy().to_string();
    match base {
        Some(base) => {
            if !is_commit_id(base) {
                return Err("base must be a full commit id".into());
            }
            if !git_ok(&repo, &["cat-file", "-e", &format!("{base}^{{commit}}")]) {
                return Err("base is not a commit on this device".into());
            }
            if base == head {
                return Err("no new commits since base".into());
            }
            if !git_ok(&repo, &["merge-base", "--is-ancestor", base, &head]) {
                return Err("base is not part of that branch's history".into());
            }
            let exclude = format!("^{base}");
            git(&repo, &["bundle", "create", "--quiet", &out_arg, &full_ref, &exclude])?;
        }
        None => {
            git(&repo, &["bundle", "create", "--quiet", &out_arg, &full_ref])?;
        }
    }
    let size = std::fs::metadata(&out).map(|m| m.len()).map_err(|e| e.to_string())?;
    if size > PEER_GIT_MAX_BUNDLE_BYTES {
        let _ = std::fs::remove_file(&out);
        return Err("bundle is too large to send; send fewer commits".into());
    }
    Ok(PeerGitBundleReply { transfer_id, size, head, ref_name: full_ref })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_worktree_holding_a_live_chat_or_build_folder_is_in_use() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("peer-wt");
        let sub = wt.join("crates/engine");
        std::fs::create_dir_all(&sub).unwrap();
        let other = dir.path().join("elsewhere");
        std::fs::create_dir_all(&other).unwrap();
        assert!(holds_any(&wt, std::slice::from_ref(&wt)), "a chat at the worktree root");
        assert!(holds_any(&wt, &[other.clone(), sub]), "a build job in a subfolder");
        assert!(!holds_any(&wt, &[other, dir.path().to_path_buf()]), "a parent or sibling folder does not hold it");
        assert!(!holds_any(&wt, &[]));
    }

    fn run(dir: &Path, args: &[&str]) -> String {
        let output = mast_harness::git_command()
            .args(["-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn repo_with_commit(dir: &Path) {
        run(dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        run(dir, &["add", "."]);
        run(dir, &["commit", "-q", "-m", "one"]);
    }

    fn upload(root: &Path, peer: &str, transfer: &str, bundle: &Path) -> u64 {
        let bytes = std::fs::read(bundle).unwrap();
        let mut offset = 0u64;
        for chunk in bytes.chunks(PEER_GIT_CHUNK_BYTES) {
            offset = put_chunk(root, peer, transfer, offset, chunk).unwrap();
        }
        bytes.len() as u64
    }

    #[test]
    fn branch_names_are_plain() {
        for ok in ["feature", "feature/x", "a.b-c_d", "release/1.2"] {
            assert!(valid_branch(ok), "{ok}");
        }
        for bad in ["", "-x", "/x", "x/", ".x", "x.", "a..b", "a//b", "a b", "a~b", "a^b", "a:b", "a@{1}", "x.lock", "a/.b", "refs/../x", "a\\b"] {
            assert!(!valid_branch(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_chunk_is_appended_once_replayed_safely_and_a_gap_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("transfers");
        assert_eq!(put_chunk(&root, "peer-one", "transfer-1", 0, b"abcd").unwrap(), 4);
        assert_eq!(put_chunk(&root, "peer-one", "transfer-1", 0, b"abcd").unwrap(), 4, "a retried chunk changes nothing");
        assert_eq!(put_chunk(&root, "peer-one", "transfer-1", 4, b"ef").unwrap(), 6);
        assert!(put_chunk(&root, "peer-one", "transfer-1", 9, b"x").unwrap_err().contains("expected offset 6"));
        assert!(put_chunk(&root, "peer-one", "../escape-1", 0, b"x").is_err(), "a transfer id cannot name a path");
        assert_eq!(put_chunk(&root, "peer-two", "transfer-1", 0, b"zz").unwrap(), 2, "peers do not share transfers");
    }

    #[test]
    fn a_bundle_becomes_a_peer_branch_and_worktree_and_applying_twice_is_the_same() {
        let sender = tempfile::tempdir().unwrap();
        repo_with_commit(sender.path());
        run(sender.path(), &["checkout", "-q", "-b", "feature/x"]);
        std::fs::write(sender.path().join("b.txt"), "two\n").unwrap();
        run(sender.path(), &["add", "."]);
        run(sender.path(), &["commit", "-q", "-m", "two"]);
        let bundle = sender.path().join("out.bundle");
        run(sender.path(), &["bundle", "create", "-q", bundle.to_str().unwrap(), "refs/heads/feature/x"]);

        let receiver = tempfile::tempdir().unwrap();
        let repo = receiver.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        repo_with_commit(&repo);
        let root = receiver.path().join("transfers");
        let size = upload(&root, "peer-one", "transfer-1", &bundle);

        let first = apply_bundle(&root, "peer-one", &repo, "transfer-1", "feature/x", size, Some(&[])).unwrap();
        assert_eq!(first.peer_branch, "peer/peerone/feature/x");
        assert_eq!(first.head, run(sender.path(), &["rev-parse", "HEAD"]));
        assert!(Path::new(&first.worktree_path).join("b.txt").exists(), "the worktree holds the sent commit");
        assert_eq!(run(Path::new(&first.worktree_path), &["rev-parse", "--abbrev-ref", "HEAD"]), "peer/peerone/feature/x");
        assert_eq!(run(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]), "main", "the Space's own checkout is untouched");
        assert!(run(&repo, &["for-each-ref", "refs/peer-incoming"]).is_empty(), "the staging ref is gone");

        let again = apply_bundle(&root, "peer-one", &repo, "transfer-1", "feature/x", size, Some(&[])).unwrap();
        assert_eq!((again.head, again.worktree_path), (first.head, first.worktree_path));
    }

    #[test]
    fn a_resend_fast_forwards_a_clean_worktree_and_refuses_a_dirty_or_diverged_one() {
        let sender = tempfile::tempdir().unwrap();
        repo_with_commit(sender.path());
        run(sender.path(), &["checkout", "-q", "-b", "work"]);
        let receiver = tempfile::tempdir().unwrap();
        let repo = receiver.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        repo_with_commit(&repo);
        let root = receiver.path().join("transfers");
        let send = |transfer: &str| {
            let bundle = sender.path().join(format!("{transfer}.bundle"));
            run(sender.path(), &["bundle", "create", "-q", bundle.to_str().unwrap(), "refs/heads/work"]);
            let size = upload(&root, "peer-one", transfer, &bundle);
            apply_bundle(&root, "peer-one", &repo, transfer, "work", size, Some(&[]))
        };
        let first = send("transfer-1").unwrap();

        std::fs::write(sender.path().join("c.txt"), "three\n").unwrap();
        run(sender.path(), &["add", "."]);
        run(sender.path(), &["commit", "-q", "-m", "three"]);
        let second = send("transfer-2").unwrap();
        assert_eq!(second.worktree_path, first.worktree_path);
        assert!(Path::new(&second.worktree_path).join("c.txt").exists());

        // The worker commits in the worktree; the sender amends its own history.
        let worktree = PathBuf::from(&second.worktree_path);
        std::fs::write(worktree.join("w.txt"), "worker\n").unwrap();
        run(&worktree, &["add", "."]);
        run(&worktree, &["commit", "-q", "-m", "worker"]);
        std::fs::write(sender.path().join("d.txt"), "four\n").unwrap();
        run(sender.path(), &["add", "."]);
        run(sender.path(), &["commit", "-q", "-m", "four"]);
        let diverged = send("transfer-3").unwrap_err();
        assert!(diverged.contains("has commits the bundle does not contain"), "{diverged}");
        assert!(worktree.join("w.txt").exists(), "the worker's commit is not lost");
    }

    #[test]
    fn a_bundle_with_any_other_ref_or_a_wrong_size_is_refused_and_writes_nothing() {
        let sender = tempfile::tempdir().unwrap();
        repo_with_commit(sender.path());
        run(sender.path(), &["branch", "other"]);
        let receiver = tempfile::tempdir().unwrap();
        let repo = receiver.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        repo_with_commit(&repo);
        let root = receiver.path().join("transfers");

        let two = sender.path().join("two.bundle");
        run(sender.path(), &["bundle", "create", "-q", two.to_str().unwrap(), "refs/heads/main", "refs/heads/other"]);
        let size = upload(&root, "peer-one", "transfer-1", &two);
        assert!(apply_bundle(&root, "peer-one", &repo, "transfer-1", "main", size, Some(&[])).unwrap_err().contains("exactly"));

        let one = sender.path().join("one.bundle");
        run(sender.path(), &["bundle", "create", "-q", one.to_str().unwrap(), "refs/heads/main"]);
        let size = upload(&root, "peer-one", "transfer-2", &one);
        assert!(apply_bundle(&root, "peer-one", &repo, "transfer-2", "other", size, Some(&[])).unwrap_err().contains("exactly"), "a ref under another name");
        assert!(apply_bundle(&root, "peer-one", &repo, "transfer-2", "main", size + 1, Some(&[])).unwrap_err().contains("expected"));
        assert!(apply_bundle(&root, "peer-one", &repo, "transfer-2", "../main", size, Some(&[])).is_err());
        assert!(apply_bundle(&root, "peer-two", &repo, "transfer-2", "main", size, Some(&[])).is_err(), "another peer cannot apply this peer's upload");

        assert_eq!(run(&repo, &["branch", "--list", "peer/*"]), "", "no peer branch was written");
        assert_eq!(run(&repo, &["worktree", "list", "--porcelain"]).matches("worktree ").count(), 1);
    }

    #[test]
    fn only_a_branch_the_peer_sent_can_be_bundled_back_from_its_base() {
        let sender = tempfile::tempdir().unwrap();
        repo_with_commit(sender.path());
        run(sender.path(), &["checkout", "-q", "-b", "work"]);
        let receiver = tempfile::tempdir().unwrap();
        let repo = receiver.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        repo_with_commit(&repo);
        let root = receiver.path().join("transfers");
        let bundle = sender.path().join("out.bundle");
        run(sender.path(), &["bundle", "create", "-q", bundle.to_str().unwrap(), "refs/heads/work"]);
        let size = upload(&root, "peer-one", "transfer-1", &bundle);
        let applied = apply_bundle(&root, "peer-one", &repo, "transfer-1", "work", size, Some(&[])).unwrap();

        assert!(make_bundle(&root, "peer-one", &repo, "main", None).unwrap_err().contains("no branch main"), "the Space's own branches are not reachable");
        assert!(make_bundle(&root, "peer-two", &repo, "work", None).unwrap_err().contains("no branch work"), "another peer's branch is not reachable");
        assert!(make_bundle(&root, "peer-one", &repo, "work", Some("main")).unwrap_err().contains("full commit id"));
        assert!(make_bundle(&root, "peer-one", &repo, "work", Some(&applied.head)).unwrap_err().contains("no new commits"));

        let worktree = PathBuf::from(&applied.worktree_path);
        std::fs::write(worktree.join("w.txt"), "worker\n").unwrap();
        run(&worktree, &["add", "."]);
        run(&worktree, &["commit", "-q", "-m", "worker"]);
        let reply = make_bundle(&root, "peer-one", &repo, "work", Some(&applied.head)).unwrap();
        assert_eq!(reply.ref_name, "refs/heads/peer/peerone/work");
        assert_eq!(reply.head, run(&worktree, &["rev-parse", "HEAD"]));
        let mut offset = 0;
        let mut bytes = Vec::new();
        loop {
            let (chunk, eof) = read_chunk(&root, "peer-one", &reply.transfer_id, offset).unwrap();
            offset += chunk.len() as u64;
            bytes.extend(chunk);
            if eof {
                break;
            }
        }
        assert_eq!(bytes.len() as u64, reply.size);
        assert!(read_chunk(&root, "peer-two", &reply.transfer_id, 0).is_err(), "another peer cannot read this bundle");
    }
    #[test]
    fn a_base_must_be_part_of_the_peer_branch_and_a_peer_may_only_start_chats_where_it_was_sent() {
        let sender = tempfile::tempdir().unwrap();
        repo_with_commit(sender.path());
        run(sender.path(), &["checkout", "-q", "-b", "work"]);
        let receiver = tempfile::tempdir().unwrap();
        let repo = receiver.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        repo_with_commit(&repo);
        // A commit on the device that is no part of what the peer sent.
        run(&repo, &["checkout", "-q", "-b", "private"]);
        std::fs::write(repo.join("secret.txt"), "secret\n").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-q", "-m", "secret"]);
        let secret = run(&repo, &["rev-parse", "HEAD"]);
        run(&repo, &["checkout", "-q", "main"]);

        let root = receiver.path().join("transfers");
        let bundle = sender.path().join("out.bundle");
        run(sender.path(), &["bundle", "create", "-q", bundle.to_str().unwrap(), "refs/heads/work"]);
        let size = upload(&root, "peer-one", "transfer-1", &bundle);
        let applied = apply_bundle(&root, "peer-one", &repo, "transfer-1", "work", size, Some(&[])).unwrap();
        let worktree = PathBuf::from(&applied.worktree_path);
        std::fs::write(worktree.join("w.txt"), "worker\n").unwrap();
        run(&worktree, &["add", "."]);
        run(&worktree, &["commit", "-q", "-m", "worker"]);
        assert!(make_bundle(&root, "peer-one", &repo, "work", Some(&secret)).unwrap_err().contains("not part of that branch"));

        assert!(cwd_allowed(&repo, "peer-one", &repo), "the Space's own folder");
        assert!(cwd_allowed(&repo, "peer-one", &worktree), "a worktree it sent");
        std::fs::create_dir(worktree.join("sub")).unwrap();
        assert!(cwd_allowed(&repo, "peer-one", &worktree.join("sub")));
        assert!(!cwd_allowed(&repo, "peer-two", &worktree), "not another peer's worktree");
        assert!(!cwd_allowed(&repo, "peer-one", receiver.path()), "not the folder around the Space");
        assert!(!cwd_allowed(&repo, "peer-one", Path::new("/")));
        assert!(!cwd_allowed(&repo, "peer-one", Path::new("relative/path")));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(receiver.path(), worktree.join("escape")).unwrap();
            assert!(!cwd_allowed(&repo, "peer-one", &worktree.join("escape")), "a link out of the worktree");
        }
    }

    #[test]
    fn a_peer_cannot_hold_more_than_a_few_bundles_or_branches() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("transfers");
        for n in 0..MAX_TRANSFER_FILES {
            put_chunk(&root, "peer-one", &format!("transfer-{n:02}"), 0, b"x").unwrap();
        }
        assert!(put_chunk(&root, "peer-one", "transfer-extra", 0, b"x").unwrap_err().contains("already"));
        assert_eq!(put_chunk(&root, "peer-one", "transfer-00", 1, b"y").unwrap(), 2, "a transfer already under way continues");
        assert_eq!(put_chunk(&root, "peer-two", "transfer-extra", 0, b"x").unwrap(), 1, "the limit is per peer");
    }

    #[test]
    fn the_worktree_limit_ages_and_trash_grace_come_from_settings_with_safe_defaults() {
        let default = PeerWorktreePolicy::default();
        assert_eq!(default.limit, 32);
        assert_eq!(default.idle_days(), 7);
        assert_eq!(default.merged_age, Duration::from_secs(24 * HOUR));
        assert_eq!(default.trash_age, Duration::from_secs(24 * HOUR));
        assert_eq!(PeerWorktreePolicy::from_values(None, None, None, None), default);
        let set = PeerWorktreePolicy::from_values(Some("64"), Some(" 3 "), Some("6"), Some("2"));
        assert_eq!((set.limit, set.idle_days(), set.merged_age, set.trash_age), (64, 3, Duration::from_secs(6 * HOUR), Duration::from_secs(2 * HOUR)));
        let bad = PeerWorktreePolicy::from_values(Some("0"), Some("soon"), Some("-1"), Some("1.5"));
        assert_eq!(bad, default, "a zero limit or an unreadable number keeps the default");
    }

    const NO_PROC: fn(&Path) -> Option<bool> = |_| None;
    const NEVER: fn(&Path) -> bool = |_| false;

    /// Send `branch` from `sender` and apply it with `policy` as if at `now`.
    #[allow(clippy::too_many_arguments)]
    fn send(
        sender: &Path,
        root: &Path,
        repo: &Path,
        branch: &str,
        policy: &PeerWorktreePolicy,
        now: SystemTime,
        busy: &dyn Fn(&Path) -> bool,
        process: &dyn Fn(&Path) -> Option<bool>,
    ) -> Result<PeerGitApplyReply, String> {
        let bundle = sender.join(format!("{}.bundle", branch.replace('/', "-")));
        let _ = std::fs::remove_file(&bundle);
        run(sender, &["bundle", "create", "-q", bundle.to_str().unwrap(), &format!("refs/heads/{branch}")]);
        let transfer = format!("transfer-{}-{}", branch.replace('/', "-"), unix_secs(now));
        let size = std::fs::metadata(&bundle).unwrap().len();
        let _ = std::fs::remove_file(incoming_path(root, "peer-one", &transfer).unwrap());
        upload(root, "peer-one", &transfer, &bundle);
        apply_bundle_with(root, "peer-one", repo, &transfer, branch, size, policy, now, busy, process)
    }

    /// A receiving repo and a sender cloned from it, with one unmerged commit
    /// on each named branch.
    fn peer_fixture(branches: &[&str]) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let receiver = tempfile::tempdir().unwrap();
        let repo = receiver.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        repo_with_commit(&repo);
        let sender = receiver.path().join("sender");
        run(receiver.path(), &["clone", "-q", repo.to_str().unwrap(), sender.to_str().unwrap()]);
        for name in branches {
            run(&sender, &["checkout", "-q", "-b", name, "main"]);
            std::fs::write(sender.join(format!("{name}.txt")), "x\n").unwrap();
            run(&sender, &["add", "."]);
            run(&sender, &["commit", "-q", "-m", name]);
        }
        let root = receiver.path().join("transfers");
        (receiver, repo, sender, root)
    }

    fn trash_entries(repo: &Path) -> Vec<PathBuf> {
        let trash = trash_dir(repo, "peerone").unwrap();
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&trash).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default();
        entries.sort();
        entries
    }

    fn has_ref(repo: &Path, name: &str) -> bool {
        git_ok(repo, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{name}")])
    }

    #[test]
    fn a_merged_worktree_goes_to_the_trash_a_day_after_its_merge_and_is_deleted_a_day_later() {
        let (_dir, repo, sender, root) = peer_fixture(&["feat", "x", "y", "z", "w"]);
        let policy = PeerWorktreePolicy::default();
        let start = SystemTime::now();
        let hours = |h: u64| start + Duration::from_secs(h * HOUR);
        let feat = send(&sender, &root, &repo, "feat", &policy, start, &NEVER, &NO_PROC).unwrap();
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        std::fs::write(repo.join(".git/info/exclude"), "build.out\n").unwrap();
        std::fs::write(Path::new(&feat.worktree_path).join("build.out"), "ignored output\n").unwrap();
        // The branch lands on main with a merge commit, now.
        run(&repo, &["merge", "-q", "--no-ff", "-m", "merge feat", "peer/peerone/feat"]);

        // Below the limit and with no /proc: 23 hours after the merge it stays.
        send(&sender, &root, &repo, "x", &policy, hours(23), &NEVER, &NO_PROC).unwrap();
        assert!(Path::new(&feat.worktree_path).exists(), "merged for less than a day");
        // 25 hours after: moved to the trash on an apply of another branch, ignored files and all.
        send(&sender, &root, &repo, "y", &policy, hours(25), &NEVER, &NO_PROC).unwrap();
        assert!(!Path::new(&feat.worktree_path).exists(), "merged for more than a day");
        let entries = trash_entries(&repo);
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(std::fs::read_to_string(entries[0].join("build.out")).unwrap(), "ignored output\n");
        assert!(has_ref(&repo, "peer/peerone/feat"), "the branch stays while its worktree is in the trash");

        // 23 hours in the trash it stays; 25 hours in, it and its merged branch are deleted.
        send(&sender, &root, &repo, "z", &policy, hours(48), &NEVER, &NO_PROC).unwrap();
        assert!(entries[0].exists());
        send(&sender, &root, &repo, "w", &policy, hours(50), &NEVER, &NO_PROC).unwrap();
        assert!(!entries[0].exists(), "purged after the grace period");
        assert!(!has_ref(&repo, "peer/peerone/feat"), "its merged branch went with it");
        assert!(has_ref(&repo, "peer/peerone/x"), "unmerged branches are untouched");
    }

    #[test]
    fn a_merged_worktree_with_changes_in_use_or_being_sent_stays_out_of_the_trash() {
        let (_dir, repo, sender, root) = peer_fixture(&["dirty", "busy", "resent", "x"]);
        let policy = PeerWorktreePolicy::default();
        let start = SystemTime::now();
        let later = start + Duration::from_secs(30 * HOUR);
        let dirty = send(&sender, &root, &repo, "dirty", &policy, start, &NEVER, &NO_PROC).unwrap();
        let busy = send(&sender, &root, &repo, "busy", &policy, start, &NEVER, &NO_PROC).unwrap();
        let resent = send(&sender, &root, &repo, "resent", &policy, start, &NEVER, &NO_PROC).unwrap();
        for name in ["dirty", "busy", "resent"] {
            run(&repo, &["merge", "-q", "--no-ff", "-m", name, &format!("peer/peerone/{name}")]);
        }
        std::fs::write(Path::new(&dirty.worktree_path).join("notes.txt"), "draft\n").unwrap();
        let busy_path = PathBuf::from(&busy.worktree_path);
        let in_use = |p: &Path| p == busy_path;
        send(&sender, &root, &repo, "resent", &policy, later, &in_use, &NO_PROC).unwrap();
        assert!(Path::new(&resent.worktree_path).exists(), "the branch being sent is not retired under it");
        assert!(Path::new(&dirty.worktree_path).join("notes.txt").exists(), "untracked work keeps it");
        assert!(busy_path.exists(), "a live chat or build keeps it");
        assert!(trash_entries(&repo).is_empty());
        // The next apply of another branch retires it like any other.
        send(&sender, &root, &repo, "x", &policy, later, &in_use, &NO_PROC).unwrap();
        assert!(!Path::new(&resent.worktree_path).exists());
        assert_eq!(trash_entries(&repo).len(), 1);
    }

    #[test]
    fn a_full_peer_moves_merged_and_idle_worktrees_to_the_trash_and_keeps_changed_busy_and_recent_ones() {
        let (_dir, repo, sender, root) = peer_fixture(&["b", "c", "d"]);
        // `merged` holds nothing main lacks.
        run(&sender, &["branch", "merged", "main"]);
        let policy = PeerWorktreePolicy { limit: 2, ..PeerWorktreePolicy::default() };
        let real_now = SystemTime::now();
        let in_two_hours = real_now + Duration::from_secs(2 * HOUR);
        let in_a_month = real_now + Duration::from_secs(30 * DAY);

        let merged = send(&sender, &root, &repo, "merged", &policy, real_now, &NEVER, &NO_PROC).unwrap();
        let b = send(&sender, &root, &repo, "b", &policy, real_now, &NEVER, &NO_PROC).unwrap();

        // At the limit, a merged worktree used in the last hour still counts: refused, naming the candidates.
        let refused = send(&sender, &root, &repo, "c", &policy, real_now, &NEVER, &NO_PROC).unwrap_err();
        assert!(refused.contains("2 worktrees") && refused.contains("limit 2"), "{refused}");
        assert!(refused.contains("used in the last hour") && refused.contains(&merged.worktree_path), "{refused}");
        assert!(refused.contains("git worktree remove") && refused.contains("MAST_PEER_WORKTREE_LIMIT"), "{refused}");

        // Two hours on, the merged one goes to the trash; the unmerged, recently used one stays.
        let c = send(&sender, &root, &repo, "c", &policy, in_two_hours, &NEVER, &NO_PROC).unwrap();
        assert!(!Path::new(&merged.worktree_path).exists(), "the merged worktree was retired");
        assert_eq!(trash_entries(&repo).len(), 1);
        assert!(Path::new(&b.worktree_path).exists(), "an unmerged worktree used recently stays");

        // A month on: `b` has untracked work and `c` is in use, so neither goes.
        std::fs::write(Path::new(&b.worktree_path).join("scratch.txt"), "wip\n").unwrap();
        let c_path = PathBuf::from(&c.worktree_path);
        let busy_c = |p: &Path| p == c_path;
        let refused = send(&sender, &root, &repo, "d", &policy, in_a_month, &busy_c, &NO_PROC).unwrap_err();
        assert!(refused.contains("uncommitted changes or untracked files") && refused.contains("a live chat, a waiting or running build job, or a process uses it"), "{refused}");
        assert!(Path::new(&b.worktree_path).join("scratch.txt").exists() && c_path.exists());
        assert!(trash_entries(&repo).is_empty(), "the month-old trash entry was purged");
        assert!(!has_ref(&repo, "peer/peerone/merged"), "with its merged branch");

        // Once `c` is idle and free, it goes to the trash; its unmerged branch is kept.
        let d = send(&sender, &root, &repo, "d", &policy, in_a_month, &NEVER, &NO_PROC).unwrap();
        assert!(Path::new(&d.worktree_path).exists() && !c_path.exists());
        assert!(has_ref(&repo, "peer/peerone/c"), "an unmerged branch is kept");
        assert!(Path::new(&b.worktree_path).join("scratch.txt").exists(), "the changed worktree is untouched");

        // Eight days on, `c`'s trash entry is past its grace and purged; sending `c` again checks
        // its kept branch out afresh, making room by retiring idle `d`.
        let again = send(&sender, &root, &repo, "c", &policy, in_a_month + Duration::from_secs(8 * DAY), &NEVER, &NO_PROC).unwrap();
        assert_eq!(again.worktree_path, c.worktree_path);
        assert!(Path::new(&again.worktree_path).join("c.txt").exists());
        assert!(!Path::new(&d.worktree_path).exists());
    }

    /// F2, F4 and F8: whatever the survey missed (a file written after it,
    /// ignored files, a misread last use), a retired worktree loses nothing,
    /// and sending its branch again puts it back where it was.
    #[test]
    fn resending_a_retired_branch_brings_its_worktree_back_with_every_file() {
        let (_dir, repo, sender, root) = peer_fixture(&["feat", "other"]);
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        std::fs::write(repo.join(".git/info/exclude"), "secret.env\n").unwrap();
        // status.showUntrackedFiles=no must not change what is kept or moved.
        run(&repo, &["config", "status.showUntrackedFiles", "no"]);
        let policy = PeerWorktreePolicy { limit: 1, ..PeerWorktreePolicy::default() };
        let start = SystemTime::now();
        let feat = send(&sender, &root, &repo, "feat", &policy, start, &NEVER, &NO_PROC).unwrap();
        let feat_path = PathBuf::from(&feat.worktree_path);
        std::fs::write(feat_path.join("secret.env"), "TOKEN=local\n").unwrap();

        // The survey sees it clean; then a file appears in a subfolder before the move.
        let later = start + Duration::from_secs(8 * DAY);
        let owned = vec![(feat_path.clone(), "refs/heads/peer/peerone/feat".to_owned())];
        let survey = survey_peer_worktrees(&repo, &owned, &policy, later, &NEVER);
        assert!(survey[0].keep.is_none(), "{:?}", survey[0].keep);
        std::fs::create_dir_all(feat_path.join("deep")).unwrap();
        std::fs::write(feat_path.join("deep/notes.txt"), "draft\n").unwrap();
        let moved = retire_candidates(&repo, &trash_dir(&repo, "peerone").unwrap(), &survey, later);
        assert_eq!(moved.len(), 1);
        assert!(!feat_path.exists());
        assert_eq!(std::fs::read_to_string(moved[0].join("deep/notes.txt")).unwrap(), "draft\n", "the late file moved with it");
        assert_eq!(std::fs::read_to_string(moved[0].join("secret.env")).unwrap(), "TOKEN=local\n", "so did the ignored file");

        // `other` takes the free place; sending `feat` again retires idle `other` and restores `feat`.
        let other = send(&sender, &root, &repo, "other", &policy, later, &NEVER, &NO_PROC).unwrap();
        // Two hours on (within the trash grace), `other` is idle by this test's clock.
        let back = send(&sender, &root, &repo, "feat", &policy, later + Duration::from_secs(2 * HOUR), &NEVER, &NO_PROC).unwrap();
        assert_eq!(back.worktree_path, feat.worktree_path, "restored where it was");
        assert_eq!(std::fs::read_to_string(feat_path.join("deep/notes.txt")).unwrap(), "draft\n");
        assert_eq!(std::fs::read_to_string(feat_path.join("secret.env")).unwrap(), "TOKEN=local\n");
        assert!(!moved[0].exists(), "the trash entry became the worktree again");
        assert!(!Path::new(&other.worktree_path).exists(), "`other` made room");
    }

    /// F1, F3, F5 and F6: a chat bound, or a build queued, in a worktree after
    /// the in-use list was read is not on the list. The worktree is retired,
    /// but nothing is lost: the chat finds its folder gone, cannot start in the
    /// trash, and sending the branch again brings the folder back.
    #[test]
    fn a_worktree_bound_after_the_in_use_list_was_read_is_retired_without_loss_and_restored() {
        let (_dir, repo, sender, root) = peer_fixture(&["bound", "next"]);
        let policy = PeerWorktreePolicy { limit: 1, ..PeerWorktreePolicy::default() };
        let start = SystemTime::now();
        let bound = send(&sender, &root, &repo, "bound", &policy, start, &NEVER, &NO_PROC).unwrap();
        let bound_path = PathBuf::from(&bound.worktree_path);
        // A build writes its output and a chat its notes; the in-use list read earlier holds neither.
        std::fs::write(bound_path.join("bound.txt"), "x\nchanged by the build\n").unwrap();
        run(&bound_path, &["commit", "-q", "-am", "work in the bound worktree"]);
        let stale: Vec<PathBuf> = Vec::new();
        let busy = |p: &Path| holds_any(p, &stale);
        let later = start + Duration::from_secs(8 * DAY);
        send(&sender, &root, &repo, "next", &policy, later, &busy, &NO_PROC).unwrap();
        assert!(!bound_path.exists(), "the stale list let it go to the trash");
        let entry = trash_entries(&repo).pop().unwrap();
        assert!(!cwd_allowed(&repo, "peer-one", &entry), "no chat starts in the trash");
        assert!(has_ref(&repo, "peer/peerone/bound"), "its commits are on its branch");

        // The sender lacks the device's commit, so a resend is refused as diverged and the
        // worktree stays in the trash; once the sender fetches it, the resend restores it.
        let refused = send(&sender, &root, &repo, "bound", &policy, later + Duration::from_secs(HOUR), &NEVER, &NO_PROC).unwrap_err();
        assert!(refused.contains("has commits the bundle does not contain"), "{refused}");
        assert!(entry.join("bound.txt").exists());
        run(&sender, &["fetch", "-q", repo.to_str().unwrap(), "refs/heads/peer/peerone/bound:refs/heads/bound"]);
        let back = send(&sender, &root, &repo, "bound", &policy, later + Duration::from_secs(2 * HOUR), &NEVER, &NO_PROC).unwrap();
        assert_eq!(back.worktree_path, bound.worktree_path);
        assert_eq!(std::fs::read_to_string(bound_path.join("bound.txt")).unwrap(), "x\nchanged by the build\n");
    }

    /// F4 (a writer that never registered) and F7 (no /proc): a process inside
    /// a retired worktree keeps working and its files survive; the purge keeps
    /// an entry it can see in use or with new files, and without /proc goes by
    /// age alone.
    #[cfg(unix)]
    #[test]
    fn a_process_in_a_retired_worktree_keeps_its_files_and_the_purge_waits_for_it() {
        let (_dir, repo, sender, root) = peer_fixture(&["feat"]);
        let policy = PeerWorktreePolicy::default();
        let start = SystemTime::now();
        let feat = send(&sender, &root, &repo, "feat", &policy, start, &NEVER, &NO_PROC).unwrap();
        let feat_path = PathBuf::from(&feat.worktree_path);
        let mut writer = mast_harness::command("sh");
        writer.args(["-c", "sleep 2; echo late > late.txt; git status --porcelain > status.txt"]).current_dir(&feat_path);
        let mut child = writer.spawn().unwrap();
        let trash = trash_dir(&repo, "peerone").unwrap();
        let entry = retire(&repo, &feat_path, &trash, start).unwrap();
        assert!(child.wait().unwrap().success(), "the process kept working after the move");
        assert_eq!(std::fs::read_to_string(entry.join("late.txt")).unwrap(), "late\n", "its write landed in the trash entry");
        assert!(std::fs::read_to_string(entry.join("status.txt")).unwrap().contains("late.txt"), "git still works there");

        let after_grace = start + Duration::from_secs(25 * HOUR);
        purge_trash(&repo, "peerone", &trash, &policy, after_grace, &|_: &Path| Some(true));
        assert!(entry.exists(), "kept while a process is seen in it");
        purge_trash(&repo, "peerone", &trash, &policy, after_grace, &|_: &Path| Some(false));
        assert!(entry.join("late.txt").exists(), "kept while it has files written after it was retired");
        std::fs::remove_file(entry.join("late.txt")).unwrap();
        std::fs::remove_file(entry.join("status.txt")).unwrap();
        purge_trash(&repo, "peerone", &trash, &policy, start + Duration::from_secs(23 * HOUR), &NO_PROC);
        assert!(entry.exists(), "kept inside the grace period");
        purge_trash(&repo, "peerone", &trash, &policy, after_grace, &NO_PROC);
        assert!(!entry.exists(), "without /proc, age alone decides");
        assert!(has_ref(&repo, "peer/peerone/feat"), "an unmerged branch is kept");
    }

    #[test]
    fn a_merged_branch_that_moved_in_the_trash_is_kept_by_the_purge() {
        let (_dir, repo, sender, root) = peer_fixture(&["moving", "still"]);
        let policy = PeerWorktreePolicy::default();
        let start = SystemTime::now();
        let trash = trash_dir(&repo, "peerone").unwrap();
        let mut entries = Vec::new();
        for name in ["moving", "still"] {
            let sent = send(&sender, &root, &repo, name, &policy, start, &NEVER, &NO_PROC).unwrap();
            run(&repo, &["merge", "-q", "--no-ff", "-m", name, &format!("peer/peerone/{name}")]);
            entries.push(retire(&repo, Path::new(&sent.worktree_path), &trash, start).unwrap());
        }
        // New, unmerged work is committed in one trash entry before the purge.
        std::fs::write(entries[0].join("new.txt"), "x\n").unwrap();
        run(&entries[0], &["add", "."]);
        run(&entries[0], &["commit", "-q", "-m", "new"]);
        purge_trash(&repo, "peerone", &trash, &policy, start + Duration::from_secs(25 * HOUR), &NO_PROC);
        assert!(entries.iter().all(|e| !e.exists()));
        assert!(has_ref(&repo, "peer/peerone/moving"), "the moved branch is kept");
        assert!(!has_ref(&repo, "peer/peerone/still"), "the unmoved merged branch goes");
    }

    #[test]
    fn a_worktree_that_cannot_be_moved_to_the_trash_is_kept_and_the_send_refused() {
        let (_dir, repo, sender, root) = peer_fixture(&["old", "new"]);
        let policy = PeerWorktreePolicy { limit: 1, ..PeerWorktreePolicy::default() };
        let start = SystemTime::now();
        let later = start + Duration::from_secs(8 * DAY);
        let old = send(&sender, &root, &repo, "old", &policy, start, &NEVER, &NO_PROC).unwrap();
        // Something already sits where the move would go.
        let name = Path::new(&old.worktree_path).file_name().unwrap().to_string_lossy().into_owned();
        let blocker = trash_dir(&repo, "peerone").unwrap().join(format!("{}-{name}", unix_secs(later)));
        std::fs::create_dir_all(&blocker).unwrap();
        let refused = send(&sender, &root, &repo, "new", &policy, later, &NEVER, &NO_PROC).unwrap_err();
        assert!(refused.contains("could not be moved to the trash"), "{refused}");
        assert!(Path::new(&old.worktree_path).join("old.txt").exists(), "the worktree is untouched");
    }

    #[test]
    fn a_command_that_outlives_its_limit_is_killed_with_what_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("grandchild-ran");
        // The shell starts a grandchild that would write the marker after the limit.
        let mut command = mast_harness::command("sh");
        command.args(["-c", &format!("(sleep 1; touch {}) & sleep 30", marker.display())]);
        let started = Instant::now();
        let outcome = run_bounded(command, Duration::from_millis(200)).unwrap();
        assert!(matches!(outcome, Bounded::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(10), "returned at the limit, not when the command ended");
        std::thread::sleep(Duration::from_millis(1500));
        assert!(!marker.exists(), "the whole process group was stopped");

        let mut quick = mast_harness::command("sh");
        quick.args(["-c", "echo out; echo err >&2; exit 3"]);
        let Bounded::Done(output) = run_bounded(quick, Duration::from_secs(30)).unwrap() else { panic!("finished") };
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "out");
        assert_eq!(String::from_utf8_lossy(&output.stderr).trim(), "err");
    }

    #[test]
    fn a_job_that_used_its_budget_runs_no_more_git_but_clean_up_still_can() {
        let dir = tempfile::tempdir().unwrap();
        repo_with_commit(dir.path());
        assert!(git(dir.path(), &["rev-parse", "HEAD"]).is_ok(), "no budget, no limit but the per-command one");
        {
            let _budget = JobBudget::start(Duration::ZERO);
            assert!(git(dir.path(), &["rev-parse", "HEAD"]).unwrap_err().contains("ran out of time"));
            assert!(!git_ok(dir.path(), &["rev-parse", "HEAD"]));
            assert!(without_job_budget(|| git(dir.path(), &["rev-parse", "HEAD"])).is_ok());
            assert!(git(dir.path(), &["rev-parse", "HEAD"]).is_err(), "the budget is back after clean-up");
        }
        assert!(git(dir.path(), &["rev-parse", "HEAD"]).is_ok(), "the budget ends with the job");
        let _short = JobBudget::start(Duration::from_secs(60));
        assert!(command_limit().unwrap() <= Duration::from_secs(60), "a command never outlives its job");
    }
}
