//! Per-session on-disk event journal (port of zeron's `run-journal.ts`, JSONL-shaped).
//!
//! One append-only JSONL file per chat under `{data_dir}/journals/{chat_id}.jsonl`; each
//! line is `{"seq": n, "ts": epoch_millis, "event": AgentEvent}` with a monotonically increasing `seq`. The
//! journal is the durable replay source for live streams (`Subscribe` = replay then tail
//! the broadcast hub) and the crash-recovery gauge: a journal whose LAST event is not
//! `Done` belongs to a run that died mid-stream — boot recovery stamps its doc entry
//! `aborted` and closes the journal with a synthetic `Done`.
//!
//! Bounded-window compaction is deferred (whole file kept for now, per M2 scope); a torn
//! trailing line from a crash mid-write is tolerated everywhere.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};

use mast_proto::{AgentEvent, InstructionRevisionPin, InterruptedOutcome, InterruptedRun};

#[derive(Debug, thiserror::Error)]
pub enum JournalError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
}

/// One question a run showed the user and had not had answered. Written when
/// the question is shown, removed when it is answered or settled, and kept
/// through an engine restart so boot recovery can show it again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingApprovalRecord {
    pub request_id: String,
    /// Epoch milliseconds when the question was shown.
    pub asked_at_ms: i64,
    pub questions: Vec<mast_proto::UserInputQuestion>,
    /// Set once the user answers a question boot recovery showed again,
    /// while other restored questions of the same chat are still open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answers: Option<Vec<mast_proto::UserInputAnswer>>,
    /// Boot recovery showed it again: the run that asked it is gone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restored: bool,
    /// The harness whose run asked, for the approval history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<mast_proto::HarnessId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JournalLine {
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts: Option<u64>,
    /// User messages whose turn ended with this event. Journal metadata only;
    /// replay continues to expose the same AgentEvent wire shape.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub message_ids: Vec<String>,
    /// Internal outcome markers are not part of the public event stream.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub internal: bool,
    /// Identity of an observed terminal event; only an explicit commit for
    /// this exact observation authorizes a scheduled-run outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_id: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outcome_committed: bool,
    pub event: AgentEvent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MessageOutcomeEvidence {
    Committed(mast_proto::DoneStatus),
    Uncommitted,
}

struct ChatJournal {
    file: File,
    next_seq: u64,
    last_timestamp: u64,
    /// True when the file ends without a newline (torn write) — the next append
    /// starts with one so the torn line stays isolated.
    needs_newline: bool,
}

/// Append-only JSONL journal store, one file per chat.
pub struct RunJournal {
    dir: PathBuf,
    open_files: Mutex<HashMap<String, ChatJournal>>,
    #[cfg(debug_assertions)]
    outcome_fault: std::sync::atomic::AtomicU8,
    /// Serializes read-modify-write of the instruction sidecars.
    instruction_lock: Mutex<()>,
}

/// Turn pins kept per chat (oldest dropped first): enough for every Turn a
/// crash, retry, or queue promotion can still revive.
const INSTRUCTION_TURNS_KEPT: usize = 256;

/// Host-local Work Outline delivery record for one chat
/// (`<journals>/<chat>.instructions.json`, `m0-instruction-delivery.md` 7):
/// which revision each Turn was pinned to and which revision the chat's
/// native session actually received. Engine-built follow-up runs (crash
/// recovery, retries, steer fallbacks, queue promotion after a restart) take
/// their revision from here, never from the newest revision.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstructionSidecar {
    /// Native session the `applied` field describes.
    #[serde(default)]
    pub native_session_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    /// What that native session received (`None`: no instructions).
    #[serde(default)]
    pub applied: Option<InstructionRevisionPin>,
    /// Turn pins by user message id, oldest first.
    #[serde(default)]
    pub turns: Vec<InstructionTurnPin>,
    /// Skill files read by this chat and the last mtime observed or announced.
    #[serde(default)]
    pub skill_mtimes: std::collections::BTreeMap<PathBuf, u128>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstructionTurnPin {
    pub message_id: String,
    pub pin: InstructionRevisionPin,
    /// The user confirmed that this Turn may start a fresh native session
    /// to apply `pin` (`FreshSession` harnesses). Kept until the Turn's
    /// session starts, so a crash or restart before `SessionStarted` revives
    /// the Turn without asking again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub context_reset_confirmed: bool,
}

impl InstructionSidecar {
    pub fn turn(&self, message_id: &str) -> Option<&InstructionRevisionPin> {
        self.turns
            .iter()
            .rev()
            .find(|t| t.message_id == message_id)
            .map(|t| &t.pin)
    }
}

impl RunJournal {
    pub(crate) fn store_root(&self) -> Option<&Path> {
        self.dir.parent()
    }

    pub fn record_skill_read(&self, chat_id: &str, path: &Path) -> Result<(), JournalError> {
        let Some(mtime) = skill_mtime(path) else { return Ok(()); };
        self.update_instruction_sidecar(chat_id, |sidecar| {
            sidecar.skill_mtimes.insert(path.to_owned(), mtime) != Some(mtime)
        })
    }

    pub fn pending_skill_changes(&self, chat_id: &str) -> Vec<(PathBuf, u128)> {
        self.instruction_sidecar(chat_id).unwrap_or_default().skill_mtimes.into_iter()
            .filter_map(|(path, observed)| skill_mtime(&path).filter(|mtime| *mtime > observed).map(|mtime| (path, mtime)))
            .collect()
    }

