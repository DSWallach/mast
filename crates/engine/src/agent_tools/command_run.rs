//! `run_command` / `command_status`: a long command hosted by the engine so a
//! worker can end its turn instead of polling. The command writes to a log
//! file and its wrapper shell records the exit code in a sidecar file. The
//! calling Chat is woken once by a queued message whose id derives from the
//! run, and a `.woken` marker written only after delivery (or after a
//! deliberate skip for an archived chat) lets every start-up retry a wake that
//! was lost, without ever sending a second one.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use mast_proto::{HarnessId, LedgerDecider, LedgerDecision, LedgerSource, SandboxLevel};
use mast_proto::agent_tools;
use mast_proto::agent_tools::AgentToolErrorCode;
use mast_proto::peer_link as peer_wire;
use mast_proto::work_outline::derive_id;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{AgentToolError, AgentToolsService, CallContext, lock, parse_args};
use crate::permission_rules::{PermissionRequest, RuleDecision};

const LOG_TAIL_BYTES: u64 = 64 * 1024;
const SUMMARY_TAIL_LINES: usize = 12;
const SUMMARY_MATCH_LINES: usize = 12;
const SUMMARY_LINE_CHARS: usize = 240;
const MAX_COMMAND_CHARS: usize = 8 * 1024;
/// Commands one chat may have running at once.
const MAX_RUNS_PER_CHAT: usize = 4;
/// A log rotates to `<run>.log.old` once it reaches this size, so a run keeps
/// at most about twice this on disk (the newest output, which is what a
/// failure summary reads).
const LOG_SEGMENT_BYTES: u64 = 16 * 1024 * 1024;
/// How long the exit wake waits for the last output to reach the log.
const PUMP_DRAIN_GRACE: Duration = Duration::from_secs(2);
/// A run's files are removed once nothing has touched them for this long,
/// whether or not its wake was delivered.
const RUN_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// How long an orphaned command gets to stop after SIGTERM before SIGKILL.
#[cfg(unix)]
const KILL_GRACE: Duration = Duration::from_secs(2);
/// What a shell records for a command killed by SIGPIPE (128 + 13).
const EXIT_SIGPIPE: i32 = 141;
/// How often, and how far apart, a wake retries a refused send (a Manager
/// hand-off still completing is the usual reason) before the next start.
const SEND_RETRIES: usize = 5;
const SEND_RETRY_DELAY: Duration = Duration::from_secs(2);

/// How long a running command keeps its chat exempt from auto-continue
/// nudges. Its own cap, separate from a declared wait's.
const RUNNING_COMMAND_MUTE_CAP_MINUTES: i64 = 60;

/// A run this process started and has not seen finish.
struct LiveEntry {
    chat_id: String,
    started_ms: i64,
    /// The runs directory it was started in; empty for a test-only entry.
    dir: PathBuf,
}

/// Run ids this process started and has not seen finish, with the chat that
/// started each. Process-wide, because the engine builds more than one
/// service instance; the per-chat cap counts only one runs directory's.
fn live_runs() -> &'static Mutex<HashMap<String, LiveEntry>> {
    static LIVE: OnceLock<Mutex<HashMap<String, LiveEntry>>> = OnceLock::new();
    LIVE.get_or_init(Default::default)
}

/// Keeps a run in the live map until it drops, so the entry goes however the
/// run's thread ends, including a panic.
struct LiveRun(String);

impl LiveRun {
    fn track(run_id: &str, chat_id: &str, started_ms: i64) -> Self {
        Self::track_in(Path::new(""), run_id, chat_id, started_ms)
    }

    fn track_in(dir: &Path, run_id: &str, chat_id: &str, started_ms: i64) -> Self {
        lock(live_runs()).insert(run_id.to_owned(), LiveEntry { chat_id: chat_id.to_owned(), started_ms, dir: dir.to_owned() });
        Self(run_id.to_owned())
    }
}

impl Drop for LiveRun {
    fn drop(&mut self) {
        lock(live_runs()).remove(&self.0);
    }
}

/// Delivers the exit wake while the run still counts as live, so no nudge can
/// slip in between the exit and the wake being queued. The run stops counting
/// as soon as the delivery ends, whether it succeeded, failed or panicked
/// (a failed one is retried at the next start).
fn finish_run(live: LiveRun, deliver: impl FnOnce()) {
    let _live = live;
    deliver();
}

/// Whether `chat_id` has a command running that it is waiting on: its single
/// exit wake is coming, so the chat is waiting rather than stalled. A command
/// silences nudges for at most an hour; a longer one still wakes the chat at
/// its exit, but a chat that stopped waiting for it is no longer exempt.
pub fn chat_has_running_command(chat_id: &str) -> bool {
    chat_has_running_command_at(chat_id, chrono::Utc::now().timestamp_millis())
}

/// [`chat_has_running_command`] at an explicit time.
pub fn chat_has_running_command_at(chat_id: &str, now_ms: i64) -> bool {
    let limit_ms = RUNNING_COMMAND_MUTE_CAP_MINUTES * 60_000;
    lock(live_runs())
        .values()
        .any(|run| run.chat_id == chat_id && now_ms.saturating_sub(run.started_ms) < limit_ms)
}

/// The commands `chat_id` started on this device that are still running, as
/// their run ids and log files.
pub(crate) fn running_commands(device_id: &str, chat_id: &str) -> Vec<(String, PathBuf)> {
    let mut ids: Vec<String> = lock(live_runs()).iter()
        .filter(|(_, run)| run.chat_id == chat_id).map(|(id, _)| id.clone()).collect();
    ids.sort();
    let Ok(dir) = runs_dir(device_id) else {
        return ids.into_iter().map(|id| (id, PathBuf::new())).collect();
    };
    ids.into_iter().map(|id| { let log = RunPaths::new(&dir, &id).log; (id, log) }).collect()
}

/// Marks a command as running for `chat_id` until the guard drops, so tests
/// can exercise the waiting signal without spawning a process.
#[doc(hidden)]
pub fn track_running_command_for_test(chat_id: &str, run_id: &str) -> impl Drop {
    track_running_command_since_for_test(chat_id, run_id, chrono::Utc::now().timestamp_millis())
}

/// [`track_running_command_for_test`] for a command that started at `started_ms`.
#[doc(hidden)]
pub fn track_running_command_since_for_test(chat_id: &str, run_id: &str, started_ms: i64) -> impl Drop {
    LiveRun::track(run_id, chat_id, started_ms)
}

/// Makes "no run record yet, so start it" atomic across concurrent calls.
static START_LOCK: Mutex<()> = Mutex::new(());

#[derive(Default)]
pub(super) struct CommandRuns;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunArgs {
    command: String,
    #[serde(default)]
    cwd: Option<String>,
}

#[derive(Debug, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct RunMeta {
    chat_id: String,
    key: String,
    command: String,
    /// The engine process that started the run; only a dead one's runs are
    /// recovered as interrupted.
    #[serde(default)]
    engine_pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    launch_error: Option<String>,
    #[serde(default)]
    launch_unconfirmed: bool,
}

impl RunMeta {
    fn launch_failure(&self, paths: &RunPaths, live: bool) -> Option<&str> {
        self.launch_error.as_deref().or_else(|| {
            (self.launch_unconfirmed && !live && !paths.pid.exists() && !paths.exit.exists())
                .then_some("the command launch could not be confirmed")
        })
    }
}

fn pid_alive(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else { return false };
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) }
}

/// The runs directory of one engine (scoped by its device id, so profiles and
/// tests never see each other's runs), private to the user.
fn runs_dir(device_id: &str) -> Result<PathBuf, AgentToolError> {
    let dir = run_store_path(device_id);
    let invalid = |e: std::io::Error| AgentToolError::invalid(format!("cannot prepare the runs directory: {e}"));
    std::fs::create_dir_all(&dir).map_err(invalid)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if !is_run_store(&dir) {
            return Err(AgentToolError::invalid("the runs directory is not owned by this user"));
        }
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).map_err(invalid)?;
    }
    Ok(dir)
}

fn run_store_path(device_id: &str) -> PathBuf {
    std::env::temp_dir().join(format!("mast-command-runs-{device_id}"))
}

fn is_run_store(dir: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(dir) else { return false };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions.
        if meta.uid() != unsafe { libc::geteuid() } {
            return false;
        }
    }
    meta.is_dir()
}

