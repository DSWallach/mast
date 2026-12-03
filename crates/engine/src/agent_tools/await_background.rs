//! `await_background`: a worker's declaration that it is waiting on work the
//! engine cannot see (a harness background build or subagent). It only mutes
//! auto-continue: the next turn of the chat, from a wake or any message,
//! clears it, and it lapses after at most an hour.
//!
//! With a `job`, the engine also watches a remote-cargo job's receipts and
//! wakes the chat when it ends. Who acts on what: the engine only reads the
//! receipts (`<name>.done`, `.exit`, `.pid`, `.claim`) and never deletes them;
//! `scripts/remote-cargo.sh consume` stays the worker's. For a chat, the
//! engine's wake is authoritative: a worker should not also poll `.done`.
//! The watch survives an engine restart: the persisted `Session.job_wait`
//! is re-armed on boot (`resume_job_watches`).

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde::Deserialize;
use serde_json::{Value, json};

use super::{AgentToolError, AgentToolsService, CallContext, lock, parse_args};

/// How often a watched job's completion receipt is checked.
const JOB_POLL: std::time::Duration = std::time::Duration::from_secs(15);
/// Consecutive probes that find no trace of the job before it counts as lost.
const JOB_UNKNOWN_PROBES: u32 = 3;
/// How long a remote job may leave no trace at all before "no record" counts:
/// a start queued behind `--admit` or a worker that registers before starting.
const JOB_UNKNOWN_GRACE_MS: i64 = 3 * 60_000;
/// The longest a job is watched before the chat is woken to look itself.
const JOB_WATCH_MAX_MS: i64 = 4 * 60 * 60_000;

pub use mast_proto::JobWait;

fn job_waits() -> &'static Mutex<HashMap<String, Vec<JobWait>>> {
    static WAITS: OnceLock<Mutex<HashMap<String, Vec<JobWait>>>> = OnceLock::new();
    WAITS.get_or_init(Default::default)
}

/// The jobs `chat_id` is waiting on, so the chat list and header can show
/// "waiting on build" apart from idle.
pub fn chat_job_waits(chat_id: &str) -> Vec<JobWait> {
    lock(job_waits()).get(chat_id).cloned().unwrap_or_default()
}

fn forget_job(chat_id: &str, name: &str) {
    let mut waits = lock(job_waits());
    if let Some(list) = waits.get_mut(chat_id) {
        list.retain(|job| job.name != name);
        if list.is_empty() {
            waits.remove(chat_id);
        }
    }
}

/// What one look at a job found.
#[derive(Debug, PartialEq, Eq)]
enum Probe {
    /// The completion receipt.
    Done(String),
    Running,
    /// No receipt, pid or claim: the job was never registered here.
    Unknown,
    /// Its runner is gone and it left no receipt.
    Died,
    /// The host could not be asked (ssh down); try again.
    Unreachable,
}

const REMOTE_PROBE: &str = r#"f=${2:-/tmp}/$1
if [ -s "$f.done" ]; then echo done; cat "$f.done"; exit 0; fi
if [ -e "$f.exit" ]; then echo done; echo "exit=$(cat "$f.exit")"; exit 0; fi
if [ "$(cat "$f.claim" 2>/dev/null)" = abandoned ]; then echo died; exit 0; fi
if [ -e "$f.pid" ]; then
    p=$(head -n1 "$f.pid" | tr -dc 0-9)
    if [ -n "$p" ] && kill -0 "$p" 2>/dev/null; then echo running; exit 0; fi
    # The runner may have exited just after writing its receipt: look again before calling it lost.
    sleep 1
    if [ -s "$f.done" ]; then echo done; cat "$f.done"; exit 0; fi
    if [ -e "$f.exit" ]; then echo done; echo "exit=$(cat "$f.exit")"; exit 0; fi
    echo died
    exit 0
fi
if [ -e "$f.receipt" ] || [ -e "$f.claim" ]; then echo running; exit 0; fi
echo unknown"#;