    pub fn acknowledge_skill_changes(&self, chat_id: &str, changes: &[(PathBuf, u128)]) -> Result<(), JournalError> {
        self.update_instruction_sidecar(chat_id, |sidecar| {
            let mut updated = false;
            for (path, mtime) in changes {
                if let Some(observed) = sidecar.skill_mtimes.get_mut(path) && *mtime > *observed {
                    *observed = *mtime;
                    updated = true;
                }
            }
            updated
        })
    }
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, JournalError> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            open_files: Mutex::new(HashMap::new()),
            #[cfg(debug_assertions)]
            outcome_fault: std::sync::atomic::AtomicU8::new(0),
            instruction_lock: Mutex::new(()),
        })
    }

    fn instructions_path(&self, chat_id: &str) -> PathBuf {
        self.dir
            .join(format!("{}.instructions.json", sanitize_id(chat_id)))
    }

    /// The chat's instruction sidecar, if one was ever written.
    pub fn instruction_sidecar(&self, chat_id: &str) -> Option<InstructionSidecar> {
        let bytes = std::fs::read(self.instructions_path(chat_id)).ok()?;
        match serde_json::from_slice(&bytes) {
            Ok(sidecar) => Some(sidecar),
            Err(err) => {
                tracing::warn!(chat = %chat_id, error = %err, "unreadable instruction sidecar");
                None
            }
        }
    }

    /// The revision a Turn (by user message id) was pinned to.
    pub fn instruction_turn(
        &self,
        chat_id: &str,
        message_id: &str,
    ) -> Option<InstructionRevisionPin> {
        self.instruction_sidecar(chat_id)?.turn(message_id).cloned()
    }

    /// Record a Turn's pin BEFORE its run spawns (fsynced), so a crash at any
    /// later point revives the Turn with exactly this revision. A context
    /// reset confirmation for the same pin is sticky until
    /// [`Self::clear_instruction_turn_reset_confirmation`].
    pub fn note_instruction_turn(
        &self,
        chat_id: &str,
        message_id: &str,
        pin: &InstructionRevisionPin,
        context_reset_confirmed: bool,
    ) -> Result<(), JournalError> {
        self.update_instruction_sidecar(chat_id, |sidecar| {
            let existing = sidecar
                .turns
                .iter()
                .rev()
                .find(|t| t.message_id == message_id)
                .filter(|t| t.pin == *pin)
                .map(|t| t.context_reset_confirmed);
            if existing.is_some_and(|confirmed| confirmed || !context_reset_confirmed) {
                return false;
            }
            sidecar.turns.retain(|t| t.message_id != message_id);
            sidecar.turns.push(InstructionTurnPin {
                message_id: message_id.to_string(),
                pin: pin.clone(),
                context_reset_confirmed,
            });
            let excess = sidecar.turns.len().saturating_sub(INSTRUCTION_TURNS_KEPT);
            sidecar.turns.drain(..excess);
            true
        })
    }

    /// Whether the Turn's user confirmed a context reset for exactly `pin`.
    pub fn instruction_turn_reset_confirmed(
        &self,
        chat_id: &str,
        message_id: &str,
        pin: &InstructionRevisionPin,
    ) -> bool {
        self.instruction_sidecar(chat_id).is_some_and(|sidecar| {
            sidecar
                .turns
                .iter()
                .rev()
                .find(|t| t.message_id == message_id)
                .is_some_and(|t| t.pin == *pin && t.context_reset_confirmed)
        })
    }

    /// The Turn's session started: its context reset is spent.
    pub fn clear_instruction_turn_reset_confirmation(
        &self,
        chat_id: &str,
        message_id: &str,
    ) -> Result<(), JournalError> {
        if self.instruction_sidecar(chat_id).is_none() {
            return Ok(());
        }
        self.update_instruction_sidecar(chat_id, |sidecar| {
            let mut changed = false;
            for turn in sidecar
                .turns
                .iter_mut()
                .filter(|t| t.message_id == message_id && t.context_reset_confirmed)
            {
                turn.context_reset_confirmed = false;
                changed = true;
            }
            changed
        })
    }

    /// Record what a native session received (on `SessionStarted`).
    pub fn note_instruction_session(
        &self,
        chat_id: &str,
        native_session_id: &str,
        cwd: &str,
        applied: Option<&InstructionRevisionPin>,
    ) -> Result<(), JournalError> {
        self.update_instruction_sidecar(chat_id, |sidecar| {
            let next = (
                Some(native_session_id.to_string()),
                Some(cwd.to_string()),
                applied.cloned(),
            );
            if (
                sidecar.native_session_id.clone(),
                sidecar.cwd.clone(),
                sidecar.applied.clone(),
            ) == next
            {
                return false;
            }
            (sidecar.native_session_id, sidecar.cwd, sidecar.applied) = next;
            true
        })
    }

    fn update_instruction_sidecar(
        &self,
        chat_id: &str,
        update: impl FnOnce(&mut InstructionSidecar) -> bool,
    ) -> Result<(), JournalError> {
        let _guard = self
            .instruction_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut sidecar = self.instruction_sidecar(chat_id).unwrap_or_default();
        if !update(&mut sidecar) {
            return Ok(());
        }
        let path = self.instructions_path(chat_id);
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        {
            let mut file = File::create(&tmp)?;
            file.write_all(&serde_json::to_vec(&sidecar)?)?;
            file.sync_all()?;
        }
        std::fs::rename(&tmp, &path).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })?;
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, ChatJournal>> {
        self.open_files
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn path_for(&self, chat_id: &str) -> PathBuf {
        self.dir.join(format!("{}.jsonl", sanitize_id(chat_id)))
    }

    fn attempts_path(&self, chat_id: &str) -> PathBuf {
        self.dir.join(format!("{}.resume", sanitize_id(chat_id)))
    }

    fn interrupted_path(&self, chat_id: &str) -> PathBuf {
        self.dir
            .join(format!("{}.interrupted", sanitize_id(chat_id)))
    }

    fn model_checked_path(&self, chat_id: &str) -> PathBuf {
        self.dir
            .join(format!("{}.modelchecked", sanitize_id(chat_id)))
    }

    /// Journal size in bytes (append-only, so growth means new events).
    pub fn byte_len(&self, chat_id: &str) -> u64 {
        std::fs::metadata(self.path_for(chat_id)).map_or(0, |m| m.len())
    }

    /// Journal length at which the actual-model backfill last found no model.
    pub fn model_checked_len(&self, chat_id: &str) -> Option<u64> {
        std::fs::read_to_string(self.model_checked_path(chat_id))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    /// Record "checked at this length, no model" in a sidecar (never the journal).
    pub fn mark_model_checked(&self, chat_id: &str, len: u64) {
        if let Err(err) = std::fs::write(self.model_checked_path(chat_id), len.to_string()) {
            tracing::warn!(chat = %chat_id, error = %err, "model-checked marker write failed");
        }
    }

    fn graceful_restart_path(&self, chat_id: &str) -> PathBuf {
        self.dir.join(format!("{}.restart", sanitize_id(chat_id)))
    }

    /// Stable Mast-owned working directory for a project-less chat. Keeping
    /// this beside (rather than inside) `journals/` lets journal scans remain
    /// file-only and gives every chat its own sandbox root.
    pub(crate) fn projectless_cwd(&self, chat_id: &str) -> Result<PathBuf, JournalError> {
        let profile_root = self.dir.parent().unwrap_or(&self.dir);
        let cwd = profile_root.join("projectless").join(sanitize_id(chat_id));
        std::fs::create_dir_all(&cwd)?;
        Ok(cwd)
    }

    /// Mark a turn that the application interrupted only because it is
    /// shutting down. Unlike an explicit user Stop, this turn should be
    /// picked back up on the next boot even though graceful interruption
    /// leaves a terminal `Done { interrupted }` in the journal.
    pub fn mark_graceful_restart(&self, chat_id: &str) {
        let marked_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .to_string();
        if let Err(err) = std::fs::write(self.graceful_restart_path(chat_id), marked_at) {
            tracing::warn!(chat = %chat_id, error = %err, "restart-resume marker write failed");
        }
    }

    pub fn clear_graceful_restart(&self, chat_id: &str) {
        let _ = std::fs::remove_file(self.graceful_restart_path(chat_id));
    }

    pub fn graceful_restart_marked(&self, chat_id: &str) -> bool {
        self.graceful_restart_path(chat_id).is_file()
    }

    pub fn graceful_restart_marked_at(&self, chat_id: &str) -> Option<i64> {
        std::fs::read_to_string(self.graceful_restart_path(chat_id))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    /// Chats whose in-flight turn was interrupted by graceful application
    /// shutdown. Marker names use the same conservative chat-id encoding as
    /// journals; production chat ids are UUIDs, so the stem is the id.
    pub fn graceful_restart_sessions(&self) -> Result<Vec<String>, JournalError> {
        let mut marked = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("restart") {
                continue;
            }
            if let Some(chat_id) = path.file_stem().and_then(|s| s.to_str()) {
                marked.push(chat_id.to_string());
            }
        }
        marked.sort();
        Ok(marked)
    }

    fn pending_approvals_path(&self, chat_id: &str) -> PathBuf {
        self.dir.join(format!("{}.approvals", sanitize_id(chat_id)))
    }

    /// The questions a chat's run left waiting for an answer, oldest first.
    /// The doc closes a question when its turn ends, so only this record
    /// shows that one was still open when the engine stopped.
    pub fn pending_approvals(&self, chat_id: &str) -> Vec<PendingApprovalRecord> {
        std::fs::read(self.pending_approvals_path(chat_id))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Change a chat's open-question record in one locked, atomic write. An
    /// empty record removes the file.
    pub fn update_pending_approvals<T>(
        &self,
        chat_id: &str,
        update: impl FnOnce(&mut Vec<PendingApprovalRecord>) -> T,
    ) -> T {
        let _guard = self
            .instruction_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut records = self.pending_approvals(chat_id);
        let before = records.clone();
        let out = update(&mut records);
        if records == before {
            return out;
        }
        let path = self.pending_approvals_path(chat_id);
        let written = if records.is_empty() {
            match std::fs::remove_file(&path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
                _ => Ok(()),
            }
        } else {
            (|| -> Result<(), JournalError> {
                let tmp = path.with_extension(format!("approvals.{}.tmp", std::process::id()));
                {
                    let mut file = File::create(&tmp)?;
                    file.write_all(&serde_json::to_vec(&records)?)?;
                    file.sync_all()?;
                }
                std::fs::rename(&tmp, &path).inspect_err(|_| {
                    let _ = std::fs::remove_file(&tmp);
                })?;
                Ok(())
            })()
        };
        if let Err(error) = written {
            tracing::warn!(chat = %chat_id, %error, "open-question record write failed");
        }
        out
    }

    /// Remember a question the user has been shown and not yet answered.
    pub fn note_pending_approval(&self, chat_id: &str, record: PendingApprovalRecord) {
        self.update_pending_approvals(chat_id, |records| {
            records.retain(|existing| existing.request_id != record.request_id);
            records.push(record);
        });
    }

    /// Forget one answered or settled question.
    pub fn forget_pending_approval(&self, chat_id: &str, request_id: &str) -> Option<PendingApprovalRecord> {
        self.update_pending_approvals(chat_id, |records| {
            let index = records.iter().position(|record| record.request_id == request_id)?;
            Some(records.remove(index))
        })
    }

    pub fn clear_pending_approvals(&self, chat_id: &str) {
        self.update_pending_approvals(chat_id, std::mem::take);
    }

    /// Chats with an open-question record, so boot recovery can reach a chat
    /// whose journal and restart marker were already settled.
    pub fn pending_approval_sessions(&self) -> Result<Vec<String>, JournalError> {
        let mut chats = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("approvals") {
                continue;
            }
            if let Some(chat_id) = path.file_stem().and_then(|s| s.to_str()) {
                chats.push(chat_id.to_string());
            }
        }
        chats.sort();
        Ok(chats)
    }

    /// Record that boot recovery found `chat_id`'s turn interrupted and what
    /// it did about it (see [`InterruptedOutcome`]). Replaces any earlier entry.
    pub fn note_interrupted(&self, chat_id: &str, outcome: InterruptedOutcome, at_ms: i64) {
        let entry = InterruptedRun {
            chat_id: chat_id.to_owned(),
            interrupted_at_ms: at_ms,
            outcome,
        };
        let written = serde_json::to_vec(&entry)
            .map_err(std::io::Error::other)
            .and_then(|bytes| std::fs::write(self.interrupted_path(chat_id), bytes));
        if let Err(err) = written {
            tracing::warn!(chat = %chat_id, error = %err, "interrupted-run ledger write failed");
        }
    }

    pub fn clear_interrupted(&self, chat_id: &str) {
        let _ = std::fs::remove_file(self.interrupted_path(chat_id));
    }

    /// A recovered turn is outstanding until it completes or is dismissed.
    pub(crate) fn has_interrupted_turn(&self, chat_id: &str) -> bool {
        self.interrupted_path(chat_id).try_exists().unwrap_or(true)
            || self.graceful_restart_path(chat_id).try_exists().unwrap_or(true)
    }

    /// The ledger, oldest first. Unreadable entries are skipped.
    pub fn interrupted_runs(&self) -> Vec<InterruptedRun> {
        let Ok(dir) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut runs: Vec<InterruptedRun> = dir
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("interrupted"))
            .filter_map(|path| serde_json::from_slice(&std::fs::read(path).ok()?).ok())
            .collect();
        runs.sort_by(|a, b| {
            (a.interrupted_at_ms, &a.chat_id).cmp(&(b.interrupted_at_ms, &b.chat_id))
        });
        runs
    }

    /// Auto-resume revival budget (zeron `resumeAttempt`/`MAX_AUTO_RESUME`):
    /// persisted beside the journal so a run that CRASHES THE ENGINE cannot
    /// revive itself in an infinite boot loop.
    pub fn resume_attempts(&self, chat_id: &str) -> u32 {
        std::fs::read_to_string(self.attempts_path(chat_id))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    }

    pub fn note_resume_attempt(&self, chat_id: &str) -> u32 {
        let next = self.resume_attempts(chat_id) + 1;
        if let Err(err) = std::fs::write(self.attempts_path(chat_id), next.to_string()) {
            tracing::warn!(chat = %chat_id, error = %err, "resume-attempt ledger write failed");
        }
        next
    }

    /// A cleanly completed turn resets the budget — only consecutive
    /// crash-revive-crash cycles exhaust it.
    pub fn clear_resume_attempts(&self, chat_id: &str) {
        let _ = std::fs::remove_file(self.attempts_path(chat_id));
    }

    /// Append one event; returns its journal seq.
    pub fn append(&self, chat_id: &str, event: &AgentEvent) -> Result<u64, JournalError> {
        self.append_for_messages(chat_id, event, &[])
    }

    pub fn append_for_messages(&self, chat_id: &str, event: &AgentEvent, message_ids: &[String]) -> Result<u64, JournalError> {
        self.append_record(chat_id, event, message_ids, false, None, false)
    }

    pub fn append_internal_outcome(&self, chat_id: &str, message_ids: &[String], status: mast_proto::DoneStatus) -> Result<u64, JournalError> {
        let event = AgentEvent::Done { status, result: None, error: None, session_id: None };
        self.append_record(chat_id, &event, message_ids, true, None, true)
    }

    pub(crate) fn append_observation(&self, chat_id: &str, event: &AgentEvent, message_ids: &[String], observation_id: &str, internal: bool) -> Result<u64, JournalError> {
        #[cfg(debug_assertions)]
        if self.outcome_fault.compare_exchange(1, 0, std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst).is_ok() {
            return Err(JournalError::Io(std::io::Error::other("injected failure before observation")));
        }
        self.append_record(chat_id, event, message_ids, internal, Some(observation_id), false)
    }

    pub(crate) fn commit_observation(&self, chat_id: &str, observation_id: &str) -> Result<(), JournalError> {
        #[cfg(debug_assertions)]
        if self.outcome_fault.compare_exchange(2, 0, std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst).is_ok() {
            return Err(JournalError::Io(std::io::Error::other("injected failure before commit")));
        }
        // The commit is appended after its observation, so the newest line
        // carrying this observation id decides: a commit means done, the
        // observation itself means the commit is still owed. The scan stops
        // at that line instead of parsing the whole journal; an unknown
        // observation reads back through the file.
        let observed = find_rev_lines(&self.path_for(chat_id), |line| {
            (line.observation_id.as_deref() == Some(observation_id)).then_some(line)
        })?
        .ok_or_else(|| JournalError::Io(std::io::Error::other("turn observation not found")))?;
        if observed.outcome_committed {
            return Ok(());
        }
        if !matches!(&observed.event, AgentEvent::Done { .. }) {
            return Err(JournalError::Io(std::io::Error::other("turn observation is not terminal")));
        }
        self.append_record(chat_id, &observed.event, &observed.message_ids, true, Some(observation_id), true)?;
        Ok(())
    }

    fn append_record(&self, chat_id: &str, event: &AgentEvent, message_ids: &[String], internal: bool, observation_id: Option<&str>, outcome_committed: bool) -> Result<u64, JournalError> {
        let mut files = self.lock();
        if !files.contains_key(chat_id) {
            // Bound the open-fd set: entries were never removed, so every chat
            // ever run held a descriptor for the process lifetime. Dropping is
            // safe — the next append reopens and rescans the tail. The cap
            // comfortably exceeds concurrent runs, so eviction stays rare.
            const OPEN_FILE_CAP: usize = 16;
            if files.len() >= OPEN_FILE_CAP {
                files.clear();
            }
            let path = self.path_for(chat_id);
            let (next_seq, last_timestamp, needs_newline) = scan_tail(&path)?;
            let file = OpenOptions::new().create(true).append(true).open(&path)?;
            files.insert(
                chat_id.to_string(),
                ChatJournal {
                    file,
                    next_seq,
                    last_timestamp,
                    needs_newline,
                },
            );
        }
        // Entry guaranteed present; avoid unwrap in a library path regardless.
        let Some(journal) = files.get_mut(chat_id) else {
            return Err(JournalError::Io(std::io::Error::other(
                "journal entry vanished under lock",
            )));
        };
        let seq = journal.next_seq;
        let timestamp = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis().min(u64::MAX as u128) as u64)
            .max(journal.last_timestamp);
        let line = serde_json::to_string(&JournalLine {
            seq,
            ts: Some(timestamp),
            message_ids: message_ids.to_vec(),
            internal,
            observation_id: observation_id.map(str::to_owned),
            outcome_committed,
            event: event.clone(),
        })?;
        let mut buf = Vec::with_capacity(line.len() + 2);
        if journal.needs_newline {
            buf.push(b'\n');
        }
        buf.extend_from_slice(line.as_bytes());
        buf.push(b'\n');
        journal.file.write_all(&buf)?;
        journal.needs_newline = false;
        journal.next_seq = seq + 1;
        journal.last_timestamp = timestamp;
        #[cfg(debug_assertions)]
        if observation_id.is_some() && !outcome_committed && self.outcome_fault.compare_exchange(3, 0, std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst).is_ok() {
            return Err(JournalError::Io(std::io::Error::other("injected observation flush failure")));
        }
        journal.file.flush()?;
        if observation_id.is_some() {
            journal.file.sync_data()?;
        }
        Ok(seq)
    }

    #[cfg(debug_assertions)]
    pub(crate) fn test_outcome_fault(&self, fault: u8) {
        self.outcome_fault.store(fault, std::sync::atomic::Ordering::SeqCst);
    }

    /// Events with `seq > after_seq`, in order. A cursor ahead of the last issued seq is
    /// from a previous era (file replaced) — falls back to a full replay, mirroring zeron.
    pub fn replay(
        &self,
        chat_id: &str,
        after_seq: u64,
    ) -> Result<Vec<(u64, AgentEvent)>, JournalError> {
        Ok(self.replay_records(chat_id, after_seq)?.into_iter().filter(|record| !record.internal)
            .map(|record| {
                let mut event = record.event;
                // Session identity is journal metadata; keep replay consistent
                // with the live event stream consumed by the UI.
                if let AgentEvent::SessionStarted { chat_id, space_id, .. } = &mut event {
                    *chat_id = None;
                    *space_id = None;
                }
                (record.seq, event)
            }).collect())
    }

    /// Journal records including their optional epoch-millisecond timestamp.
    /// Records written before timestamps were introduced have no timestamp.
    pub fn replay_records(
        &self,
        chat_id: &str,
        after_seq: u64,
    ) -> Result<Vec<JournalLine>, JournalError> {
        let all = read_lines(&self.path_for(chat_id))?;
        let last_seq = all.last().map(|record| record.seq).unwrap_or(0);
        let from = if after_seq > last_seq { 0 } else { after_seq };
        Ok(all.into_iter().filter(|record| record.seq > from).collect())
    }

    /// Terminal status for this specific user message, never a previous turn.
    pub fn message_outcome(&self, chat_id: &str, message_id: &str) -> Result<Option<mast_proto::DoneStatus>, JournalError> {
        Ok(match self.message_outcome_evidence(chat_id, message_id)? {
            Some(MessageOutcomeEvidence::Committed(status)) => Some(status),
            _ => None,
        })
    }

    pub(crate) fn message_outcome_evidence(&self, chat_id: &str, message_id: &str) -> Result<Option<MessageOutcomeEvidence>, JournalError> {
        // Newest first, so the scan ends at the message's latest outcome. A
        // message with no outcome yet still reads back through the file.
        find_rev_lines(&self.path_for(chat_id), |line| {
            if !line.message_ids.iter().any(|id| id == message_id) { return None; }
            match line.event {
                AgentEvent::Done { .. } if line.observation_id.is_some() && !line.outcome_committed => Some(MessageOutcomeEvidence::Uncommitted),
                AgentEvent::Done { status, .. } => Some(MessageOutcomeEvidence::Committed(status)),
                _ => None,
            }
        })
    }

    /// The last event in a chat's journal, if any (ignores a torn tail line).
    pub fn last_event(&self, chat_id: &str) -> Result<Option<(u64, AgentEvent)>, JournalError> {
        let path = self.path_for(chat_id);
        if !path.exists() {
            return Ok(None);
        }
        last_valid_line(&path)
    }

    /// The first `Some` of `f` over a chat's events, newest first, reading
    /// only as much of the file as the search needs.
    pub fn find_rev<R>(
        &self,
        chat_id: &str,
        f: impl FnMut(u64, AgentEvent) -> Option<R>,
    ) -> Result<Option<R>, JournalError> {
        find_rev_in(&self.path_for(chat_id), f)
    }

    /// The events of the journal's final turn, in order: everything after the
    /// last `Done` that is not the journal's final event (exclusive), through
    /// the end. A journal with no such `Done` yields every event, like
    /// [`Self::replay`] from 0.
    pub fn replay_last_turn(&self, chat_id: &str) -> Result<Vec<(u64, AgentEvent)>, JournalError> {
        let mut turn: Vec<(u64, AgentEvent)> = Vec::new();
        self.find_rev(chat_id, |seq, event| {
            // The final event may itself be the turn's `Done`; any other
            // `Done` ends the previous turn.
            if !turn.is_empty() && matches!(event, AgentEvent::Done { .. }) {
                return Some(());
            }
            turn.push((seq, event));
            None
        })?;
        turn.reverse();
        Ok(turn)
    }

    /// Last filesystem modification time for a chat journal, in epoch millis.
    /// Recovery uses this to distinguish a response lost before persistence
    /// from a newer user message that was intentionally queued after the last
    /// completed journaled turn.
    pub fn modified_at_ms(&self, chat_id: &str) -> Option<i64> {
        let modified = std::fs::metadata(self.path_for(chat_id))
            .ok()?
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?;
        Some(modified.as_millis().min(i64::MAX as u128) as i64)
    }

    /// Crash-recovery scan: chat ids whose journal's last event is NOT a `Done` — their
    /// runs died mid-stream and need recovery (stamp `aborted`, close the journal).
    pub fn stale_sessions(&self) -> Result<Vec<String>, JournalError> {
        let mut stale = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(chat_id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let last = last_valid_line(&path)?;
            match last {
                Some((_, AgentEvent::Done { .. })) | None => {}
                Some(_) => stale.push(chat_id.to_string()),
            }
        }
        stale.sort();
        Ok(stale)
    }

    /// Remove every file this journal keeps for a purged chat: the event log
    /// and its resume, interrupted, restart, model-check and instruction
    /// sidecars. Idempotent: files already gone succeed. Every removal is
    /// attempted even if one fails, and the first failure is returned so the
    /// caller retries.
    pub fn purge(&self, chat_id: &str) -> Result<(), JournalError> {
        self.lock().remove(chat_id);
        let _sidecars = self.instruction_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let mut first_error = None;
        for path in [
            self.path_for(chat_id),
            self.attempts_path(chat_id),
            self.interrupted_path(chat_id),
            self.model_checked_path(chat_id),
            self.graceful_restart_path(chat_id),
            self.instructions_path(chat_id),
            self.pending_approvals_path(chat_id),
        ] {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        first_error.map_or(Ok(()), |error| Err(error.into()))
    }

    /// Remove a chat's journal file entirely (tests / future compaction).
    pub fn discard(&self, chat_id: &str) -> Result<(), JournalError> {
        self.lock().remove(chat_id);
        let path = self.path_for(chat_id);
        if path.exists() {
            std::fs::remove_file(path)?;
        }
        let _ = std::fs::remove_file(self.model_checked_path(chat_id));
        Ok(())
    }
}