/// Create a private file that must not exist and is never reached through a
/// symlink.
fn create_new(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

#[derive(Clone)]
struct RunPaths {
    log: PathBuf,
    /// The previous segment of a log that rotated.
    log_old: PathBuf,
    exit: PathBuf,
    meta: PathBuf,
    /// The wrapper shell's pid, written once the command has started.
    pid: PathBuf,
    interrupted: PathBuf,
    woken: PathBuf,
}

impl RunPaths {
    fn new(dir: &Path, run_id: &str) -> Self {
        let file = |ext: &str| dir.join(format!("{run_id}.{ext}"));
        Self {
            log: file("log"),
            log_old: file("log.old"),
            exit: file("exit"),
            meta: file("meta"),
            pid: file("pid"),
            interrupted: file("interrupted"),
            woken: file("woken"),
        }
    }

    fn meta(&self) -> Option<RunMeta> {
        serde_json::from_slice(&std::fs::read(&self.meta).ok()?).ok()
    }

    fn write_meta(&self, meta: &RunMeta) -> std::io::Result<()> {
        let scratch = self.meta.with_extension("meta.tmp");
        match std::fs::remove_file(&scratch) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut file = create_new(&scratch)?;
        serde_json::to_writer(&mut file, meta)?;
        file.sync_all()?;
        std::fs::rename(scratch, &self.meta)
    }

    fn spawn(
        &self,
        command: &mut std::process::Command,
        meta: &mut RunMeta,
    ) -> Result<std::process::Child, AgentToolError> {
        command.spawn().map_err(|error| {
            let reason = format!("cannot start the command: {error}");
            if meta.launch_unconfirmed {
                meta.launch_error = Some(reason.clone());
                if let Err(error) = self.write_meta(meta) {
                    tracing::warn!(%error, "could not persist the command launch error");
                }
            } else {
                let _ = std::fs::remove_file(&self.meta);
            }
            AgentToolError::invalid(reason)
        })
    }

    fn exit_code(&self) -> Option<i32> {
        std::fs::read_to_string(&self.exit).ok()?.trim().parse().ok()
    }
}

/// Short failure summary of a finished run: lines that look like failures,
/// then the last lines, each cut to a readable width.
pub(super) fn failure_summary(log: &str) -> String {
    let cut = |line: &str| -> String { line.trim_end().chars().take(SUMMARY_LINE_CHARS).collect() };
    let lines: Vec<&str> = log.lines().collect();
    let interesting = |line: &&&str| {
        let lower = line.to_ascii_lowercase();
        lower.contains("fail") || lower.contains("panicked") || lower.starts_with("error")
    };
    let mut out: Vec<String> = lines.iter().filter(interesting).take(SUMMARY_MATCH_LINES).map(|l| cut(l)).collect();
    if !out.is_empty() {
        out.push("...".to_owned());
    }
    let start = lines.len().saturating_sub(SUMMARY_TAIL_LINES);
    out.extend(lines[start..].iter().map(|l| cut(l)));
    out.join("\n")
}

/// The last `max` bytes of a file (all of it when shorter).
fn tail_bytes(path: &Path, max: u64) -> Vec<u8> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let Ok(mut file) = options.open(path) else {
        return Vec::new();
    };
    let Ok(meta) = file.metadata() else { return Vec::new() };
    if !meta.is_file() || file.seek(SeekFrom::Start(meta.len().saturating_sub(max))).is_err() {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    let _ = file.take(max).read_to_end(&mut bytes);
    bytes
}

/// The end of a run's output. A log that has just rotated is short, so the
/// previous segment completes the tail.
fn read_tail(paths: &RunPaths) -> String {
    let mut bytes = tail_bytes(&paths.log, LOG_TAIL_BYTES);
    let missing = LOG_TAIL_BYTES.saturating_sub(bytes.len() as u64);
    if missing > 0 {
        let mut earlier = tail_bytes(&paths.log_old, missing);
        earlier.append(&mut bytes);
        bytes = earlier;
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Copies a command's output into its log. At `segment_limit` bytes the log
/// moves to `log_old` (replacing the previous one) and a fresh log starts, so
/// a runaway command cannot fill the disk. Always drains the pipe, so the
/// command never blocks on a full pipe, whatever happens to the log.
fn pump_log(mut source: impl Read, log: std::fs::File, paths: &RunPaths, segment_limit: u64) {
    let mut log = Some(log);
    let mut written = 0u64;
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let read = match source.read(&mut buffer) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        if written >= segment_limit {
            let _ = std::fs::rename(&paths.log, &paths.log_old);
            log = create_new(&paths.log).ok();
            written = 0;
        }
        if let Some(file) = log.as_mut() {
            let _ = file.write_all(&buffer[..read]);
        }
        written += read as u64;
    }
}

/// Removes the files of runs that nothing has touched for `retention`. A run
/// still owed a wake keeps being retried until then; after that the wake is
/// given up on, so a delivery that can never succeed does not leave its files
/// behind for good. A run this process is running is never removed, nor is
/// one whose recorded pid is still its wrapper shell (an orphan the recovery
/// that follows is about to stop), nor one with a file whose time cannot be
/// read, which may be fresh.
fn prune_runs(dir: &Path, now: SystemTime, retention: Duration) {
    static UNREADABLE: OnceLock<Mutex<HashMap<PathBuf, SystemTime>>> = OnceLock::new();
    let mut unreadable = lock(UNREADABLE.get_or_init(Default::default));
    prune_runs_with(dir, now, retention, |file| std::fs::symlink_metadata(file).ok()?.modified().ok(), &mut unreadable);
}

/// A run's pid file names its wrapper shell, still running.
#[cfg(unix)]
fn has_live_wrapper(paths: &RunPaths, run_id: &str) -> bool {
    std::fs::read_to_string(&paths.pid)
        .ok()
        .and_then(|text| text.trim().parse::<i32>().ok())
        .is_some_and(|pid| pid > 1 && is_run_wrapper(pid, run_id))
}

#[cfg(not(unix))]
fn has_live_wrapper(_paths: &RunPaths, _run_id: &str) -> bool {
    false
}

/// [`prune_runs`] with the way a file's modification time is read supplied.
fn prune_runs_with(
    dir: &Path,
    now: SystemTime,
    retention: Duration,
    modified: impl Fn(&Path) -> Option<SystemTime>,
    unreadable: &mut HashMap<PathBuf, SystemTime>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut runs: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue };
        if let Some((run_id, _)) = name.split_once('.') {
            runs.entry(run_id.to_owned()).or_default().push(entry.path());
        }
    }
    for (run_id, files) in runs {
        if lock(live_runs()).contains_key(&run_id) {
            continue;
        }
        // A time that cannot be read may belong to the freshest file, so such
        // a file counts as touched when it was first seen unreadable. A run
        // that never becomes readable is then pruned once that is old enough,
        // and one that is merely briefly unreadable is not.
        let newest = files
            .iter()
            .map(|file| match modified(file) {
                Some(time) => {
                    unreadable.remove(file);
                    time
                }
                None => *unreadable.entry(file.clone()).or_insert(now),
            })
            .max();
        if newest.is_some_and(|newest| now.duration_since(newest).is_ok_and(|age| age >= retention))
            && !has_live_wrapper(&RunPaths::new(dir, &run_id), &run_id)
        {
            for file in files {
                unreadable.remove(&file);
                let _ = std::fs::remove_file(file);
            }
        }
    }
}

/// Whether `pid` is the wrapper shell of the run with this id. The id is in
/// the wrapper's command line (as `$0`), so a recycled pid is never mistaken
/// for it.
#[cfg(unix)]
fn is_run_wrapper(pid: i32, run_id: &str) -> bool {
    mast_harness::command("ps")
        // `-ww`: BSD ps cuts a command line at the terminal width otherwise,
        // and the run's name sits after the wrapper script.
        .args(["-ww", "-o", "command=", "-p", &pid.to_string()])
        .output()
        .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains(&wrapper_name(run_id)))
}

/// The wrapper shell: `$0` names the run, `$1` is the command, `$2` the exit
/// file and `$3` the pid file. It publishes its own pid first (temp file in a
/// no-clobber subshell, then rename, so a reader never sees half a pid and a
/// planted file is never followed), and a pid it cannot write never keeps the
/// command from running. `$$` is the wrapper's pid even in the subshell.
const WRAPPER_SCRIPT: &str = r#"(set -C; echo $$ > "$3.tmp") 2>/dev/null && mv "$3.tmp" "$3" 2>/dev/null; sh -c "$1" 2>&1; code=$?; echo $code > "$2.tmp"; mv "$2.tmp" "$2"; exit $code"#;

/// Tool dirs a macOS login shell puts on PATH and an app started from Finder
/// or launchd does not: rustup's proxies (`~/.cargo/bin`, Homebrew's rustup)
/// and Homebrew itself (`gh`, `bash` 5). Without them a command finds no
/// `cargo` or `gh` (exit 127).
const MACOS_TOOL_DIRS: &[&str] = &["~/.cargo/bin", "/opt/homebrew/opt/rustup/bin", "/opt/homebrew/bin", "/usr/local/bin"];

/// `path` with every dir of `dirs` that exists (`~/` under `home`) and is not
/// on it yet put in front, in order. `None` when nothing is added.
fn with_tool_dirs(
    path: Option<&std::ffi::OsStr>,
    dirs: &[&str],
    home: Option<&Path>,
    exists: impl Fn(&Path) -> bool,
) -> Option<std::ffi::OsString> {
    let current: Vec<PathBuf> = path.map(|p| std::env::split_paths(p).collect()).unwrap_or_default();
    let added: Vec<PathBuf> = dirs
        .iter()
        .filter_map(|dir| match dir.strip_prefix("~/") {
            Some(rest) => home.map(|home| home.join(rest)),
            None => Some(PathBuf::from(dir)),
        })
        .filter(|dir| !current.contains(dir) && exists(dir))
        .collect();
    if added.is_empty() {
        return None;
    }
    std::env::join_paths(added.into_iter().chain(current)).ok()
}

