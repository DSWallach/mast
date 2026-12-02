//! `await_background`: a worker's declaration that it is waiting on work the
//! engine cannot see (a harness background build or subagent). It only mutes
//! auto-continue: the next turn of the chat, from a wake or any message,
//! clears it, and it lapses after at most an hour.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde::Deserialize;
use serde_json::{Value, json};

use super::{AgentToolError, AgentToolsService, CallContext, lock, parse_args};

/// How often a watched job's completion receipt is checked.
const JOB_POLL: std::time::Duration = std::time::Duration::from_secs(15);
/// The longest a job is watched before the chat is woken to look itself.
const JOB_WATCH_MAX_MS: i64 = 4 * 60 * 60_000;

/// A background job a chat waits on, as the engine shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobWait {
    pub host: String,
    pub name: String,
    pub slot: Option<String>,
    pub since_ms: i64,
}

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

/// The completion receipt of a job, or `None` while it runs (or the host
/// cannot be reached). `local` reads `/tmp/<name>.done` on this machine.
fn read_done(host: &str, name: &str) -> Option<String> {
    let path = format!("/tmp/{name}.done");
    let text = if host == "local" {
        std::fs::read_to_string(&path).ok()?
    } else {
        let out = std::process::Command::new("ssh")
            .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "--", host, "cat", &path])
            .stdin(std::process::Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    (!text.trim().is_empty()).then_some(text)
}

fn valid_token(value: &str, extra: &[char]) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && value.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' || extra.contains(&c))
}

fn job_wake_text(job: &JobWait, receipt: Option<&str>) -> String {
    let slot = job.slot.as_deref().map(|s| format!(" (slot {s})")).unwrap_or_default();
    match receipt {
        Some(receipt) => format!(
            "Background job {}{slot} on {} finished. Completion receipt:\n{}\nContinue your work with its result.",
            job.name, job.host, receipt.trim()
        ),
        None => format!(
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
        let chat_id = chat_id.to_owned();
        std::thread::spawn(move || {
            let receipt = loop {
                if let Some(receipt) = read_done(&wait.host, &wait.name) {
                    break Some(receipt);
                }
                if chrono::Utc::now().timestamp_millis() - wait.since_ms > JOB_WATCH_MAX_MS {
                    break None;
                }
                // A watch dropped from the registry (the chat cleared it) stops.
                if !chat_job_waits(&chat_id).iter().any(|job| job.name == wait.name) {
                    return;
                }
                // Quick checks first (a short job), then the steady poll.
                let waited = chrono::Utc::now().timestamp_millis() - wait.since_ms;
                std::thread::sleep(if waited < 30_000 { std::time::Duration::from_secs(1) } else { JOB_POLL });
            };
            let archived = workspace.chat(&chat_id).ok().flatten().is_none_or(|chat| chat.archived);
            if !archived {
                let text = job_wake_text(&wait, receipt.as_deref());
                let id = mast_proto::work_outline::derive_id(&format!("{chat_id}:{}", wait.name), "job-wake");
                for attempt in 0..6 {
                    let sent = handle.block_on(doc_host.queue_user_message(&chat_id, Some(id.as_str()), &text, Vec::new(), true, None));
                    if sent.is_ok() {
                        break;
                    }
                    if attempt < 5 {
                        std::thread::sleep(std::time::Duration::from_secs(2));
                    }
                }
            }
            forget_job(&chat_id, &wait.name);
        });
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
}
