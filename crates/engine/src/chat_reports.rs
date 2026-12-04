//! The latest `report_to_parent` text of each chat, kept on disk.
//!
//! The parent's wake carries a report capped at
//! [`mast_proto::MAX_WORKER_REPORT_BYTES`] and is pruned once delivered, so it
//! cannot answer "what did this chat last report?". This store keeps the
//! report as the chat sent it (bounded by [`MAX_STORED_REPORT_BYTES`], tail
//! kept), one file per chat, overwritten by each new report. It survives
//! restarts, and the spec audit reads auditor verdicts from it
//! ([`crate::spec_audit::AuditReportSource`]).

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::spec_audit::AuditReportSource;

/// The most of one report the store keeps. Longer reports keep their tail,
/// where the rubric puts the final `VERDICT:` line.
pub const MAX_STORED_REPORT_BYTES: usize = 64 * 1024;

/// One chat's latest report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredReport {
    pub chat_id: String,
    pub text: String,
    /// The report carried a `completion` (or was a final hand-back).
    #[serde(default)]
    pub done: bool,
    /// Most recent completion, retained across later progress reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_ms: Option<i64>,
    /// Bytes cut from the start because the report was over the bound.
    #[serde(default)]
    pub truncated_bytes: usize,
    pub recorded_at_ms: i64,
}

impl StoredReport {
    pub fn completion_time(&self) -> Option<i64> {
        self.completed_at_ms.or_else(|| self.done.then_some(self.recorded_at_ms))
    }
}

/// Durable per-chat latest report. `dir == None` keeps it in memory only
/// (surfaces without a data directory, and tests).
#[derive(Clone)]
pub struct ChatReportStore {
    inner: Arc<StoreInner>,
}

struct StoreInner {
    dir: Option<PathBuf>,
    /// Memory-only entries, and the lock that serialises file writes.
    memory: Mutex<HashMap<String, StoredReport>>,
}

/// A chat id usable as a file name: ASCII letters, digits, `-` and `_` only.
fn safe_id(chat_id: &str) -> Option<&str> {
    (!chat_id.is_empty()
        && chat_id.len() <= 128
        && chat_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then_some(chat_id)
}

/// Keep at most `max` bytes, from the end, on a char boundary.
fn keep_tail(text: &str, max: usize) -> (String, usize) {
    if text.len() <= max {
        return (text.to_owned(), 0);
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    (text[start..].to_owned(), start)
}

impl ChatReportStore {
    pub fn open(dir: Option<PathBuf>) -> Self {
        Self { inner: Arc::new(StoreInner { dir, memory: Mutex::new(HashMap::new()) }) }
    }

    /// The store for an orchestrator-wake settings file: a `chat-reports`
    /// directory beside it.
    pub fn beside(settings_path: Option<&Path>) -> Self {
        Self::open(settings_path.map(|path| path.with_file_name("chat-reports")))
    }

    fn path(&self, chat_id: &str) -> Option<PathBuf> {
        Some(self.inner.dir.as_ref()?.join(format!("{}.json", safe_id(chat_id)?)))
    }

    /// Replace `chat_id`'s latest report, unless the stored one is newer
    /// (`recorded_at_ms`): of two reports saved out of order, the newest
    /// stays. Blocking (file I/O).
    pub fn record(&self, chat_id: &str, text: &str, done: bool, now_ms: i64) -> Result<(), String> {
        if safe_id(chat_id).is_none() {
            return Err(format!("chat id {chat_id:?} cannot name a report file"));
        }
        let (text, truncated_bytes) = keep_tail(text.trim(), MAX_STORED_REPORT_BYTES);
        let mut memory = self.inner.memory.lock().unwrap_or_else(|e| e.into_inner());
        let path = self.path(chat_id);
        let prior = match &path {
            Some(path) => Self::read_file(chat_id, path).ok().flatten(),
            None => memory.get(chat_id).cloned(),
        };
        let completed_at_ms = prior.as_ref().and_then(StoredReport::completion_time)
            .max(done.then_some(now_ms));
        let report = match prior {
            Some(mut prior) if prior.recorded_at_ms > now_ms => {
                if completed_at_ms == prior.completion_time() {
                    return Ok(());
                }
                prior.completed_at_ms = completed_at_ms;
                prior
            }
            _ => StoredReport { chat_id: chat_id.to_owned(), text, done, completed_at_ms, truncated_bytes, recorded_at_ms: now_ms },
        };
        let Some(path) = path else {
            memory.insert(chat_id.to_owned(), report);
            return Ok(());
        };
        let write = || -> std::io::Result<()> {
            let dir = path.parent().expect("report path has a directory");
            std::fs::create_dir_all(dir)?;
            let bytes = serde_json::to_vec(&report).map_err(std::io::Error::other)?;
            let tmp = path.with_extension("json.tmp");
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            std::fs::rename(&tmp, &path)
        };
        write().map_err(|error| format!("could not save the report of {chat_id}: {error}"))
    }

    /// `chat_id`'s latest report, or `None` when it has not reported. Blocking.
    pub fn latest(&self, chat_id: &str) -> Result<Option<StoredReport>, String> {
        let memory = self.inner.memory.lock().unwrap_or_else(|e| e.into_inner());
        if self.inner.dir.is_none() {
            return Ok(memory.get(chat_id).cloned());
        }
        let Some(path) = self.path(chat_id) else { return Ok(None) };
        Self::read_file(chat_id, &path)
    }

    fn read_file(chat_id: &str, path: &Path) -> Result<Option<StoredReport>, String> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|error| format!("the stored report of {chat_id} is unreadable: {error}")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("could not read the report of {chat_id}: {error}")),
        }
    }

    /// Drop every stored report `keep` rejects. Returns how many were
    /// dropped. Blocking (file I/O).
    pub fn prune(&self, keep: impl Fn(&StoredReport) -> bool) -> usize {
        let mut memory = self.inner.memory.lock().unwrap_or_else(|e| e.into_inner());
        let Some(dir) = self.inner.dir.as_ref() else {
            let before = memory.len();
            memory.retain(|_, report| keep(report));
            return before - memory.len();
        };
        let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
        let mut dropped = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(chat_id) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".json")) else { continue };
            let Some(chat_id) = safe_id(chat_id) else { continue };
            // An unreadable file is left for a person to look at.
            if let Ok(Some(report)) = Self::read_file(chat_id, &path)
                && !keep(&report)
                && std::fs::remove_file(&path).is_ok()
            {
                dropped += 1;
            }
        }
        dropped
    }
}