/// How often, and how many times, the engine looks for the wrapper's own pid
/// file while that file's atomic move is still pending.
const PID_PUBLISH_POLL: Duration = Duration::from_millis(50);
const PID_PUBLISH_POLLS: u32 = 20;

/// Makes sure the run's pid file exists. The wrapper normally publishes it
/// itself; this covers a wrapper that has not got there yet or could not.
/// The wrapper's temp file already being there means its rename is still
/// pending, which is waited out (up to `polls` checks, `sleep`ing `interval`
/// between them) rather than reported; only a pid file that still is not there
/// after that is an error.
fn ensure_pid_file(paths: &RunPaths, pid: u32, polls: u32, interval: Duration, sleep: impl Fn(Duration)) -> std::io::Result<()> {
    let pid_tmp = paths.pid.with_extension("pid.tmp");
    let mut last = None;
    for attempt in 0..=polls {
        if paths.pid.exists() {
            return Ok(());
        }
        match create_new(&pid_tmp)
            .and_then(|mut file| file.write_all(pid.to_string().as_bytes()))
            .and_then(|()| std::fs::rename(&pid_tmp, &paths.pid))
        {
            Ok(()) => return Ok(()),
            Err(error) => last = Some(error),
        }
        if attempt < polls {
            sleep(interval);
        }
    }
    if paths.pid.exists() {
        return Ok(());
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("pid file never appeared")))
}

/// `$0` of a run's wrapper shell.
fn wrapper_name(run_id: &str) -> String {
    format!("mast-run-command-{run_id}")
}

#[cfg(unix)]
fn group_alive(pgid: i32) -> bool {
    // SAFETY: signal 0 only checks that the group exists.
    unsafe { libc::kill(-pgid, 0) == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) }
}