fn skill_mtime(path: &Path) -> Option<u128> {
    std::fs::metadata(path).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok().map(|duration| duration.as_nanos())
}

/// Parse every valid line; malformed lines (torn tail writes) are skipped.
fn read_lines(path: &Path) -> Result<Vec<JournalLine>, JournalError> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out = Vec::new();
    for line in BufReader::new(file).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<JournalLine>(&line) {
            Ok(parsed) => out.push(parsed),
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "journal: skipping malformed line");
            }
        }
    }
    Ok(out)
}

/// Visit the file's lines from the last to the first, reading backwards in
/// chunks; `visit` returns `true` to stop. Cost is proportional to what is
/// visited, not to the file (journals reach tens of MB).
fn rev_lines(path: &Path, mut visit: impl FnMut(&[u8]) -> bool) -> Result<(), JournalError> {
    use std::io::{Read, Seek, SeekFrom};
    const CHUNK: u64 = 64 * 1024;
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let mut end = file.metadata()?.len();
    // Bytes of the line cut by the previous chunk boundary (its start is in
    // the chunk still to be read).
    let mut carried: Vec<u8> = Vec::new();
    loop {
        let start = end.saturating_sub(CHUNK);
        let mut buf = vec![0u8; (end - start) as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buf)?;
        buf.extend_from_slice(&carried);
        let mut region_end = buf.len();
        while let Some(newline) = buf[..region_end].iter().rposition(|b| *b == b'\n') {
            if visit(&buf[newline + 1..region_end]) {
                return Ok(());
            }
            region_end = newline;
        }
        if start == 0 {
            visit(&buf[..region_end]);
            return Ok(());
        }
        carried = buf[..region_end].to_vec();
        end = start;
    }
}