/// Looks at a job. `local` reads `/tmp/<name>.done` on this machine.
fn probe_job(host: &str, name: &str) -> Probe {
    if host == "local" {
        return probe_local(name, &std::env::var("MAST_JOB_RECEIPT_DIR").unwrap_or_else(|_| "/tmp".into()));
    }
    #[allow(clippy::disallowed_methods)] // pre-existing bare `ssh` spawn; moving it behind mast_harness is a behaviour change
    let out = std::process::Command::new("ssh")
        .args([
            "-o", "BatchMode=yes", "-o", "ConnectTimeout=10",
            "-o", "ServerAliveInterval=10", "-o", "ServerAliveCountMax=3", "--", host, "sh", "-c",
        ])
        .arg(format!("'{}' sh '{name}'", REMOTE_PROBE.replace('\'', "'\\''")))
        .stdin(std::process::Stdio::null())
        .output();
    let Ok(out) = out else { return Probe::Unreachable };
    if !out.status.success() {
        return Probe::Unreachable;
    }
    parse_probe(&String::from_utf8_lossy(&out.stdout))
}

/// Whether a probe that finds no trace counts toward "lost": at once for a local
/// job, only after the grace for a remote one (it may be queued behind admission).
fn unknown_counts(local: bool, now_ms: i64, since_ms: i64) -> bool {
    local || now_ms - since_ms > JOB_UNKNOWN_GRACE_MS
}

fn probe_local(name: &str, dir: &str) -> Probe {
    #[allow(clippy::disallowed_methods)] // pre-existing bare `sh` spawn; moving it behind mast_harness is a behaviour change
    let out = std::process::Command::new("sh").arg("-c").arg(REMOTE_PROBE).arg("sh").arg(name).arg(dir).output();
    match out {
        Ok(out) if out.status.success() => parse_probe(&String::from_utf8_lossy(&out.stdout)),
        _ => Probe::Unreachable,
    }
}

fn parse_probe(text: &str) -> Probe {
    let (first, rest) = text.split_once('\n').unwrap_or((text, ""));
    match first.trim() {
        "done" => Probe::Done(rest.to_owned()),
        "running" => Probe::Running,
        "died" => Probe::Died,
        "unknown" => Probe::Unknown,
        _ => Probe::Unreachable,
    }
}

fn valid_token(value: &str, extra: &[char]) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && value.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' || extra.contains(&c))
}

enum JobEnd {
    Done(String),
    /// Never registered or died without a receipt.
    Lost(&'static str),
    /// Still running when the watch limit passed.
    TimedOut,
}

fn job_wake_text(job: &JobWait, end: &JobEnd) -> String {
    let slot = job.slot.as_deref().map(|s| format!(" (slot {s})")).unwrap_or_default();
    match end {
        JobEnd::Done(receipt) => format!(
            "Background job {}{slot} on {} finished. Completion receipt:\n{}\nContinue your work with its result.",
            job.name, job.host, receipt.trim()
        ),
        JobEnd::Lost(why) => format!(
            "Background job {}{slot} on {} is lost: {why}. It will not finish on its own; start it again or check `scripts/remote-cargo.sh status {} {}`.",
            job.name, job.host, job.host, job.name
        ),
        JobEnd::TimedOut => format!(
            "Background job {}{slot} on {} was still running after the engine's watch limit. Check it with `scripts/remote-cargo.sh status {} {}`.",
            job.name, job.host, job.host, job.name
        ),
    }
}

/// The longest a declared background wait mutes auto-continue.
pub(super) const MAX_MINUTES: u64 = 60;

#[derive(Debug, Clone, Copy)]
struct Declaration {
    /// When the worker declared it (wall-clock milliseconds).
    at_ms: i64,
    /// When it lapses.
    until_ms: i64,
}

/// Chat id to its declaration. Lapsed ones are dropped whenever anyone
/// declares, so the map never grows beyond the declarations of the last hour.
/// Reading never removes anything, so a read at an odd time cannot lose a
/// live declaration.
#[derive(Default)]
struct Declarations(HashMap<String, Declaration>);

impl Declarations {
    fn declare(&mut self, chat_id: &str, now_ms: i64, max_minutes: u64) -> u64 {
        let minutes = max_minutes.clamp(1, MAX_MINUTES);
        self.0.retain(|_, declaration| declaration.until_ms > now_ms);
        self.0.insert(
            chat_id.to_owned(),
            Declaration { at_ms: now_ms, until_ms: now_ms + (minutes as i64) * 60_000 },
        );
        minutes
    }