/// Stops a command an engine that died left running: the wrapper shell's
/// process group gets SIGTERM, then SIGKILL after a grace period. Does nothing
/// unless the recorded pid is still that run's wrapper.
#[cfg(unix)]
fn terminate_orphan(paths: &RunPaths, run_id: &str) {
    let Some(pid) = std::fs::read_to_string(&paths.pid)
        .ok()
        .and_then(|text| text.trim().parse::<i32>().ok())
        .filter(|pid| *pid > 1)
    else {
        return;
    };
    if !is_run_wrapper(pid, run_id) {
        // Normal when the command already ended; a recycled pid looks the same.
        tracing::debug!(pid, run = %run_id, "command-run pid is not this run's wrapper; nothing to stop");
        return;
    }
    // SAFETY: the wrapper was started as the leader of its own process group
    // (`process_group(0)`), so `-pid` addresses exactly the run's processes.
    unsafe { libc::kill(-pid, libc::SIGTERM) };
    let deadline = std::time::Instant::now() + KILL_GRACE;
    while group_alive(pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    if group_alive(pid) {
        // SAFETY: as above.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
}

/// What a non-zero exit of a remote job helper or `ssh` means, for the one
/// who reads the wake: `scripts/remote-cargo.sh` and `ssh` reuse a few codes
/// for transport trouble that is not the job failing.
fn exit_note(command: &str, code: i32) -> Option<&'static str> {
    // Only a command that is the helper or `ssh` itself: a pipeline or a
    // compound command says nothing about whose code it is.
    if command.contains(['|', '&', ';', '<', '>', '(', ')', '`', '$', '\n']) {
        return None;
    }
    let mut words = command.split_whitespace();
    let program = words.next()?;
    let program = program.rsplit('/').next().unwrap_or(program);
    match program {
        "ssh" => (code == 255).then_some("ssh could not reach the host or the connection dropped; the remote command may still be running, so check before starting it again"),
        "remote-cargo.sh" => match (words.next(), code) {
            (Some("wait"), 124) => Some("the wait timed out and the remote job is still running; run the same wait again under a new idempotencyKey"),
            (Some("wait"), 125) => Some("the remote job died without recording an exit code; read /tmp/<name>.log on the host"),
            (Some("wait"), 1) => Some("the remote job itself failed; the failure lines in the log follow"),
            (Some("start"), 1) => Some("the remote job was not started (name or slot in use, missing directory, or the runner did not start)"),
            (Some("status"), 1) => Some("the remote job is not running and left no exit code"),
            (Some("stop"), 1) => Some("the remote job was not stopped: it is not running, or its pid is no longer the job's own runner"),
            (_, 2) => Some("unknown remote job name, bad arguments or a command that is not cargo"),
            (_, 255) => Some("ssh to the host failed; the remote job may still be running"),
            _ => None,
        },
        _ => None,
    }
}

/// How a run ended, for the wake message.
enum Outcome {
    Exited(i32),
    Interrupted,
}

/// The live end of the hand-offs recorded out of `chat_id` (each successor
/// carries its source), or `None` when none is recorded.
fn recorded_hand_off_end(workspace: &crate::workspace_host::WorkspaceHost, chat_id: &str) -> Option<String> {
    let mut seen = vec![chat_id.to_owned()];
    while let Some(next) = workspace.handed_off_to(seen.last()?) {
        if seen.contains(&next) {
            break;
        }
        seen.push(next);
    }
    (seen.len() > 1).then(|| seen.pop()).flatten()
}

fn wake_text(key: &str, command: &str, outcome: &Outcome, paths: &RunPaths) -> String {
    let log = paths.log.display();
    match outcome {
        Outcome::Interrupted => format!(
            "Command run `{key}` was interrupted: the engine restarted before it finished, so it has no exit code. Log so far: {log}\nStart it again with a new idempotencyKey."
        ),
        Outcome::Exited(0) => {
            let tail = read_tail(paths);
            let lines: Vec<&str> = tail.lines().collect();
            let start = lines.len().saturating_sub(3);
            format!("Command run `{key}` succeeded. Log: {log}\n{}", lines[start..].join("\n"))
        }
        Outcome::Exited(code) => {
            let note = exit_note(command, *code).map(|note| format!("\nNote: {note}")).unwrap_or_default();
            format!(
                "Command run `{key}` failed with exit code {code}. Log: {log}{note}\n{}",
                failure_summary(&read_tail(paths))
            )
        }
    }
}

impl AgentToolsService {
    fn runs_dir(&self) -> Result<PathBuf, AgentToolError> {
        let doc_host = self
            .doc_host
            .as_ref()
            .ok_or_else(|| AgentToolError::refused(AgentToolErrorCode::Unsupported, "no chat host"))?;
        runs_dir(doc_host.device_id())
    }

    /// The chat's run config, refused when the chat may not start anything that
    /// runs outside the agent's sandbox: a command or a build.
    pub(super) fn writable_config<'a>(
        &self, context: &CallContext, chat: &'a mast_proto::Chat,
    ) -> Result<&'a mast_proto::ChatConfig, AgentToolError> {
        let forbidden = |message: &str| AgentToolError::refused(AgentToolErrorCode::Forbidden, message);
        if self.workspace.manager_runs_read_only(&context.grant.chat_id) {
            return Err(forbidden("a read-only Manager cannot start commands"));
        }
        if self.workspace.chat_is_lead(&context.grant.chat_id) {
            return Err(forbidden("a Lead cannot start commands; its Workers can"));
        }
        let Some(config) = chat.config.as_ref().filter(|c| c.sandbox != SandboxLevel::ReadOnly) else {
            return Err(forbidden("a read-only chat cannot start commands"));
        };
        // Turning the setting on stops commands at once (above). Turning it off
        // does not reach a run that started read-only, as it does not reach the
        // harness's own sandbox for that run: it applies from the next run.
        if self.workspace.chat_is_manager(&context.grant.chat_id)
            && lock(&self.sessions)
                .as_ref()
                .and_then(|sessions| sessions.last_request(&context.grant.chat_id))
                .is_some_and(|request| request.sandbox == SandboxLevel::ReadOnly)
        {
            return Err(forbidden(
                "this run started read-only; a change that allows commands applies from its next run",
            ));
        }
        Ok(config)
    }

    /// Check the caller may start this command. The command runs outside the
    /// agent's sandbox, so it is allowed only where the harness would run it
    /// without asking: never from a read-only chat, never from an Ask-mode
    /// chat, and in Rules mode only when an allow rule covers it. A harness
    /// that never asks (Cursor) would run any command its agent started, so
    /// its chat's approval mode does not decide. A deny rule always wins, and
    /// missing rules fail closed. Returns the chat's cwd.
    fn record_command_approval(
        &self, context: &CallContext, operation_id: &str, command: &str, cwd: Option<&str>,
        harness: HarnessId, decided: (LedgerDecision, LedgerDecider, Option<String>),
    ) -> Result<(), AgentToolError> {
        let harness = serde_json::to_value(harness).ok().and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_else(|| "unknown".into());
        self.workspace.record_approval_ledger(&[crate::workspace_host::ApprovalLedgerInput {
            chat_id: &context.grant.chat_id,
            request_id: operation_id,
            command,
            cwd,
            harness,
            source: LedgerSource::RunCommand,
            decided: Some(decided),
        }]).map(|_| ()).map_err(|error| AgentToolError::invalid(format!("cannot save the command's approval history: {error}")))
    }

    fn authorize_command(
        &self, context: &CallContext, operation_id: &str, command: &str,
        cwd: Option<&str>,
    ) -> Result<(Option<String>, HarnessId, LedgerDecider, Option<String>), AgentToolError> {
        let chat = self
            .workspace
            .chat(&context.grant.chat_id)
            .ok()
            .flatten()
            .ok_or_else(|| AgentToolError::invalid("the Chat no longer exists"))?;
        let forbidden = |message: &str| AgentToolError::refused(AgentToolErrorCode::Forbidden, message);
        let writable = self.writable_config(context, &chat);
        let rules = lock(&self.sessions)
            .as_ref()
            .map(|s| s.permission_rules())
            .ok_or_else(|| forbidden("permission rules are unavailable"))?;
        let request = PermissionRequest::Command { command: Value::String(command.to_owned()) };
        // The git defaults read the config of the repository the command runs in.
        let decision = rules.decide_in(&request, cwd.or(chat.cwd.as_deref()).map(std::path::Path::new));
        let config = match writable {
            Ok(config) => config,
            // A read-only chat, Manager or Lead may still run the read-only
            // command subset the harness sandboxes allow; a deny rule wins.
            Err(error) => {
                if let RuleDecision::Deny(rule) = &decision {
                    return Err(forbidden(&format!("denied by permission rule {rule}")));
                }
                let why = match &error {
                    AgentToolError::Refused { message, .. } => message.clone(),
                    other => other.to_string(),
                };
                read_only_command(&why, command, cwd.or(chat.cwd.as_deref()).map(Path::new))
                    .map_err(|message| forbidden(&message))?;
                let harness = lock(&self.sessions)
                    .as_ref()
                    .and_then(|s| s.run_harness(&context.grant.chat_id, &context.grant.run_id))
                    .or_else(|| chat.config.as_ref().map(|c| c.harness))
                    .unwrap_or(HarnessId::ClaudeCode);
                return Ok((chat.cwd, harness, LedgerDecider::Auto, None));
            }
        };
        // The ledger row is keyed by the tool call's operation id, so a retried
        // call writes it once. Written before the command can start.
        let deny = |reason: String, harness, decider, rule: Option<String>| {
            if !self.workspace.supports_approval_history() {
                return Err(forbidden(&reason));
            }
            let reason = mast_harness::redact::redact_secrets(&reason);
            let denial = mast_doc::approval_ledger::CommandDenial {
                command_id: derive_id(command, "command-denial"),
                reason: reason.clone(),
                expires_at: crate::now_ms().saturating_add(RUN_RETENTION.as_millis() as i64),
            };
            let harness = serde_json::to_value(harness).ok().and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_else(|| "unknown".into());
            self.workspace.record_command_denial(crate::workspace_host::ApprovalLedgerInput {
                chat_id: &context.grant.chat_id,
                request_id: operation_id,
                command,
                cwd: cwd.or(chat.cwd.as_deref()),
                harness,
                source: LedgerSource::RunCommand,
                decided: Some((LedgerDecision::Denied, decider, rule)),
            }, denial).map_err(|error| AgentToolError::invalid(format!("cannot save command denial: {error}")))?;
            Err(forbidden(&reason))
        };
        if let RuleDecision::Deny(rule) = &decision {
            return deny(format!("denied by permission rule {rule}"), config.harness, LedgerDecider::UserRule, Some(rule.to_string()));
        }
        // The harness of the live run decides whether anything would ask; the
        // stored config only stands in when the run is not found.
        let harness = lock(&self.sessions)
            .as_ref()
            .and_then(|s| s.run_harness(&context.grant.chat_id, &context.grant.run_id))
            .unwrap_or(config.harness);
        let allowed = config.auto_approve
            || !mast_harness::capabilities(harness).approval_prompts
            || (config.approval_rules && matches!(decision, RuleDecision::Allow(_)));
        if !allowed {
            return deny(
                "this chat would ask before running the command; run it through the harness shell, or use an auto-approve or Rules chat with an allow rule".into(),
                harness, LedgerDecider::Auto, None,
            );
        }
        let by_rule = match &decision {
            RuleDecision::Allow(matched) if !config.auto_approve && mast_harness::capabilities(harness).approval_prompts => Some(matched.join(", ")),
            _ => None,
        };
        let decider = if by_rule.is_some() { LedgerDecider::UserRule } else { LedgerDecider::Auto };
        Ok((chat.cwd, harness, decider, by_rule))
    }

    pub(super) fn run_command(&self, context: &CallContext, arguments: &Value) -> Result<Value, AgentToolError> {
        let operation_id = context.operation_id(arguments)?;
        let args: RunArgs = parse_args(arguments)?;
        let key = key_of(arguments);
        let command = args.command.trim().to_owned();
        if command.is_empty() || command.chars().count() > MAX_COMMAND_CHARS {
            return Err(AgentToolError::invalid(format!("command must be 1 to {MAX_COMMAND_CHARS} characters")));
        }
        let dir = self.runs_dir()?;
        let run_id = derive_id(&operation_id, "command-run");
        let paths = RunPaths::new(&dir, &run_id);
        // Check, authorize and spawn under one lock: two calls with one key
        // start one command.
        let _start = lock(&START_LOCK);
        prune_runs(&dir, SystemTime::now(), RUN_RETENTION);
        if let Some(denial) = self.workspace.command_denial(&context.grant.chat_id, &operation_id) {
            if denial.command_id != derive_id(&command, "command-denial") {
                return Err(AgentToolError::invalid(
                    "idempotencyKey was already used for a different command; use a new key",
                ));
            }
            return Err(AgentToolError::refused(AgentToolErrorCode::Forbidden, denial.reason));
        }
        if let Some(meta) = paths.meta() {
            if meta.command != command {
                return Err(AgentToolError::invalid(
                    "idempotencyKey was already used for a different command; use a new key",
                ));
            }
            return command_state(&paths, &key, &run_id, &context.grant.chat_id);
        }
        // The artifact can expire before its history. While that approval is
        // retained, its key still belongs to the earlier attempt.
        if self.workspace.has_approval_ledger_record(&context.grant.chat_id, &operation_id) {
            return Err(AgentToolError::invalid(
                "idempotencyKey belongs to an earlier command attempt; use a new key",
            ));
        }
        let (chat_cwd, harness, decider, rule) = self.authorize_command(context, &operation_id, &command, args.cwd.as_deref())?;
        let running = lock(live_runs()).values().filter(|run| run.chat_id == context.grant.chat_id && run.dir == dir).count();
        if running >= MAX_RUNS_PER_CHAT {
            return Err(AgentToolError::invalid(format!(
                "this chat already has {running} commands running or finishing (the limit is {MAX_RUNS_PER_CHAT}); wait for one to finish, then start this one again"
            )));
        }
        let chat_root = chat_cwd
            .as_deref()
            .and_then(|c| std::fs::canonicalize(c).ok())
            .ok_or_else(|| AgentToolError::invalid("the Chat has no working directory"))?;
        let cwd = match args.cwd {
            Some(cwd) => std::fs::canonicalize(cwd).map_err(|_| AgentToolError::invalid("cwd must be an existing directory"))?,
            None => chat_root.clone(),
        };
        if !cwd.is_dir() || !cwd.starts_with(&chat_root) {
            return Err(AgentToolError::invalid("cwd must be a directory inside the Chat's working directory"));
        }
        let io = |what: &'static str| move |e: std::io::Error| AgentToolError::invalid(format!("cannot create the {what}: {e}"));
        // Leftovers of a half-started run with this id are not a live run.
        for stale in [&paths.log, &paths.log_old, &paths.exit, &paths.meta, &paths.pid, &paths.interrupted, &paths.woken] {
            let _ = std::fs::remove_file(stale);
        }
        let log = create_new(&paths.log).map_err(io("log"))?;
        let mut meta = RunMeta {
            chat_id: context.grant.chat_id.clone(),
            key: key.clone(),
            command: command.clone(),
            engine_pid: std::process::id(),
            launch_error: None,
            launch_unconfirmed: self.workspace.supports_approval_history(),
        };
        // Write the record whole (temp file, then rename) so a concurrent
        // reader never sees half of it.
        paths.write_meta(&meta).map_err(io("run record"))?;
        if let Err(error) = self.record_command_approval(
            context, &operation_id, &command, cwd.to_str(), harness,
            (LedgerDecision::Allowed, decider, rule),
        ) {
            let _ = std::fs::remove_file(&paths.meta);
            return Err(error);
        }
        let _ = std::fs::remove_file(paths.pid.with_extension("pid.tmp"));
        let mut child = mast_harness::command("sh");
        child
            .arg("-c")
            // The command's stdout and stderr go through a pipe to `pump_log`,
            // which caps the log. `$0` names the run, so a later engine can
            // tell this wrapper from a recycled pid.
            .arg(WRAPPER_SCRIPT)
            .arg(wrapper_name(&run_id))
            .arg(&command)
            .arg(&paths.exit)
            .arg(&paths.pid)
            .current_dir(&cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        if cfg!(target_os = "macos") {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            if let Some(path) =
                with_tool_dirs(std::env::var_os("PATH").as_deref(), MACOS_TOOL_DIRS, home.as_deref(), Path::is_dir)
            {
                child.env("PATH", path);
            }
        }
        // Its own process group, so an engine that finds the run orphaned can
        // stop the whole command tree.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            child.process_group(0);
        }
        let mut child = paths.spawn(&mut child, &mut meta)?;
        let live = LiveRun::track_in(&dir, &run_id, &meta.chat_id, chrono::Utc::now().timestamp_millis());
        // The wrapper publishes its own pid as its first act, so an engine that
        // dies right after the spawn still leaves it. This write only covers a
        // wrapper that has not got there yet or could not write it, and a
        // pid that appears meanwhile is the same one.
        if let Err(error) = ensure_pid_file(&paths, child.id(), PID_PUBLISH_POLLS, PID_PUBLISH_POLL, std::thread::sleep) {
            tracing::warn!(%error, run = %run_id, "command-run pid file was not written; an engine restart cannot stop this command");
        }
        if meta.launch_unconfirmed {
            meta.launch_unconfirmed = false;
            if let Err(error) = paths.write_meta(&meta) {
                tracing::warn!(%error, "could not confirm the command launch in its metadata");
            }
        }
        let (drained, output_done) = std::sync::mpsc::channel::<()>();
        if let Some(output) = child.stdout.take() {
            let pump_paths = paths.clone();
            std::thread::spawn(move || {
                pump_log(output, log, &pump_paths, LOG_SEGMENT_BYTES);
                let _ = drained.send(());
            });
        }
        let wake = self.waker(dir.clone(), meta.chat_id, run_id.clone());
        let thread_paths = paths.clone();
        std::thread::spawn(move || {
            let status = child.wait();
            // The last output reaches the log before the wake reads it. A
            // background process that kept the pipe open does not hold it up.
            let _ = output_done.recv_timeout(PUMP_DRAIN_GRACE);
            // A signal leaves no code: report it as a shell does, 128+signal.
            let code = {
                use std::os::unix::process::ExitStatusExt;
                status.ok().and_then(|s| s.code().or_else(|| s.signal().map(|n| 128 + n)))
            };
            let code = match thread_paths.exit_code() {
                Some(recorded) => recorded,
                None => {
                    // The wrapper died before recording it; record it so
                    // status and the wake agree.
                    let code = code.unwrap_or(-1);
                    let _ = std::fs::write(&thread_paths.exit, code.to_string());
                    code
                }
            };
            finish_run(live, || wake(Outcome::Exited(code)));
        });
        command_state(&paths, &key, &run_id, &context.grant.chat_id)
    }

    pub(super) fn command_status(&self, context: &CallContext, arguments: &Value) -> Result<Value, AgentToolError> {
        let operation_id = context.operation_id(arguments)?;
        let run_id = derive_id(&operation_id, "command-run");
        let paths = RunPaths::new(&self.runs_dir()?, &run_id);
        command_state(&paths, &key_of(arguments), &run_id, &context.grant.chat_id)
    }

    pub(super) fn peer_command_status(&self, context: &CallContext, arguments: &Value) -> Result<Value, AgentToolError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Args {
            peer: String,
            chat_id: String,
            idempotency_key: String,
        }
        let args: Args = parse_args(arguments)?;
        agent_tools::validate_idempotency_key(Some(&args.idempotency_key)).map_err(AgentToolError::invalid)?;
        let dir = self.peer_data_dir.as_ref().ok_or_else(|| AgentToolError::invalid("saved peers are unavailable"))?;
        let link = crate::peer_outbound::load_links(dir)
            .map_err(|_| AgentToolError::invalid("saved peers are unreadable"))?
            .peers.into_iter().find(|peer| peer.name == args.peer)
            .ok_or_else(|| AgentToolError::invalid("no saved peer has that name"))?;
        let params = peer_wire::PeerCommandStatusParams {
            chat_id: args.chat_id,
            parent_chat_id: context.grant.chat_id.clone(),
            idempotency_key: args.idempotency_key,
        };
        let handle = tokio::runtime::Handle::try_current().map_err(|_| AgentToolError::invalid("the peer connection is unavailable"))?;
        handle.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                let client = mast_rpc::connect_ws_peer(&link.url, Some(&link.token), Some(crate::peer_link::CLIENT_ENGINE_LINK)).await
                    .map_err(|_| AgentToolError::invalid("the saved peer could not be reached or refused the pairing"))?;
                let result = client.call(peer_wire::PEER_COMMAND_STATUS, json!(params)).await
                    .map_err(|err| AgentToolError::invalid(err.to_string()))?;
                Ok(json!({ "peer": link.name, "chatId": params.chat_id, "result": result }))
            }).await.map_err(|_| AgentToolError::invalid("the saved peer did not answer in time"))?
        })
    }

    /// A delivery closure for one run. The message id derives from the run,
    /// so any number of deliveries queue at most one message. A chat archived
    /// meanwhile is not woken (the command itself runs to the end), except that
    /// a chat that handed its role over is woken through its successor. The
    /// `.woken` marker is written only after delivery or that deliberate skip,
    /// so a failed or runtime-less attempt is retried at the next start.
    fn waker(&self, dir: PathBuf, chat_id: String, run_id: String) -> Box<dyn Fn(Outcome) + Send + Sync> {
        let doc_host = self.doc_host.clone();
        let workspace = self.workspace.clone();
        let handle = tokio::runtime::Handle::try_current().ok();
        Box::new(move |outcome| {
            let paths = RunPaths::new(&dir, &run_id);
            if paths.woken.exists() {
                return;
            }
            let (Some(doc_host), Some(handle)) = (&doc_host, &handle) else { return };
            let Some(meta) = paths.meta() else { return };
            // A failed lookup is a failed delivery (retried), not "archived".
            let chat = match workspace.chat(&chat_id) {
                Ok(chat) => chat,
                Err(error) => {
                    tracing::warn!(%error, chat = %chat_id, "command-run wake could not read the chat; it is retried at the next start");
                    return;
                }
            };
            // A chat that handed its standing role over is normally archived
            // by the rotation, but its work goes on with the successor: the
            // wake follows the committed hand-off chain (as a user's message
            // does, under the same lock, so a hand-off that commits during
            // the send is followed too) instead of being dropped as
            // "archived". A first-start chat that is not adopted yet is still
            // its own destination.
            let provisional = chat.as_ref().is_some_and(|chat| chat.standing_role_provisional().is_some());
            let handed_over = !provisional && chat.as_ref().is_some_and(|chat| chat.standing_role_successor.is_some());
            // A user message revives an archived chat, which a wake must not
            // do: when the role's current holder has itself been archived, the
            // wake is skipped like one for any archived chat.
            let destination_retired = handed_over
                && doc_host
                    .committed_handoff_chain(&chat_id)
                    .ok()
                    .and_then(|chain| chain.last().cloned())
                    .and_then(|destination| workspace.chat(&destination).ok().flatten())
                    .is_some_and(|destination| destination.archived);
            // A chat handed off without a standing role (a coordinator) leaves
            // a recorded hand-off on its successor, not a role link: an
            // archived chat's wake follows that record to the live end.
            // (A purged predecessor has no row at all and relays the same way.)
            let relayed = if handed_over || chat.as_ref().is_some_and(|chat| !chat.archived) {
                None
            } else {
                recorded_hand_off_end(&workspace, &chat_id)
            };
            let recipient = match &relayed {
                Some(end) => workspace.chat(end).ok().flatten().filter(|end| !end.archived).map(|end| end.id),
                None => (!destination_retired && chat.as_ref().is_some_and(|chat| !chat.archived || handed_over))
                    .then(|| chat_id.clone()),
            };
            if let Some(recipient) = recipient {
                let mut text = wake_text(&meta.key, &meta.command, &outcome, &paths);
                if handed_over {
                    text = format!(
                        "Chat {chat_id}, which held your role before you, started this command and the role was handed to you, so you get its result. command_status only answers the chat that started the command, so read the log.\n{text}"
                    );
                } else if relayed.is_some() {
                    text = format!(
                        "Chat {chat_id}, which handed its work to you, started this command, so you get its result. command_status only answers the chat that started the command, so read the log.\n{text}"
                    );
                }
                let message_id = derive_id(&run_id, "command-wake");
                let mut attempt = 0;
                let delivered = loop {
                    let result = if provisional {
                        handle.block_on(doc_host.queue_message_with_id(&recipient, &message_id, &text, Vec::new(), true))
                    } else {
                        handle.block_on(doc_host.queue_user_message(&recipient, Some(message_id.as_str()), &text, Vec::new(), true, None))
                    };
                    // A hand-off still in flight refuses the send for a moment.
                    if result.is_err() && attempt < SEND_RETRIES {
                        attempt += 1;
                        std::thread::sleep(SEND_RETRY_DELAY);
                        continue;
                    }
                    break result;
                };
                if let Err(error) = delivered {
                    tracing::warn!(%error, chat = %chat_id, "command-run wake was not delivered; it is retried at the next start");
                    return;
                }
            }
            let _ = std::fs::write(&paths.woken, b"");
        })
    }

    /// At engine start, for every run this process is not running and that
    /// has not been woken for: a recorded exit wakes with that result (the
    /// child outlived the engine); no exit means the engine died with the
    /// child, so mark the run `interrupted` and wake saying so. The marker
    /// comes first, so a straggler can never turn the run into a result. A
    /// delivery that fails or has no runtime is retried at the next start.
    pub fn recover_command_runs(&self) {
        let Ok(dir) = self.runs_dir() else { return };
        prune_runs(&dir, SystemTime::now(), RUN_RETENTION);
        let Ok(entries) = std::fs::read_dir(&dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(run_id) = path
                .extension()
                .is_some_and(|e| e == "meta")
                .then(|| path.file_stem()?.to_str().map(str::to_owned))
                .flatten()
            else {
                continue;
            };
            let paths = RunPaths::new(&dir, &run_id);
            if paths.woken.exists() || lock(live_runs()).contains_key(&run_id) {
                continue;
            }
            let Some(meta) = paths.meta() else { continue };
            if meta.launch_failure(&paths, false).is_some() {
                continue;
            }
            let outcome = match paths.exit_code() {
                _ if paths.interrupted.exists() => Outcome::Interrupted,
                // The command's output pipe closed with its engine, so a
                // command that wrote afterwards died of SIGPIPE: that is the
                // restart, not a result the command chose.
                Some(code) if code == EXIT_SIGPIPE && meta.engine_pid != std::process::id() && !pid_alive(meta.engine_pid) => {
                    if std::fs::write(&paths.interrupted, b"").is_err() {
                        continue;
                    }
                    Outcome::Interrupted
                }
                Some(code) => Outcome::Exited(code),
                None => {
                    if meta.engine_pid == std::process::id() || pid_alive(meta.engine_pid) {
                        continue;
                    }
                    if std::fs::write(&paths.interrupted, b"").is_err() {
                        continue;
                    }
                    Outcome::Interrupted
                }
            };
            // An interrupted run's command may still be running (the engine
            // that started it is gone): stop it before waking, so the log the
            // wake points at is final.
            let orphan = matches!(outcome, Outcome::Interrupted).then(|| paths.clone());
            let wake = self.waker(dir.clone(), meta.chat_id, run_id.clone());
            std::thread::spawn(move || {
                if let Some(paths) = orphan {
                    terminate_orphan(&paths, &run_id);
                }
                wake(outcome);
            });
        }
    }

}