fn parse_journal_line(line: &[u8]) -> Option<(u64, AgentEvent)> {
    let line = line.trim_ascii();
    if line.is_empty() {
        return None;
    }
    serde_json::from_slice::<JournalLine>(line)
        .ok()
        // A commit repeats its observed event as durable metadata. It is not
        // another transcript turn or an additional crash-recovery boundary.
        .filter(|parsed| !(parsed.observation_id.is_some() && parsed.outcome_committed))
        .map(|parsed| (parsed.seq, parsed.event))
}

/// The first `Some` of `f` over the parseable events, newest first. A torn
/// tail line is skipped exactly as [`read_lines`] skips it.
fn find_rev_in<R>(
    path: &Path,
    mut f: impl FnMut(u64, AgentEvent) -> Option<R>,
) -> Result<Option<R>, JournalError> {
    let mut found = None;
    rev_lines(path, |line| {
        let Some((seq, event)) = parse_journal_line(line) else {
            return false;
        };
        found = f(seq, event);
        found.is_some()
    })?;
    Ok(found)
}

/// The first `Some` of `f` over the parseable journal lines, newest first,
/// reading only as far back as the search needs. A torn line is skipped
/// exactly as [`read_lines`] skips it. Unlike [`find_rev_in`], commit lines
/// are visited: they carry the durable outcome state.
fn find_rev_lines<R>(
    path: &Path,
    mut f: impl FnMut(JournalLine) -> Option<R>,
) -> Result<Option<R>, JournalError> {
    let mut found = None;
    rev_lines(path, |line| {
        let line = line.trim_ascii();
        if line.is_empty() {
            return false;
        }
        let Ok(parsed) = serde_json::from_slice::<JournalLine>(line) else {
            return false;
        };
        found = f(parsed);
        found.is_some()
    })?;
    Ok(found)
}