    fn is_awaiting(&self, chat_id: &str, now_ms: i64) -> bool {
        self.0.get(chat_id).is_some_and(|declaration| declaration.until_ms > now_ms)
    }

    fn clear(&mut self, chat_id: &str, turn_started_ms: Option<i64>) {
        let made_this_turn = self
            .0
            .get(chat_id)
            .is_some_and(|declaration| turn_started_ms.is_some_and(|started| declaration.at_ms >= started));
        if !made_this_turn {
            self.0.remove(chat_id);
        }
    }
}

fn declared() -> &'static Mutex<Declarations> {
    static DECLARED: OnceLock<Mutex<Declarations>> = OnceLock::new();
    DECLARED.get_or_init(Default::default)
}

/// Records that `chat_id` waits on background work for at most `max_minutes`
/// (clamped to 1-60) from `now_ms`, and returns the minutes granted.
pub fn declare_awaiting_background(chat_id: &str, now_ms: i64, max_minutes: u64) -> u64 {
    lock(declared()).declare(chat_id, now_ms, max_minutes)
}

pub fn is_awaiting_background(chat_id: &str, now_ms: i64) -> bool {
    lock(declared()).is_awaiting(chat_id, now_ms) || !chat_job_waits(chat_id).is_empty()
}

/// A new turn of the chat, which began at `turn_started_ms`, ends the
/// declarations made before it. The engine learns of a turn start after the
/// fact, so a declaration the worker already made during this very turn (at or
/// after its start) is kept. Without a start time every declaration ends.
pub fn clear_awaiting_background(chat_id: &str, turn_started_ms: Option<i64>) {
    lock(declared()).clear(chat_id, turn_started_ms);
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Args {
    reason: String,
    max_minutes: u64,
    /// A remote-cargo job to watch: the chat is woken when it finishes.
    job: Option<JobArg>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JobArg {
    host: String,
    name: String,
    slot: Option<String>,
}

impl AgentToolsService {
    pub(super) fn await_background(&self, context: &CallContext, arguments: &Value) -> Result<Value, AgentToolError> {
        let args: Args = parse_args(arguments)?;
        if args.reason.trim().is_empty() {
            return Err(AgentToolError::invalid("reason must name what you are waiting on"));
        }
        let minutes = declare_awaiting_background(
            &context.grant.chat_id,
            chrono::Utc::now().timestamp_millis(),
            args.max_minutes,
        );
        let mut reply = json!({"awaiting": true, "maxMinutes": minutes});
        if let Some(job) = args.job {
            if !valid_token(&job.host, &['@', ':']) || !valid_token(&job.name, &[]) {
                return Err(AgentToolError::invalid("job host and name must be plain tokens (letters, digits, . _ -)"));
            }
            if job.slot.as_deref().is_some_and(|slot| !valid_token(slot, &[])) {
                return Err(AgentToolError::invalid("job slot must be a plain token"));
            }
            let chat_id = context.grant.chat_id.clone();
            let wait = JobWait { host: job.host, name: job.name, slot: job.slot, since_ms: chrono::Utc::now().timestamp_millis() };
            self.watch_job(&chat_id, wait);
            reply["watching"] = json!(true);
        }
        Ok(reply)
    }

    /// Registers the watch (once per chat and job name) and starts the poller
    /// that wakes the chat when the completion receipt appears.
    fn watch_job(&self, chat_id: &str, wait: JobWait) {
        {
            let mut waits = lock(job_waits());
            let list = waits.entry(chat_id.to_owned()).or_default();
            if list.iter().any(|job| job.name == wait.name) {
                return;
            }
            list.push(wait.clone());
        }
        let (Some(doc_host), Ok(handle)) = (self.doc_host.clone(), tokio::runtime::Handle::try_current()) else {
            forget_job(chat_id, &wait.name);
            return;
        };
        let workspace = self.workspace.clone();
        let sessions = lock(&self.sessions).clone();
        // The row shows the oldest watched job, whatever order jobs were added.
        publish_job_wait(sessions.as_ref(), chat_id);
        let chat_id = chat_id.to_owned();
        std::thread::spawn(move || {
            let chat_gone = || workspace.chat(&chat_id).ok().flatten().is_none_or(|chat| chat.archived);
            let watched = || chat_job_waits(&chat_id).iter().any(|job| job.name == wait.name && job.since_ms == wait.since_ms);
            let local = wait.host == "local";
            let interval = if local { std::time::Duration::from_secs(1) } else { JOB_POLL };
            let mut unknown = 0;
            let end = 'watch: loop {
                if chat_gone() {
                    break None;
                }
                let now = chrono::Utc::now().timestamp_millis();
                match probe_job(&wait.host, &wait.name) {
                    Probe::Done(receipt) => break Some(JobEnd::Done(receipt)),
                    Probe::Died => break Some(JobEnd::Lost("its runner exited without a completion receipt")),
                    Probe::Unknown => {
                        // A local job leaves its receipts at once; a remote one may still
                        // be queued behind admission or not yet started.
                        if unknown_counts(local, now, wait.since_ms) {
                            unknown += 1;
                        }
                        if unknown >= JOB_UNKNOWN_PROBES {
                            break Some(JobEnd::Lost("the host has no record of it (never started, or the name is wrong)"));
                        }
                    }
                    Probe::Running => unknown = 0,
                    Probe::Unreachable => {}
                }
                if now - wait.since_ms > JOB_WATCH_MAX_MS {
                    break Some(JobEnd::TimedOut);
                }
                // Sleep in short steps so a dropped watch or an archived chat stops it promptly.
                let mut slept = std::time::Duration::ZERO;
                while slept < interval {
                    if !watched() {
                        break 'watch None;
                    }
                    let step = std::time::Duration::from_millis(500).min(interval - slept);
                    std::thread::sleep(step);
                    slept += step;
                }
            };
            if let Some(end) = end.filter(|_| !chat_gone()) {
                let text = job_wake_text(&wait, &end);
                // Unique per run, so a reused job name still wakes; stable across a restart.
                let id = mast_proto::work_outline::derive_id(&format!("{chat_id}:{}:{}", wait.name, wait.since_ms), "job-wake");
                let mut sent = Err(String::new());
                for attempt in 0..6 {
                    // Archived between the probe and now: no wake for a chat nobody reads.
                    if chat_gone() {
                        sent = Ok(());
                        break;
                    }
                    sent = handle
                        .block_on(doc_host.queue_user_message(&chat_id, Some(id.as_str()), &text, Vec::new(), true, None))
                        .map(|_| ())
                        .map_err(|error| error.to_string());
                    if sent.is_ok() {
                        break;
                    }
                    if attempt < 5 {
                        std::thread::sleep(std::time::Duration::from_secs(2));
                    }
                }
                if let Err(error) = sent {
                    tracing::warn!(chat = %chat_id, job = %wait.name, %error, "could not wake the chat for its finished background job");
                }
            }
            forget_job(&chat_id, &wait.name);
            publish_job_wait(sessions.as_ref(), &chat_id);
        });
    }

    /// Boot recovery: re-arms the watch of every job this device's chats were
    /// waiting on when the engine stopped, so a persisted "waiting on build"
    /// ends with a wake (done, lost or timed out) instead of staying forever.
    pub fn resume_job_watches(&self) {
        let Some(sessions) = lock(&self.sessions).clone() else { return };
        let Ok(rows) = self.workspace.read_sessions() else { return };
        let device = sessions.device_id();
        for row in rows.into_iter().filter(|row| row.device_id == device) {
            let Some(wait) = row.job_wait else { continue };
            let live = self.workspace.chat(&row.chat_id).ok().flatten().is_some_and(|chat| !chat.archived);
            if live {
                self.watch_job(&row.chat_id, wait);
            }
            // A chat that is gone, or a watch that could not start, must not stay marked.
            if !live || chat_job_waits(&row.chat_id).is_empty() {
                sessions.set_job_wait(&row.chat_id, None);
            }
        }
    }
}

fn publish_job_wait(sessions: Option<&crate::sessions::SessionsEngine>, chat_id: &str) {
    if let Some(sessions) = sessions {
        sessions.set_job_wait(chat_id, chat_job_waits(chat_id).into_iter().next());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declaration_lapses_and_clears() {
        let mut map = Declarations::default();
        map.declare("a", 0, 1);
        assert!(map.is_awaiting("a", 59_999));
        assert!(!map.is_awaiting("a", 60_000));
        assert!(!map.is_awaiting("other", 0));
        map.declare("a", 0, 1);
        map.clear("a", None);
        assert!(!map.is_awaiting("a", 0));
    }

    #[test]
    fn minutes_are_clamped_to_an_hour() {
        let mut map = Declarations::default();
        assert_eq!(map.declare("a", 0, 500), 60);
        assert!(map.is_awaiting("a", 59 * 60_000));
        assert!(!map.is_awaiting("a", 60 * 60_000));
        assert_eq!(map.declare("a", 0, 0), 1);
    }

    #[test]
    fn a_turn_start_keeps_only_a_declaration_made_during_that_turn() {
        let mut map = Declarations::default();
        map.declare("a", 1_000, 5);
        map.clear("a", Some(1_001));
        assert!(!map.is_awaiting("a", 1_002), "made before the turn began");
        map.declare("a", 1_000, 5);
        map.clear("a", Some(1_000));
        assert!(map.is_awaiting("a", 1_002), "made at the turn's start");
        map.clear("a", Some(900));
        assert!(map.is_awaiting("a", 1_002), "made after the turn began");
        map.clear("a", None);
        assert!(!map.is_awaiting("a", 1_002), "no start time ends it");
    }

    #[test]
    fn lapsed_declarations_are_pruned() {
        let mut map = Declarations::default();
        for n in 0..5 {
            map.declare(&format!("chat-{n}"), 0, 1);
        }
        assert_eq!(map.0.len(), 5);
        // Reading a lapsed entry reports it lapsed and removes nothing.
        assert!(!map.is_awaiting("chat-0", 60_000));
        assert_eq!(map.0.len(), 5);
        // Declaring for any chat drops every lapsed entry of the others.
        map.declare("live", 120_000, 1);
        assert_eq!(map.0.len(), 1);
        assert!(map.0.contains_key("live"));
    }

    #[test]
    fn the_probe_tells_queued_running_abandoned_and_unknown_jobs_apart() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_str().unwrap();
        assert_eq!(probe_local("j", d), Probe::Unknown);
        // Queued behind --admit: the launcher's own pid is the only trace.
        std::fs::write(dir.path().join("j.pid"), format!("{}\n", std::process::id())).unwrap();
        assert_eq!(probe_local("j", d), Probe::Running);
        // The launcher gave up on it.
        std::fs::write(dir.path().join("j.claim"), "abandoned\n").unwrap();
        assert_eq!(probe_local("j", d), Probe::Died);
        std::fs::write(dir.path().join("j.claim"), "run\n").unwrap();
        assert_eq!(probe_local("j", d), Probe::Running);
        std::fs::write(dir.path().join("j.done"), "exit=0\n").unwrap();
        assert!(matches!(probe_local("j", d), Probe::Done(_)));
    }

    #[test]
    fn a_remote_job_with_no_trace_is_not_lost_inside_the_grace() {
        assert!(unknown_counts(true, 1_000, 0));
        assert!(!unknown_counts(false, JOB_UNKNOWN_GRACE_MS, 0));
        assert!(unknown_counts(false, JOB_UNKNOWN_GRACE_MS + 1, 0));
    }

    #[test]
    fn a_runner_that_exits_just_after_its_receipt_is_done_not_lost() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_str().unwrap();
        // A dead pid and a receipt: the receipt wins.
        std::fs::write(dir.path().join("k.pid"), "999999\n").unwrap();
        std::fs::write(dir.path().join("k.done"), "exit=0\n").unwrap();
        assert!(matches!(probe_local("k", d), Probe::Done(_)));
        std::fs::remove_file(dir.path().join("k.done")).unwrap();
        assert_eq!(probe_local("k", d), Probe::Died);
    }
}