/// Called after the pairing has proved ownership of the runner and its remote parent.
pub(crate) fn owned_peer_command_status(device_id: &str, chat_id: &str, key: &str) -> Result<Value, AgentToolError> {
    let key = agent_tools::validate_idempotency_key(Some(key)).map_err(AgentToolError::invalid)?;
    let run_id = derive_id(&agent_tools::operation_id(chat_id, key), "command-run");
    let dir = run_store_path(device_id);
    if !is_run_store(&dir) {
        return Err(AgentToolError::invalid("no run was started with this idempotencyKey"));
    }
    let paths = RunPaths::new(&dir, &run_id);
    let mut status = command_state(&paths, key, &run_id, chat_id)?;
    status["logTail"] = read_tail(&paths).into();
    Ok(status)
}

fn command_state(paths: &RunPaths, key: &str, run_id: &str, owner: &str) -> Result<Value, AgentToolError> {
    let Some(meta) = paths.meta().filter(|meta| meta.chat_id == owner && meta.key.trim() == key.trim()) else {
        return Err(AgentToolError::invalid("no run was started with this idempotencyKey"));
    };
    let live = lock(live_runs()).contains_key(run_id);
    if let Some(error) = meta.launch_failure(paths, live) {
        return Err(AgentToolError::invalid(error));
    }
    let exit_code = paths.exit_code();
    let state = if paths.interrupted.exists() {
        "interrupted"
    } else if exit_code.is_some() {
        "exited"
    } else if live {
        "running"
    } else {
        "interrupted"
    };
    let mut reply = json!({
        "key": key,
        "state": state,
        "command": meta.command,
        "logPath": paths.log.display().to_string(),
    });
    if state == "exited" && let Some(code) = exit_code {
        reply["exitCode"] = code.into();
        if code != 0 {
            reply["failureSummary"] = failure_summary(&read_tail(paths)).into();
            if let Some(note) = exit_note(&meta.command, code) {
                reply["note"] = note.into();
            }
        }
    }
    if state == "interrupted" {
        reply["hint"] = "the engine restarted before the command finished, so there is no exit code; start it again with a new idempotencyKey".into();
    }
    Ok(reply)
}