fn last_valid_line(path: &Path) -> Result<Option<(u64, AgentEvent)>, JournalError> {
    find_rev_in(path, |seq, event| Some((seq, event)))
}

/// Next seq (last valid seq + 1, starting at 1) and whether the file ends mid-line.
fn scan_tail(path: &Path) -> Result<(u64, u64, bool), JournalError> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((1, 0, false)),
        Err(e) => return Err(e.into()),
    };
    let len = file.metadata()?.len();
    let needs_newline = if len == 0 {
        false
    } else {
        let mut last = [0u8; 1];
        file.seek(SeekFrom::Start(len - 1))?;
        file.read_exact(&mut last)?;
        last[0] != b'\n'
    };
    drop(file);
    let mut last = None;
    rev_lines(path, |line| {
        last = serde_json::from_slice::<JournalLine>(line.trim_ascii()).ok();
        last.is_some()
    })?;
    let (next_seq, last_timestamp) = last.map(|line| (line.seq + 1, line.ts.unwrap_or(0))).unwrap_or((1, 0));
    Ok((next_seq, last_timestamp, needs_newline))
}

/// Journal (`.jsonl`) and resume-budget (`.resume`) paths for `chat_id` under an
/// arbitrary journals directory — profile import copies these files between
/// profiles without opening a `RunJournal`.
pub fn journal_paths(dir: &Path, chat_id: &str) -> (PathBuf, PathBuf) {
    let stem = sanitize_id(chat_id);
    (
        dir.join(format!("{stem}.jsonl")),
        dir.join(format!("{stem}.resume")),
    )
}