/// Whether an auditor's report is its final one: it names a verdict, or it
/// was sent as a completion. A progress note is not, so the audit stays
/// `Pending` instead of failing on a report that has no verdict yet.
pub fn is_final_audit_report(report: &StoredReport) -> bool {
    report.done || report.text.lines().any(|line| line.trim_start().starts_with("VERDICT:"))
}

#[async_trait]
impl AuditReportSource for ChatReportStore {
    async fn report(&self, auditor_chat_id: &str) -> Result<Option<String>, String> {
        let store = self.clone();
        let chat = auditor_chat_id.to_owned();
        let latest = tokio::task::spawn_blocking(move || store.latest(&chat))
            .await
            .map_err(|error| format!("report reader failed: {error}"))??;
        Ok(latest.filter(is_final_audit_report).map(|report| report.text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_latest_report_survives_reopening_and_replaces_the_last() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("orchestrator-wakes.json");
        let store = ChatReportStore::beside(Some(&settings));
        assert_eq!(store.latest("c1").unwrap(), None);
        store.record("c1", "  first  ", false, 1).unwrap();
        store.record("c1", "second\nVERDICT: CLEAR", true, 2).unwrap();
        let reopened = ChatReportStore::beside(Some(&settings));
        let report = reopened.latest("c1").unwrap().unwrap();
        assert_eq!((report.text.as_str(), report.done, report.recorded_at_ms), ("second\nVERDICT: CLEAR", true, 2));
        assert_eq!(reopened.latest("c2").unwrap(), None, "other chats are separate");
        assert!(dir.path().join("chat-reports/c1.json").exists());
    }

    #[test]
    fn the_newest_report_wins_when_saves_arrive_out_of_order() {
        let dir = tempfile::tempdir().unwrap();
        for store in [ChatReportStore::open(None), ChatReportStore::open(Some(dir.path().to_path_buf()))] {
            store.record("c1", "newer", true, 5).unwrap();
            store.record("c1", "older", false, 3).unwrap();
            assert_eq!(store.latest("c1").unwrap().unwrap().text, "newer");
            store.record("c1", "newest", false, 6).unwrap();
            let latest = store.latest("c1").unwrap().unwrap();
            assert_eq!(latest.text, "newest");
            assert!(!latest.done);
            assert_eq!(latest.completion_time(), Some(5));
            store.record("c2", "progress after completion", false, 10).unwrap();
            store.record("c2", "late completion write", true, 9).unwrap();
            let latest = store.latest("c2").unwrap().unwrap();
            assert_eq!(latest.text, "progress after completion");
            assert_eq!(latest.completion_time(), Some(9));
        }
    }

    #[test]
    fn prune_drops_only_the_reports_keep_rejects() {
        let dir = tempfile::tempdir().unwrap();
        for store in [ChatReportStore::open(None), ChatReportStore::open(Some(dir.path().to_path_buf()))] {
            store.record("gone", "x", false, 1).unwrap();
            store.record("live", "y", false, 2).unwrap();
            assert_eq!(store.prune(|report| report.chat_id != "gone"), 1);
            assert_eq!(store.latest("gone").unwrap(), None);
            assert!(store.latest("live").unwrap().is_some());
        }
        assert!(!dir.path().join("gone.json").exists() && dir.path().join("live.json").exists());
    }

    #[test]
    fn a_long_report_keeps_its_verdict_and_bad_ids_are_refused() {
        let store = ChatReportStore::open(None);
        let long = format!("{}\nVERDICT: GAPS", "é".repeat(MAX_STORED_REPORT_BYTES));
        store.record("c1", &long, false, 1).unwrap();
        let report = store.latest("c1").unwrap().unwrap();
        assert!(report.text.len() <= MAX_STORED_REPORT_BYTES && report.text.ends_with("VERDICT: GAPS"));
        assert!(report.truncated_bytes > 0);
        assert!(store.record("../escape", "x", false, 1).is_err());
        assert!(store.record("", "x", false, 1).is_err());
        assert_eq!(store.latest("../escape").unwrap(), None);
    }

    #[tokio::test]
    async fn an_auditor_counts_as_reported_only_with_a_final_report() {
        let store = ChatReportStore::open(None);
        assert_eq!(store.report("a").await.unwrap(), None);
        store.record("a", "reading the diff", false, 1).unwrap();
        assert_eq!(store.report("a").await.unwrap(), None, "a progress note is not a verdict");
        store.record("a", "GAP REQ-1: missing\nVERDICT: GAPS", false, 2).unwrap();
        assert_eq!(store.report("a").await.unwrap().as_deref(), Some("GAP REQ-1: missing\nVERDICT: GAPS"));
        store.record("b", "done, no verdict line", true, 3).unwrap();
        assert_eq!(store.report("b").await.unwrap().as_deref(), Some("done, no verdict line"), "a completion is final");
    }
}