fn key_of(arguments: &Value) -> String {
    arguments
        .get("idempotencyKey")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Whether a chat that may not start commands (`why`: read-only, a read-only
/// Manager, a Lead) may still run `command`: only the read-only subset the
/// harness sandboxes allow (see [`mast_harness::shell_commands::read_only_check`]),
/// with git only in a repository whose config runs no programs.
fn read_only_command(why: &str, command: &str, dir: Option<&Path>) -> Result<(), String> {
    mast_harness::shell_commands::read_only_check(&Value::String(command.to_owned()), &mut || {
        dir.is_some_and(|dir| !mast_harness::shell_commands::git_config_runs_programs(dir, &[]))
    })
    .map_err(|message| format!("{why} (read-only commands excepted). {message}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_chats_may_run_only_read_only_commands() {
        let why = "a read-only chat cannot start commands";
        for allowed in ["ls -la | head -5", "rg -n 'fn main' src 2>/dev/null | wc -l", "ps aux | grep cargo", "cat a; tail -n 5 b"] {
            assert_eq!(read_only_command(why, allowed, None), Ok(()), "{allowed}");
        }
        for refused in ["true", "cargo test", "ls > out", "rm -rf build", "curl https://x", "git status"] {
            let message = read_only_command(why, refused, None).unwrap_err();
            assert!(message.starts_with(why), "{message}");
            assert!(message.contains(&format!("`{refused}`")), "{message}");
            assert!(message.contains("read-only sandbox"), "{message}");
        }
        // git runs once the repository's config has been checked.
        let repo = tempfile::tempdir().unwrap();
        assert!(mast_harness::git_command().arg("init").arg("-q").arg(repo.path()).status().unwrap().success());
        assert_eq!(read_only_command(why, "git status && git log --oneline -3", Some(repo.path())), Ok(()));
        assert!(read_only_command(why, "git push origin main", Some(repo.path())).is_err());
    }

    #[test]
    fn failed_spawn_and_failed_error_save_leave_an_unconfirmed_launch() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RunPaths::new(dir.path(), "run");
        let mut meta = RunMeta {
            chat_id: "chat".into(),
            key: "key".into(),
            command: "true".into(),
            engine_pid: std::process::id(),
            launch_error: None,
            launch_unconfirmed: true,
        };
        paths.write_meta(&meta).unwrap();
        // A directory at the scratch path blocks the atomic rewrite while leaving
        // the first record intact, independently of the user's file permissions.
        std::fs::create_dir(paths.meta.with_extension("meta.tmp")).unwrap();

        let mut command = mast_harness::command(dir.path().join("missing-executable"));
        let error = paths.spawn(&mut command, &mut meta).unwrap_err();
        let launch_error = meta.launch_error.as_deref().expect("the spawn failed");
        assert!(error.to_string().contains(launch_error));

        let stored = paths.meta().expect("the original run record survives");
        assert!(stored.launch_error.is_none(), "the rewrite must fail");
        assert_eq!(
            stored.launch_failure(&paths, false),
            Some("the command launch could not be confirmed"),
        );
        let status_error = command_state(&paths, "key", "run", "chat").unwrap_err();
        assert!(status_error.to_string().contains("the command launch could not be confirmed"));
    }

    #[test]
    fn a_command_result_requires_matching_run_metadata() {
        let prefix = "mast-command-runs-";
        let dir = tempfile::Builder::new().prefix(prefix).tempdir().unwrap();
        let device = dir.path().file_name().unwrap().to_str().unwrap().strip_prefix(prefix).unwrap();
        let run_id = derive_id(&agent_tools::operation_id("owner", "tests"), "command-run");
        let paths = RunPaths::new(dir.path(), &run_id);
        std::fs::write(&paths.exit, "1").unwrap();
        std::fs::write(&paths.log, format!("{}test failed\n", "x".repeat(LOG_TAIL_BYTES as usize))).unwrap();
        std::fs::write(&paths.meta, json!({"chatId":"other","key":"tests","command":"test"}).to_string()).unwrap();
        assert!(owned_peer_command_status(device, "owner", "tests").is_err());
        std::fs::write(&paths.meta, json!({"chatId":"owner","key":"tests","command":"test"}).to_string()).unwrap();
        let state = owned_peer_command_status(device, "owner", "tests").unwrap();
        assert_eq!(state["exitCode"], 1);
        let log = state["logTail"].as_str().unwrap();
        assert_eq!(log.len(), LOG_TAIL_BYTES as usize);
        assert!(log.ends_with("test failed\n"));
    }

    #[cfg(unix)]
    #[test]
    fn log_tails_are_bounded_and_ignore_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("actual");
        std::fs::write(&path, "123456").unwrap();
        assert_eq!(tail_bytes(&path, 3), b"456");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(path, &link).unwrap();
        assert!(tail_bytes(&link, 3).is_empty());
    }

    #[test]
    fn failure_summary_leads_with_failure_lines_then_the_tail() {
        let mut log = String::new();
        for i in 0..40 {
            log.push_str(&format!("line {i}\n"));
        }
        log.push_str("test engine::broken ... FAILED\nthread 'x' panicked at src/a.rs:1\nlast line\n");
        let summary = failure_summary(&log);
        let lines: Vec<&str> = summary.lines().collect();
        assert!(lines[0].contains("FAILED"));
        assert!(lines[1].contains("panicked"));
        assert_eq!(lines[2], "...");
        assert_eq!(lines.last(), Some(&"last line"));
        assert!(lines.len() <= SUMMARY_MATCH_LINES + SUMMARY_TAIL_LINES + 1);
    }

    #[allow(clippy::disallowed_methods)]
    fn run_wrapper(dir: &Path, command: &str) -> (RunPaths, String) {
        let paths = RunPaths::new(dir, "wrapped");
        let out = std::process::Command::new("sh")
            .args(["-c", WRAPPER_SCRIPT, &wrapper_name("wrapped"), command])
            .arg(&paths.exit)
            .arg(&paths.pid)
            .output()
            .unwrap();
        (paths, String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    #[cfg(unix)]
    #[test]
    fn the_wrapper_publishes_its_own_pid_before_the_command_runs() {
        let dir = tempfile::tempdir().unwrap();
        // The command's parent is the wrapper shell.
        let (paths, parent) = run_wrapper(dir.path(), "echo $PPID");
        let published = std::fs::read_to_string(&paths.pid).unwrap();
        assert_eq!(published.trim(), parent, "the pid file names the wrapper");
        assert_eq!(paths.exit_code(), Some(0));
        assert!(!paths.pid.with_extension("pid.tmp").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_pid_the_wrapper_cannot_write_does_not_stop_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RunPaths::new(dir.path(), "wrapped");
        // A directory squats on the temp name, so the no-clobber write fails.
        std::fs::create_dir(paths.pid.with_extension("pid.tmp")).unwrap();
        let (paths, output) = run_wrapper(dir.path(), "echo ran; exit 7");
        assert_eq!(output, "ran");
        assert_eq!(paths.exit_code(), Some(7));
        assert!(!paths.pid.exists(), "nothing was published, and the engine's own write is the fallback");
    }

    fn run_files(dir: &Path, run_id: &str, extensions: &[&str]) -> RunPaths {
        for extension in extensions {
            std::fs::write(dir.join(format!("{run_id}.{extension}")), "x").unwrap();
        }
        RunPaths::new(dir, run_id)
    }

    #[test]
    fn the_log_rotates_at_the_segment_size_and_keeps_the_newest_output() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RunPaths::new(dir.path(), "run");
        let log = create_new(&paths.log).unwrap();
        let input: String = (0..100).map(|i| format!("line {i:03}\n")).collect();
        // Fed in pieces of one line, so rotation happens between lines.
        struct Lines(std::vec::IntoIter<String>);
        impl Read for Lines {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let Some(line) = self.0.next() else { return Ok(0) };
                buf[..line.len()].copy_from_slice(line.as_bytes());
                Ok(line.len())
            }
        }
        let lines: Vec<String> = input.lines().map(|l| format!("{l}\n")).collect();
        pump_log(Lines(lines.into_iter()), log, &paths, 200);
        let current = std::fs::read_to_string(&paths.log).unwrap();
        let old = std::fs::read_to_string(&paths.log_old).unwrap();
        assert!(current.len() < 200 + 10 && old.len() < 200 + 10, "{} {}", current.len(), old.len());
        assert!(current.ends_with("line 099\n"));
        // The two segments are consecutive: the old one ends where the current begins.
        let last_old: usize = old.lines().last().unwrap()[5..].parse().unwrap();
        let first_current: usize = current.lines().next().unwrap()[5..].parse().unwrap();
        assert_eq!(first_current, last_old + 1);
        // A tail that the short current log cannot fill reaches back into the old one.
        let tail = read_tail(&paths);
        assert!(tail.starts_with("line 000") || tail.contains(old.lines().last().unwrap()));
        assert!(tail.ends_with("line 099\n"));
    }

    #[test]
    fn old_runs_are_removed_even_when_unwoken_but_live_and_recent_ones_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let woken = run_files(dir.path(), "woken", &["log", "log.old", "meta", "exit", "pid", "woken"]);
        let unwoken = run_files(dir.path(), "unwoken", &["log", "meta", "exit"]);
        let stray = run_files(dir.path(), "stray", &["log", "meta.tmp"]);
        let live = run_files(dir.path(), "live", &["log", "meta", "woken"]);
        let _running = track_running_command_for_test("chat", "live");
        let later = SystemTime::now() + RUN_RETENTION + Duration::from_secs(60);
        // Nothing is old enough yet.
        prune_runs(dir.path(), SystemTime::now(), RUN_RETENTION);
        assert!(woken.log.exists() && stray.log.exists());
        assert!(unwoken.meta.exists() && unwoken.log.exists(), "a run still owed a wake is retried until it is old");
        prune_runs(dir.path(), later, RUN_RETENTION);
        assert!(!woken.log.exists() && !woken.log_old.exists() && !woken.meta.exists() && !woken.pid.exists() && !woken.woken.exists());
        assert!(!stray.log.exists(), "files with no run record go too");
        assert!(!unwoken.meta.exists() && !unwoken.log.exists() && !unwoken.exit.exists(), "an undeliverable wake is given up on after the retention");
        assert!(live.meta.exists() && live.log.exists(), "a running run is kept");
    }

    fn prune_at(dir: &Path, now: SystemTime, times: &[(&str, SystemTime)]) {
        prune_runs_with(dir, now, RUN_RETENTION, |file| {
            let name = file.file_name()?.to_str()?;
            times.iter().find(|(extension, _)| name.ends_with(extension)).map(|(_, time)| *time)
        }, &mut HashMap::new());
    }

    #[test]
    fn a_run_goes_exactly_at_the_retention_and_not_a_second_before() {
        let dir = tempfile::tempdir().unwrap();
        let run = run_files(dir.path(), "edge", &["log", "meta", "exit"]);
        let touched = SystemTime::now();
        let all = [(".log", touched), (".meta", touched), (".exit", touched)];
        prune_at(dir.path(), touched + RUN_RETENTION - Duration::from_secs(1), &all);
        assert!(run.log.exists() && run.meta.exists() && run.exit.exists());
        prune_at(dir.path(), touched + RUN_RETENTION, &all);
        assert!(!run.log.exists() && !run.meta.exists() && !run.exit.exists());
    }

    #[test]
    fn one_fresh_file_keeps_the_whole_run() {
        let dir = tempfile::tempdir().unwrap();
        let run = run_files(dir.path(), "mixed", &["log", "meta", "exit"]);
        let old = SystemTime::now();
        let now = old + RUN_RETENTION + Duration::from_secs(60);
        prune_at(dir.path(), now, &[(".log", old), (".meta", old), (".exit", now - Duration::from_secs(5))]);
        assert!(run.log.exists() && run.meta.exists() && run.exit.exists(), "the newest file sets the age");
    }

    #[test]
    fn a_file_whose_time_cannot_be_read_keeps_the_run_until_it_has_been_unreadable_for_the_retention() {
        let dir = tempfile::tempdir().unwrap();
        let run = run_files(dir.path(), "unreadable", &["log", "meta", "exit"]);
        let old = SystemTime::now();
        let first = old + RUN_RETENTION + Duration::from_secs(60);
        // The exit file's time is unreadable, so it may be the freshest.
        let read = |file: &Path| (!file.to_str().unwrap().ends_with(".exit")).then_some(old);
        let mut seen = HashMap::new();
        prune_runs_with(dir.path(), first, RUN_RETENTION, read, &mut seen);
        assert!(run.log.exists() && run.meta.exists() && run.exit.exists(), "first seen unreadable just now");
        prune_runs_with(dir.path(), first + RUN_RETENTION - Duration::from_secs(1), RUN_RETENTION, read, &mut seen);
        assert!(run.log.exists() && run.exit.exists(), "a second short of the retention");
        prune_runs_with(dir.path(), first + RUN_RETENTION, RUN_RETENTION, read, &mut seen);
        assert!(!run.log.exists() && !run.meta.exists() && !run.exit.exists(), "permanently unreadable: pruned");
        assert!(seen.is_empty());
    }

    #[test]
    fn a_file_that_becomes_readable_restarts_the_unreadable_clock() {
        let dir = tempfile::tempdir().unwrap();
        let run = run_files(dir.path(), "flaky", &["log", "exit"]);
        let old = SystemTime::now();
        let first = old + RUN_RETENTION + Duration::from_secs(60);
        let mut seen = HashMap::new();
        prune_runs_with(dir.path(), first, RUN_RETENTION, |file| (!file.to_str().unwrap().ends_with(".exit")).then_some(old), &mut seen);
        assert_eq!(seen.len(), 1);
        // Readable again, and fresh.
        let later = first + RUN_RETENTION;
        prune_runs_with(dir.path(), later, RUN_RETENTION, |_| Some(later - Duration::from_secs(5)), &mut seen);
        assert!(seen.is_empty() && run.log.exists() && run.exit.exists());
    }

    #[test]
    fn an_unreadable_file_never_prunes_a_run_that_is_live() {
        let dir = tempfile::tempdir().unwrap();
        let _live = LiveRun::track("unreadable-live", "live-chat", 0);
        let run = run_files(dir.path(), "unreadable-live", &["log", "meta"]);
        let now = SystemTime::now();
        let mut seen = HashMap::new();
        prune_runs_with(dir.path(), now, RUN_RETENTION, |_| None, &mut seen);
        prune_runs_with(dir.path(), now + RUN_RETENTION * 2, RUN_RETENTION, |_| None, &mut seen);
        assert!(run.log.exists() && run.meta.exists());
    }

    fn pid_paths(dir: &Path) -> RunPaths {
        RunPaths::new(dir, "pidwait")
    }

    #[test]
    fn a_pending_pid_move_is_waited_out_without_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let paths = pid_paths(dir.path());
        // The wrapper's temp file is there; its rename lands on the third wait.
        std::fs::write(paths.pid.with_extension("pid.tmp"), "4242").unwrap();
        let sleeps = std::cell::Cell::new(0);
        let result = ensure_pid_file(&paths, 1, 20, Duration::ZERO, |_| {
            sleeps.set(sleeps.get() + 1);
            if sleeps.get() == 3 {
                std::fs::rename(paths.pid.with_extension("pid.tmp"), &paths.pid).unwrap();
            }
        });
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(sleeps.get(), 3);
        assert_eq!(std::fs::read_to_string(&paths.pid).unwrap(), "4242", "the wrapper's pid is not replaced");
    }

    #[test]
    fn a_pid_file_that_can_never_be_written_is_reported_after_the_polls() {
        let dir = tempfile::tempdir().unwrap();
        let paths = pid_paths(dir.path());
        // A directory squats on the temp name, so neither side can publish.
        std::fs::create_dir(paths.pid.with_extension("pid.tmp")).unwrap();
        let sleeps = std::cell::Cell::new(0);
        let result = ensure_pid_file(&paths, 1, 5, Duration::ZERO, |_| sleeps.set(sleeps.get() + 1));
        assert!(result.is_err());
        assert_eq!(sleeps.get(), 5, "exactly the budget is waited");
        assert!(!paths.pid.exists());
    }

    #[test]
    fn the_engine_writes_the_pid_itself_when_the_wrapper_did_not() {
        let dir = tempfile::tempdir().unwrap();
        let paths = pid_paths(dir.path());
        ensure_pid_file(&paths, 77, 5, Duration::ZERO, |_| panic!("nothing to wait for")).unwrap();
        assert_eq!(std::fs::read_to_string(&paths.pid).unwrap(), "77");
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn an_old_run_whose_pid_is_still_its_wrapper_is_kept_until_the_wrapper_is_gone() {
        use std::os::unix::process::CommandExt;
        /// Kills the wrapper's whole process group, so its `sleep` child does not outlive the
        /// test (nextest flags a child left holding the output pipes as LEAK), even on a panic.
        struct KillGroup(i32);
        impl Drop for KillGroup {
            fn drop(&mut self) {
                // SAFETY: the wrapper leads its own process group (`process_group(0)`).
                unsafe { libc::kill(-self.0, libc::SIGKILL) };
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let mut wrapper = std::process::Command::new("sh")
            .args(["-c", "sleep 30; exit 0", &wrapper_name("orphan")])
            .process_group(0)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let group = KillGroup(i32::try_from(wrapper.id()).unwrap());
        let run = run_files(dir.path(), "orphan", &["log", "meta"]);
        std::fs::write(&run.pid, wrapper.id().to_string()).unwrap();
        let old = SystemTime::now();
        let later = old + RUN_RETENTION + Duration::from_secs(60);
        let times = [(".log", old), (".meta", old), (".pid", old)];
        prune_at(dir.path(), later, &times);
        assert!(run.log.exists() && run.meta.exists() && run.pid.exists(), "an orphan still running is kept");
        let pgid = group.0;
        drop(group);
        wrapper.wait().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while group_alive(pgid) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!group_alive(pgid), "the wrapper's sleep child is gone too");
        prune_at(dir.path(), later, &times);
        assert!(!run.log.exists() && !run.meta.exists() && !run.pid.exists(), "a dead wrapper's run goes");
    }

    #[test]
    fn tool_dirs_that_exist_go_in_front_of_path_once() {
        let home = Path::new("/Users/u");
        let present = |dir: &Path| {
            [Path::new("/Users/u/.cargo/bin"), Path::new("/opt/homebrew/bin"), Path::new("/usr/local/bin")].contains(&dir)
        };
        let path = std::ffi::OsString::from("/usr/bin:/bin:/usr/local/bin");
        let out = with_tool_dirs(Some(&path), MACOS_TOOL_DIRS, Some(home), present).unwrap();
        assert_eq!(
            out,
            std::ffi::OsString::from("/Users/u/.cargo/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/local/bin"),
            "missing dirs are skipped, present ones lead in order, and a dir already on PATH is not repeated"
        );
        let full = std::ffi::OsString::from(out.to_str().unwrap());
        assert_eq!(with_tool_dirs(Some(&full), MACOS_TOOL_DIRS, Some(home), present), None, "nothing to add");
        assert_eq!(
            with_tool_dirs(None, &["~/.cargo/bin"], None, |_| true),
            None,
            "a ~ dir without a home is skipped"
        );
        assert_eq!(
            with_tool_dirs(None, &["/opt/homebrew/bin"], None, |_| true),
            Some(std::ffi::OsString::from("/opt/homebrew/bin")),
            "an unset PATH gets the tool dirs alone"
        );
    }

    #[test]
    fn a_running_command_mutes_for_at_most_an_hour() {
        let hour = 60 * 60_000;
        let _run = LiveRun::track("cap-run", "cap-chat", 1_000);
        assert!(chat_has_running_command_at("cap-chat", 1_000));
        assert!(chat_has_running_command_at("cap-chat", 1_000 + hour - 1));
        assert!(!chat_has_running_command_at("cap-chat", 1_000 + hour));
        assert!(!chat_has_running_command_at("another-chat", 1_000));
    }

    #[test]
    fn the_mute_holds_through_the_wake_and_drops_when_it_fails() {
        let delivering = LiveRun::track("wake-run", "wake-chat", chrono::Utc::now().timestamp_millis());
        finish_run(delivering, || assert!(chat_has_running_command("wake-chat"), "no gap before the wake is queued"));
        assert!(!chat_has_running_command("wake-chat"));

        // A wake write that panics still ends the mute.
        let failing = LiveRun::track("fail-run", "fail-chat", chrono::Utc::now().timestamp_millis());
        let outcome = std::thread::spawn(move || finish_run(failing, || panic!("the wake write failed"))).join();
        assert!(outcome.is_err());
        assert!(!chat_has_running_command("fail-chat"));
    }

    #[test]
    fn exit_notes_explain_remote_helper_and_ssh_codes_only() {
        let wait = "scripts/remote-cargo.sh wait david@host my-test 30";
        assert!(exit_note(wait, 124).unwrap().contains("still running"));
        assert!(exit_note(wait, 125).unwrap().contains("died"));
        assert!(exit_note(wait, 255).unwrap().contains("ssh"));
        assert!(exit_note(wait, 2).unwrap().contains("unknown"));
        assert_eq!(exit_note(wait, 3), None, "an unlisted code has no note");
        assert!(exit_note("scripts/remote-cargo.sh stop h n", 1).unwrap().contains("not stopped"));
        assert!(exit_note("/Users/d/Work/mast/scripts/remote-cargo.sh start h /w a n -- cargo test", 1).unwrap().contains("not started"));
        // A cargo failure on the host is the job failing: no transport note for code 101.
        assert_eq!(exit_note("scripts/remote-cargo.sh wait h n 5", 101), None);
        assert!(exit_note("ssh david@host 'tail -f /tmp/x.log'", 255).unwrap().contains("reach the host"));
        assert_eq!(exit_note("ssh david@host true", 1), None);
        assert_eq!(exit_note("cargo test", 124), None);
        assert_eq!(exit_note("echo remote-cargo.sh wait", 124), None);
        assert_eq!(exit_note("scripts/remote-cargo.sh wait h n 5 | tail", 124), None, "a pipeline's code is not the helper's");
        assert_eq!(exit_note("cd x && scripts/remote-cargo.sh wait h n 5", 124), None);
    }

    #[test]
    fn failure_summary_without_failures_is_just_the_tail() {
        let log: String = (0..30).map(|i| format!("ok {i}\n")).collect();
        let summary = failure_summary(&log);
        assert_eq!(summary.lines().count(), SUMMARY_TAIL_LINES);
        assert!(summary.ends_with("ok 29"));
    }
}