/// Chat ids become file names; anything outside a conservative set is replaced so a
/// hostile id cannot traverse paths. (Ids are uuids in practice.)
pub(crate) fn sanitize_id(chat_id: &str) -> String {
    chat_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mast_proto::DoneStatus;

    fn journal_line(seq: u64, text: &str) -> String {
        serde_json::to_string(&JournalLine {
            seq,
            ts: None,
            message_ids: Vec::new(),
            internal: false,
            observation_id: None,
            outcome_committed: false,
            event: AgentEvent::TextDelta { text: text.into() },
        })
        .unwrap()
    }

    fn open_approval(request_id: &str) -> PendingApprovalRecord {
        PendingApprovalRecord {
            request_id: request_id.into(),
            asked_at_ms: 1_000,
            questions: Vec::new(),
            answers: None,
            restored: false,
            harness: Some(mast_proto::HarnessId::Mock),
        }
    }

    #[test]
    fn open_approvals_round_trip_and_are_purged_with_the_chat() {
        let dir = tempfile::tempdir().unwrap();
        let journal = RunJournal::open(dir.path()).unwrap();
        assert!(journal.pending_approvals("chat").is_empty());
        journal.note_pending_approval("chat", open_approval("req-1"));
        journal.note_pending_approval("chat", open_approval("req-2"));
        let mut again = open_approval("req-1");
        again.restored = true;
        journal.note_pending_approval("chat", again.clone());
        let records = journal.pending_approvals("chat");
        assert_eq!(records.len(), 2, "a repeat note replaces the record");
        assert!(records.contains(&again));
        // A fresh handle reads the same file.
        let reopened = RunJournal::open(dir.path()).unwrap();
        assert_eq!(reopened.pending_approvals("chat").len(), 2);
        assert_eq!(reopened.pending_approval_sessions().unwrap(), vec!["chat".to_string()]);

        assert_eq!(journal.forget_pending_approval("chat", "req-2").map(|r| r.request_id), Some("req-2".into()));
        assert_eq!(journal.forget_pending_approval("chat", "req-2"), None);
        journal.purge("chat").unwrap();
        assert!(journal.pending_approvals("chat").is_empty());
        assert!(journal.pending_approval_sessions().unwrap().is_empty());
    }

    #[test]
    fn the_last_forgotten_approval_removes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let journal = RunJournal::open(dir.path()).unwrap();
        journal.note_pending_approval("chat", open_approval("req-1"));
        assert!(journal.pending_approvals_path("chat").exists());
        journal.forget_pending_approval("chat", "req-1");
        assert!(!journal.pending_approvals_path("chat").exists());
        journal.note_pending_approval("chat", open_approval("req-1"));
        journal.clear_pending_approvals("chat");
        assert!(!journal.pending_approvals_path("chat").exists());
    }

    #[test]
    fn terminal_outcome_is_scoped_to_message_after_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let journal = RunJournal::open(dir.path()).unwrap();
        let done = AgentEvent::Done { status: DoneStatus::Completed, result: None, error: None, session_id: None };
        journal.append("chat", &done).unwrap(); // Legacy chat-wide Done.
        journal.append_for_messages("chat", &done, &["first".into()]).unwrap();
        drop(journal);
        let journal = RunJournal::open(dir.path()).unwrap();
        assert_eq!(journal.message_outcome("chat", "first").unwrap(), Some(DoneStatus::Completed));
        assert_eq!(journal.message_outcome("chat", "second").unwrap(), None);
        journal.append_internal_outcome("chat", &["second".into()], DoneStatus::Interrupted).unwrap();
        assert_eq!(journal.message_outcome("chat", "second").unwrap(), Some(DoneStatus::Interrupted));
        assert_eq!(journal.replay("chat", 0).unwrap().len(), 2);
    }

    #[test]
    fn replay_last_turn_and_find_rev_read_from_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let journal = RunJournal::open(dir.path()).unwrap();
        let done = || AgentEvent::Done {
            status: DoneStatus::Completed,
            result: None,
            error: None,
            session_id: None,
        };
        let text = |t: &str| AgentEvent::TextDelta { text: t.into() };
        // Two completed turns and a third still running.
        for event in [
            text("a1"),
            text("a2"),
            done(),
            text("b1"),
            done(),
            text("c1"),
            text("c2"),
        ] {
            journal.append("chat", &event).unwrap();
        }
        let seqs =
            |events: Vec<(u64, AgentEvent)>| events.into_iter().map(|(s, _)| s).collect::<Vec<_>>();
        // The third turn is still open.
        assert_eq!(seqs(journal.replay_last_turn("chat").unwrap()), vec![6, 7]);
        journal.append("chat", &done()).unwrap();
        assert_eq!(
            seqs(journal.replay_last_turn("chat").unwrap()),
            vec![6, 7, 8]
        );
        // A journal with a single turn yields everything.
        journal.append("solo", &text("x")).unwrap();
        journal.append("solo", &done()).unwrap();
        assert_eq!(seqs(journal.replay_last_turn("solo").unwrap()), vec![1, 2]);
        assert!(journal.replay_last_turn("missing").unwrap().is_empty());
        // find_rev walks newest first and stops at the first hit.
        let mut visited = 0;
        let hit = journal
            .find_rev("chat", |seq, event| {
                visited += 1;
                matches!(event, AgentEvent::TextDelta { ref text } if text == "b1").then_some(seq)
            })
            .unwrap();
        assert_eq!(hit, Some(4));
        assert_eq!(visited, 5);
    }

    /// The backwards tail scan must agree with a full parse for every shape of
    /// file: empty, torn tail, blank lines, garbage in the middle, and lines
    /// longer than the scan's chunk size.
    #[test]
    fn last_valid_line_matches_a_full_parse() {
        let dir = tempfile::tempdir().unwrap();
        let big = "x".repeat(200_000);
        let cases: Vec<(&str, Vec<String>)> = vec![
            ("empty", vec![]),
            ("one", vec![journal_line(1, "a")]),
            (
                "many",
                (1..=500).map(|i| journal_line(i, "hello")).collect(),
            ),
            (
                "torn tail",
                vec![
                    journal_line(1, "a"),
                    journal_line(2, "b"),
                    "{\"seq\":3,\"ev".into(),
                ],
            ),
            (
                "garbage tail",
                vec![
                    journal_line(1, "a"),
                    "not json".into(),
                    "".into(),
                    "  ".into(),
                ],
            ),
            (
                "huge lines",
                vec![
                    journal_line(1, "a"),
                    journal_line(2, &big),
                    journal_line(3, &big),
                ],
            ),
            (
                "huge torn tail",
                vec![
                    journal_line(1, "a"),
                    journal_line(2, &big),
                    journal_line(3, &big)[..150_000].to_string(),
                ],
            ),
            ("only garbage", vec!["nope".into(), "also nope".into()]),
        ];
        for (name, lines) in cases {
            for trailing_newline in [true, false] {
                let path = dir.path().join(format!("{name}-{trailing_newline}.jsonl"));
                let mut body = lines.join("\n");
                if trailing_newline && !lines.is_empty() {
                    body.push('\n');
                }
                std::fs::write(&path, &body).unwrap();
                let expected = read_lines(&path).unwrap().into_iter().next_back();
                let got = last_valid_line(&path).unwrap();
                assert_eq!(
                    got.as_ref().map(|(seq, _)| *seq),
                    expected.as_ref().map(|record| record.seq),
                    "{name} trailing_newline={trailing_newline}"
                );
                let (next, _, needs_newline) = scan_tail(&path).unwrap();
                assert_eq!(next, expected.map_or(1, |record| record.seq + 1), "{name}");
                assert_eq!(
                    needs_newline,
                    !body.is_empty() && !body.ends_with('\n'),
                    "{name}"
                );
            }
        }
        assert!(
            last_valid_line(&dir.path().join("missing.jsonl"))
                .unwrap()
                .is_none()
        );
    }

    fn pin(id: &str) -> InstructionRevisionPin {
        InstructionRevisionPin {
            revision_id: id.into(),
            revision_hash: format!("{id}-hash"),
        }
    }

    #[test]
    fn skill_change_notice_is_delivered_once_per_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("planner");
        std::fs::create_dir(&skill_dir).unwrap();
        let path = skill_dir.join("SKILL.md");
        std::fs::write(&path, "skill").unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let base = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        file.set_times(std::fs::FileTimes::new().set_modified(base)).unwrap();
        let journal = RunJournal::open(dir.path().join("journals")).unwrap();
        journal.record_skill_read("chat", &path).unwrap();
        assert!(journal.pending_skill_changes("chat").is_empty());
        file.set_times(std::fs::FileTimes::new().set_modified(base + std::time::Duration::from_secs(1))).unwrap();
        let changes = journal.pending_skill_changes("chat");
        assert_eq!(changes.len(), 1);
        assert_eq!(journal.pending_skill_changes("chat"), changes);
        journal.acknowledge_skill_changes("chat", &changes).unwrap();
        assert!(journal.pending_skill_changes("chat").is_empty());
        let reopened = RunJournal::open(dir.path().join("journals")).unwrap();
        assert!(reopened.pending_skill_changes("chat").is_empty());
        file.set_times(std::fs::FileTimes::new().set_modified(base + std::time::Duration::from_secs(2))).unwrap();
        assert_eq!(reopened.pending_skill_changes("chat").len(), 1);
    }

    #[test]
    fn instruction_sidecar_records_turn_pins_and_the_applied_revision() {
        let dir = tempfile::tempdir().unwrap();
        let journal = RunJournal::open(dir.path()).unwrap();
        assert!(journal.instruction_sidecar("chat").is_none());
        journal
            .note_instruction_turn("chat", "m1", &pin("a"), false)
            .unwrap();
        journal
            .note_instruction_session("chat", "native-1", "/w", Some(&pin("a")))
            .unwrap();
        journal
            .note_instruction_turn("chat", "m2", &pin("b"), false)
            .unwrap();
        // Survives a reopen (a restart).
        let journal = RunJournal::open(dir.path()).unwrap();
        assert_eq!(journal.instruction_turn("chat", "m1"), Some(pin("a")));
        assert_eq!(journal.instruction_turn("chat", "m2"), Some(pin("b")));
        assert_eq!(journal.instruction_turn("chat", "m3"), None);
        let sidecar = journal.instruction_sidecar("chat").unwrap();
        assert_eq!(sidecar.native_session_id.as_deref(), Some("native-1"));
        assert_eq!(sidecar.applied, Some(pin("a")));
        // Not a journal: scans for stale runs ignore it.
        assert!(journal.stale_sessions().unwrap().is_empty());
    }

    #[test]
    fn a_turn_context_reset_confirmation_is_sticky_until_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let journal = RunJournal::open(dir.path()).unwrap();
        journal
            .note_instruction_turn("chat", "m1", &pin("b"), true)
            .unwrap();
        // A later unconfirmed write of the same pin (a retry) keeps it.
        journal
            .note_instruction_turn("chat", "m1", &pin("b"), false)
            .unwrap();
        let journal = RunJournal::open(dir.path()).unwrap();
        assert!(journal.instruction_turn_reset_confirmed("chat", "m1", &pin("b")));
        assert!(!journal.instruction_turn_reset_confirmed("chat", "m1", &pin("c")));
        assert!(!journal.instruction_turn_reset_confirmed("chat", "m2", &pin("b")));
        journal
            .clear_instruction_turn_reset_confirmation("chat", "m1")
            .unwrap();
        assert!(!journal.instruction_turn_reset_confirmed("chat", "m1", &pin("b")));
        assert_eq!(journal.instruction_turn("chat", "m1"), Some(pin("b")));
        // A different pin replaces the entry with its own confirmation.
        journal
            .note_instruction_turn("chat", "m1", &pin("c"), true)
            .unwrap();
        assert!(journal.instruction_turn_reset_confirmed("chat", "m1", &pin("c")));
    }

    #[test]
    fn instruction_turn_pins_are_bounded_oldest_first() {
        let dir = tempfile::tempdir().unwrap();
        let journal = RunJournal::open(dir.path()).unwrap();
        for i in 0..(INSTRUCTION_TURNS_KEPT + 3) {
            journal
                .note_instruction_turn("chat", &format!("m{i}"), &pin("a"), false)
                .unwrap();
        }
        let sidecar = journal.instruction_sidecar("chat").unwrap();
        assert_eq!(sidecar.turns.len(), INSTRUCTION_TURNS_KEPT);
        assert!(sidecar.turn("m0").is_none());
        assert!(
            sidecar
                .turn(&format!("m{}", INSTRUCTION_TURNS_KEPT + 2))
                .is_some()
        );
    }

    fn text(s: &str) -> AgentEvent {
        AgentEvent::TextDelta { text: s.into() }
    }

    fn done() -> AgentEvent {
        AgentEvent::Done {
            status: DoneStatus::Completed,
            result: None,
            error: None,
            session_id: None,
        }
    }

    #[test]
    fn appends_are_monotonic_and_replayable() {
        let dir = tempfile::tempdir().unwrap();
        let journal = RunJournal::open(dir.path()).unwrap();
        assert_eq!(journal.append("chat-1", &text("a")).unwrap(), 1);
        assert_eq!(journal.append("chat-1", &text("b")).unwrap(), 2);
        assert_eq!(journal.append("chat-1", &done()).unwrap(), 3);

        let all = journal.replay("chat-1", 0).unwrap();
        assert_eq!(all.len(), 3);
        let after = journal.replay("chat-1", 2).unwrap();
        assert_eq!(after.len(), 1);
        assert!(matches!(after[0].1, AgentEvent::Done { .. }));
        // Era fallback: cursor ahead of last seq replays everything.
        assert_eq!(journal.replay("chat-1", 99).unwrap().len(), 3);
    }

    #[test]
    fn legacy_event_fields_remain_readable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.jsonl");
        let legacy = concat!(
            "{\"seq\":1,\"event\":{\"type\":\"toolResult\",\"id\":\"tool\",\"isError\":true}}\n",
            "{\"seq\":2,\"event\":{\"type\":\"error\",\"message\":\"failed\"}}\n"
        );
        std::fs::write(&path, legacy).unwrap();
        let journal = RunJournal::open(dir.path()).unwrap();
        let records = journal.replay_records("chat", 0).unwrap();
        assert!(matches!(&records[0].event, AgentEvent::ToolResult { exit_code: None, .. }));
        assert!(matches!(&records[1].event, AgentEvent::Error { code: None, resets_at: None, .. }));
        assert_eq!(std::fs::read_to_string(path).unwrap(), legacy);
    }

    #[test]
    fn timestamps_round_trip_and_preserve_legacy_records() {
        let dir = tempfile::tempdir().unwrap();
        let journal = RunJournal::open(dir.path()).unwrap();
        let legacy = format!("{}\n", journal_line(1, "legacy"));
        let path = dir.path().join("chat.jsonl");
        std::fs::write(&path, &legacy).unwrap();
        assert_eq!(journal.replay_records("chat", 0).unwrap()[0].ts, None);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), legacy);
        journal.append("chat", &text("timestamped")).unwrap();
        let records = journal.replay_records("chat", 0).unwrap();
        assert_eq!(records[0].ts, None);
        assert!(records[1].ts.unwrap() > 0);
        assert!(std::fs::read_to_string(path).unwrap().starts_with(&legacy));
    }

    #[test]
    fn timestamps_do_not_decrease_across_appends_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let journal = RunJournal::open(dir.path()).unwrap();
        for _ in 0..3 { journal.append("chat", &text("event")).unwrap(); }
        drop(journal);
        let journal = RunJournal::open(dir.path()).unwrap();
        journal.append("chat", &text("event")).unwrap();
        let timestamps: Vec<_> = journal.replay_records("chat", 0).unwrap()
            .into_iter().map(|record| record.ts.unwrap()).collect();
        assert!(timestamps.windows(2).all(|pair| pair[0] <= pair[1]));
        // A future timestamp simulates a clock adjustment, including on reopen.
        drop(journal);
        let path = dir.path().join("future.jsonl");
        let future = JournalLine { seq: 1, ts: Some(u64::MAX), message_ids: Vec::new(), internal: false, observation_id: None, outcome_committed: false, event: text("future") };
        std::fs::write(path, format!("{}\n", serde_json::to_string(&future).unwrap())).unwrap();
        let journal = RunJournal::open(dir.path()).unwrap();
        journal.append("future", &text("next")).unwrap();
        assert_eq!(journal.replay_records("future", 0).unwrap()[1].ts, Some(u64::MAX));
    }

    #[test]
    fn seq_continues_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        {
            let journal = RunJournal::open(dir.path()).unwrap();
            journal.append("chat-1", &text("a")).unwrap();
        }
        let journal = RunJournal::open(dir.path()).unwrap();
        assert_eq!(journal.append("chat-1", &text("b")).unwrap(), 2);
    }

    #[test]
    fn interrupted_ledger_round_trips_orders_and_clears() {
        let dir = tempfile::tempdir().unwrap();
        let journal = RunJournal::open(dir.path()).unwrap();
        assert!(journal.interrupted_runs().is_empty());
        journal.note_interrupted("b", InterruptedOutcome::Exhausted, 20);
        journal.note_interrupted("a", InterruptedOutcome::Resumed, 10);
        journal.note_interrupted("b", InterruptedOutcome::Stale, 30); // replaces
        let runs = journal.interrupted_runs();
        assert_eq!(
            runs.iter()
                .map(|r| (r.chat_id.as_str(), r.outcome))
                .collect::<Vec<_>>(),
            [
                ("a", InterruptedOutcome::Resumed),
                ("b", InterruptedOutcome::Stale)
            ]
        );
        // The ledger never looks like a stale journal or a restart marker.
        assert!(journal.stale_sessions().unwrap().is_empty());
        assert!(journal.graceful_restart_sessions().unwrap().is_empty());
        journal.clear_interrupted("a");
        assert_eq!(journal.interrupted_runs().len(), 1);
        std::fs::write(dir.path().join("junk.interrupted"), b"not json").unwrap();
        assert_eq!(journal.interrupted_runs().len(), 1, "junk is skipped");
    }

    #[test]
    fn stale_scan_flags_journals_without_terminal_done() {
        let dir = tempfile::tempdir().unwrap();
        let journal = RunJournal::open(dir.path()).unwrap();
        journal.append("dead", &text("partial")).unwrap();
        journal.append("clean", &text("full")).unwrap();
        journal.append("clean", &done()).unwrap();
        assert_eq!(journal.stale_sessions().unwrap(), vec!["dead".to_string()]);
        // Closing the stale journal with a Done clears the flag.
        journal.append("dead", &done()).unwrap();
        assert!(journal.stale_sessions().unwrap().is_empty());
    }

    #[test]
    fn graceful_restart_markers_round_trip_and_enumerate() {
        let dir = tempfile::tempdir().unwrap();
        let journal = RunJournal::open(dir.path()).unwrap();
        journal.mark_graceful_restart("chat-b");
        journal.mark_graceful_restart("chat-a");
        assert!(journal.graceful_restart_marked("chat-a"));
        assert!(journal.graceful_restart_marked_at("chat-a").is_some());
        assert_eq!(
            journal.graceful_restart_sessions().unwrap(),
            vec!["chat-a".to_string(), "chat-b".to_string()]
        );
        journal.clear_graceful_restart("chat-a");
        assert!(!journal.graceful_restart_marked("chat-a"));
        assert_eq!(
            journal.graceful_restart_sessions().unwrap(),
            vec!["chat-b".to_string()]
        );
    }

    #[test]
    fn observations_require_their_own_commit_across_restart() {
        use mast_proto::DoneStatus;
        let dir = tempfile::tempdir().unwrap();
        let first = vec!["first-message".to_owned()];
        let second = vec!["second-message".to_owned()];
        let error = AgentEvent::Done { status: DoneStatus::Errored, result: None, error: Some("later failure".into()), session_id: None };
        {
            let journal = RunJournal::open(dir.path()).unwrap();
            journal.append_observation("chat", &done(), &first, "first-observation", false).unwrap();
            journal.append_observation("chat", &error, &second, "second-observation", false).unwrap();
        }
        let journal = RunJournal::open(dir.path()).unwrap();
        assert!(matches!(journal.message_outcome_evidence("chat", &first[0]).unwrap(), Some(MessageOutcomeEvidence::Uncommitted)));
        assert!(journal.commit_observation("chat", "missing").is_err());
        journal.commit_observation("chat", "first-observation").unwrap();
        journal.commit_observation("chat", "first-observation").unwrap();
        assert_eq!(journal.message_outcome("chat", &first[0]).unwrap(), Some(DoneStatus::Completed));
        assert_eq!(journal.message_outcome("chat", &second[0]).unwrap(), None);
        drop(journal);
        let journal = RunJournal::open(dir.path()).unwrap();
        journal.commit_observation("chat", "second-observation").unwrap();
        assert_eq!(journal.message_outcome("chat", &first[0]).unwrap(), Some(DoneStatus::Completed));
        assert_eq!(journal.message_outcome("chat", &second[0]).unwrap(), Some(DoneStatus::Errored));
        assert_eq!(journal.replay_last_turn("chat").unwrap().len(), 1, "commit metadata must not split replay");
    }

    /// Outcome lookups read newest first and stop at their answer. They must
    /// give the same answers as a full read when the observation sits far
    /// behind the tail (across several read chunks), a torn line ends the
    /// file, and an older turn's outcome is asked for.
    #[test]
    fn outcome_lookups_find_a_deep_observation_past_a_torn_tail() {
        use mast_proto::DoneStatus;
        let dir = tempfile::tempdir().unwrap();
        let old = vec!["old-message".to_owned()];
        let new = vec!["new-message".to_owned()];
        let journal = RunJournal::open(dir.path()).unwrap();
        journal.append_observation("chat", &done(), &old, "old-observation", false).unwrap();
        let filler = "x".repeat(2_000);
        for _ in 0..200 {
            journal.append("chat", &text(&filler)).unwrap();
        }
        journal.append_observation("chat", &done(), &new, "new-observation", false).unwrap();
        for _ in 0..100 {
            journal.append("chat", &text(&filler)).unwrap();
        }
        drop(journal);
        let mut file = OpenOptions::new().append(true).open(dir.path().join("chat.jsonl")).unwrap();
        file.write_all(b"{\"seq\":9999,\"event\":{\"type\":\"textD").unwrap();
        drop(file);

        let journal = RunJournal::open(dir.path()).unwrap();
        assert!(matches!(journal.message_outcome_evidence("chat", &old[0]).unwrap(), Some(MessageOutcomeEvidence::Uncommitted)));
        assert!(journal.message_outcome_evidence("chat", "unknown").unwrap().is_none());
        journal.commit_observation("chat", "old-observation").unwrap();
        journal.commit_observation("chat", "old-observation").unwrap();
        assert_eq!(journal.message_outcome("chat", &old[0]).unwrap(), Some(DoneStatus::Completed));
        assert_eq!(journal.message_outcome("chat", &new[0]).unwrap(), None, "the other observation stays uncommitted");
        assert!(journal.commit_observation("chat", "missing").is_err());
        journal.commit_observation("chat", "new-observation").unwrap();
        assert_eq!(journal.message_outcome("chat", &new[0]).unwrap(), Some(DoneStatus::Completed));
    }

    #[test]
    fn torn_tail_line_is_tolerated() {
        let dir = tempfile::tempdir().unwrap();
        {
            let journal = RunJournal::open(dir.path()).unwrap();
            journal.append("chat-1", &text("a")).unwrap();
        }
        // Simulate a crash mid-write: garbage with no trailing newline.
        let path = dir.path().join("chat-1.jsonl");
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"{\"seq\":2,\"event\":{\"type\":\"textD")
            .unwrap();
        drop(f);

        let journal = RunJournal::open(dir.path()).unwrap();
        assert_eq!(journal.replay("chat-1", 0).unwrap().len(), 1);
        assert_eq!(journal.append("chat-1", &text("b")).unwrap(), 2);
        let all = journal.replay("chat-1", 0).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[1].0, 2);
    }
}
