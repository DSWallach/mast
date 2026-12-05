//! Dispatch records: which worker or review the engine started for a work
//! item at a commit.
//!
//! A record is keyed by `(work item, kind, commit)` and carries an operation
//! id derived from that key alone, never from a Manager chat. A duplicate
//! report, a restart or a successor Manager therefore finds the same record
//! and the same launch instead of making a second one.

use serde::{Deserialize, Serialize};

use crate::{CreateChatForWorkItemParams, HarnessId};

/// Longest test evidence kept on a record, in bytes.
pub const MAX_DISPATCH_EVIDENCE_BYTES: usize = 4096;

/// A worker's typed completion, sent beside its `report_to_parent` text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportCompletion {
    /// The commit the worker tested: 7 to 64 hex digits.
    pub tested_sha: String,
    /// What was run and what it showed.
    pub evidence: String,
    /// Repo-relative path of the changelog fragment the worker wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changelog_fragment_path: Option<String>,
    /// Repo-relative paths of the docs the worker changed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub doc_delta_paths: Vec<String>,
    /// `mast-artifact:` references the worker published.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifact_refs: Vec<String>,
}

/// Most pointers kept per list, and the longest one kept, in bytes.
pub const MAX_COMPLETION_POINTERS: usize = 16;
pub const MAX_COMPLETION_POINTER_BYTES: usize = 256;

/// `path` as a repo-relative pointer, or `None` when it is empty, too long,
/// absolute, or escapes the repository.
fn clean_path_pointer(path: &str) -> Option<String> {
    let path = path.trim();
    let bad = path.is_empty()
        || path.len() > MAX_COMPLETION_POINTER_BYTES
        || path.starts_with('/')
        || path.starts_with('\\')
        || path.contains('\0')
        || path.chars().nth(1) == Some(':')
        || path.split(['/', '\\']).any(|part| part == "..");
    (!bad).then(|| path.to_owned())
}

fn clean_artifact_ref(reference: &str) -> Option<String> {
    let reference = reference.trim();
    let id = reference.strip_prefix("mast-artifact:")?;
    let ok = !id.is_empty()
        && reference.len() <= MAX_COMPLETION_POINTER_BYTES
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    ok.then(|| reference.to_owned())
}

fn clean_list(items: &[String], clean: fn(&str) -> Option<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in items {
        if let Some(item) = clean(item)
            && !out.contains(&item)
        {
            out.push(item);
        }
        if out.len() == MAX_COMPLETION_POINTERS {
            break;
        }
    }
    out
}

/// The file pointers of a completion, kept with its dispatch so a replay of the
/// same report reads the first report's values.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionPointers {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changelog_fragment_path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub doc_delta_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifact_refs: Vec<String>,
}

impl CompletionPointers {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

impl ReportCompletion {
    pub fn pointers(&self) -> CompletionPointers {
        CompletionPointers {
            changelog_fragment_path: self.changelog_fragment_path.clone(),
            doc_delta_paths: self.doc_delta_paths.clone(),
            artifact_refs: self.artifact_refs.clone(),
        }
    }

    /// This completion with the given pointers in place of its own.
    pub fn with_pointers(self, pointers: CompletionPointers) -> Self {
        Self {
            changelog_fragment_path: pointers.changelog_fragment_path,
            doc_delta_paths: pointers.doc_delta_paths,
            artifact_refs: pointers.artifact_refs,
            ..self
        }
    }

    /// The commit lowercased and the evidence trimmed and capped, or why the
    /// completion is unusable. Invalid file pointers are dropped one by one and
    /// never make the completion unusable.
    pub fn normalized(&self) -> Result<Self, String> {
        let sha = self.tested_sha.trim().to_ascii_lowercase();
        if !(7..=64).contains(&sha.len()) || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err("testedSha must be 7 to 64 hex digits".into());
        }
        let evidence = self.evidence.trim();
        if evidence.is_empty() {
            return Err("evidence is required".into());
        }
        let mut end = evidence.len().min(MAX_DISPATCH_EVIDENCE_BYTES);
        while !evidence.is_char_boundary(end) {
            end -= 1;
        }
        Ok(Self {
            tested_sha: sha,
            evidence: evidence[..end].to_owned(),
            changelog_fragment_path: self
                .changelog_fragment_path
                .as_deref()
                .and_then(clean_path_pointer),
            doc_delta_paths: clean_list(&self.doc_delta_paths, clean_path_pointer),
            artifact_refs: clean_list(&self.artifact_refs, clean_artifact_ref),
        })
    }
}

/// What the engine started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DispatchKind {
    /// A reviewer on a worker's tested commit.
    Review,
    /// A queued item offered to its project's Manager, and the worker the
    /// Manager then started on it. Keyed by the item's queue key.
    Worker,
    /// The cross-family auditor of a project's integrated result against its
    /// spec. Keyed by the audited commit.
    SpecAudit,
}

/// Progress of one dispatch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum DispatchState {
    /// Recorded, launch not yet confirmed. A retry replays `launch`.
    Claimed,
    /// The chat exists.
    Started { chat_id: String },
    /// A review round was queued to an existing reviewer chat and its
    /// delivery is not confirmed. A retry sends it again, or chooses another
    /// reviewer when this one is archived or gone.
    Sending { chat_id: String },
    /// Nothing was started. Re-evaluated on the next delivery.
    Blocked { reason: String, owner: String },
}

/// One dispatch, durable across restart and Manager handoff.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DispatchRecord {
    pub kind: DispatchKind,
    pub work_item_id: String,
    /// The tested commit of a review. Empty on a worker record.
    #[serde(default)]
    pub commit_sha: String,
    /// Derived from `(kind, work item, commit or queue key)` only.
    pub operation_id: String,
    /// The worker whose completion triggered a review. Empty on a worker record.
    #[serde(default)]
    pub worker_chat_id: String,
    /// The Manager that was the reviewer's parent, or that the item was
    /// offered to, when it was recorded.
    pub manager_chat_id: String,
    #[serde(default)]
    pub evidence: String,
    /// A worker record: the item's queue order key when it was offered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_key: Option<String>,
    /// A worker record: how many times the item was offered.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub attempt: u32,
    /// A worker record: the engine run that made the offer. A different run
    /// finding the offer unanswered knows its in-memory wake may be lost.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub boot_id: String,
    /// A worker record: the offer was the Manager's first message, not a wake.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub start_path: bool,
    /// The exact launch a retry replays. Absent while blocked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<CreateChatForWorkItemParams>,
    /// A review: the reviewer the dispatch chose and why. Absent when the
    /// Reviewer default launched as configured, and on older records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<RecordedReviewer>,
    /// A review: the file pointers of the first report of the commit.
    #[serde(default, skip_serializing_if = "CompletionPointers::is_empty")]
    pub pointers: CompletionPointers,
    /// A review round sent to an existing reviewer: when the round started,
    /// later than every earlier round of that chat. A fresh reviewer's round
    /// starts when its chat is created, so it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round_started_at: Option<i64>,
    pub state: DispatchState,
    pub updated_at: i64,
}

/// The reviewer a dispatch chose for a review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedReviewer {
    pub harness: HarnessId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The Reviewer default shared the implementer's family and another
    /// signed-in family replaced it.
    pub substituted: bool,
    /// Why the reviewer is not known to be from another family; `None` exactly
    /// when it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// Operation id for a dispatch of `kind` on `work_item_id`. `commit_sha` is
/// the tested commit of a review and the queue key of a worker offer.
pub fn dispatch_operation_id(kind: DispatchKind, work_item_id: &str, commit_sha: &str) -> String {
    let kind = match kind {
        DispatchKind::Review => "review",
        DispatchKind::Worker => "worker",
        DispatchKind::SpecAudit => "spec-audit",
    };
    crate::work_outline::derive_id(
        &format!("mast-dispatch\u{0}{kind}\u{0}{work_item_id}\u{0}{commit_sha}"),
        "dispatch-operation",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_is_normalized() {
        let ok = ReportCompletion { tested_sha: " ABCDEF1 ".into(), evidence: " ok ".into(), ..Default::default() };
        let ok = ok.normalized().unwrap();
        assert_eq!((ok.tested_sha.as_str(), ok.evidence.as_str()), ("abcdef1", "ok"));
        for bad in ["", "abc", "xyzxyzxyz", &"a".repeat(65)] {
            let c = ReportCompletion { tested_sha: bad.into(), evidence: "e".into(), ..Default::default() };
            assert!(c.normalized().is_err(), "{bad}");
        }
        let c = ReportCompletion { tested_sha: "abcdef1".into(), evidence: "  ".into(), ..Default::default() };
        assert!(c.normalized().is_err());
        let c = ReportCompletion { tested_sha: "abcdef1".into(), evidence: "é".repeat(3000), ..Default::default() };
        assert!(c.normalized().unwrap().evidence.len() <= MAX_DISPATCH_EVIDENCE_BYTES);
    }

    #[test]
    fn completion_pointers_are_cleaned_one_by_one() {
        let old: ReportCompletion = serde_json::from_str(r#"{"testedSha":"abcdef1","evidence":"e"}"#).unwrap();
        assert_eq!(old.normalized().unwrap(), ReportCompletion { tested_sha: "abcdef1".into(), evidence: "e".into(), ..Default::default() });
        let bad = ReportCompletion {
            tested_sha: "abcdef1".into(),
            evidence: "e".into(),
            changelog_fragment_path: Some("/etc/passwd".into()),
            doc_delta_paths: ["docs/mcp.md", "../x.md", "docs/mcp.md", "a/../b", "C:\\x", ""].map(String::from).to_vec(),
            artifact_refs: ["mast-artifact:abc-1", "file:///x", "mast-artifact:"].map(String::from).to_vec(),
        };
        let kept = bad.normalized().unwrap();
        assert_eq!(kept.evidence, "e");
        assert_eq!(kept.changelog_fragment_path, None);
        assert_eq!(kept.doc_delta_paths, ["docs/mcp.md"]);
        assert_eq!(kept.artifact_refs, ["mast-artifact:abc-1"]);
        let many = ReportCompletion { tested_sha: "abcdef1".into(), evidence: "e".into(), doc_delta_paths: (0..40).map(|n| format!("d/{n}.md")).collect(), ..Default::default() };
        assert_eq!(many.normalized().unwrap().doc_delta_paths.len(), MAX_COMPLETION_POINTERS);
    }

    #[test]
    fn a_record_without_worker_fields_loads() {
        let old = r#"{"kind":"review","workItemId":"i","commitSha":"abcdef1","operationId":"o",
            "workerChatId":"w","managerChatId":"m","evidence":"e","state":{"state":"claimed"},"updatedAt":1}"#;
        let record: DispatchRecord = serde_json::from_str(old).unwrap();
        assert_eq!((record.queue_key.clone(), record.attempt, record.start_path), (None, 0, false));
        assert!(record.pointers.is_empty());
        let with = ReportCompletion { tested_sha: "abcdef1".into(), evidence: "e".into(), doc_delta_paths: vec!["docs/a.md".into()], ..Default::default() };
        let mut kept = record;
        kept.pointers = with.pointers();
        let back: DispatchRecord = serde_json::from_str(&serde_json::to_string(&kept).unwrap()).unwrap();
        assert_eq!(back.pointers.doc_delta_paths, ["docs/a.md"]);
        // A replay's own pointers give way to the recorded ones.
        let replay = ReportCompletion { tested_sha: "abcdef1".into(), evidence: "e".into(), doc_delta_paths: vec!["docs/b.md".into()], ..Default::default() };
        assert_eq!(replay.with_pointers(back.pointers).doc_delta_paths, ["docs/a.md"]);
        let bare = r#"{"kind":"worker","workItemId":"i","operationId":"o","managerChatId":"m",
            "queueKey":"a0","attempt":1,"state":{"state":"claimed"},"updatedAt":1}"#;
        assert!(serde_json::from_str::<DispatchRecord>(bare).is_ok());
    }

    #[test]
    fn operation_id_ignores_the_manager() {
        let a = dispatch_operation_id(DispatchKind::Review, "item", "abcdef1");
        assert_eq!(a, dispatch_operation_id(DispatchKind::Review, "item", "abcdef1"));
        assert_ne!(a, dispatch_operation_id(DispatchKind::Review, "item", "abcdef2"));
        assert_ne!(a, dispatch_operation_id(DispatchKind::Review, "other", "abcdef1"));
        assert_ne!(a, dispatch_operation_id(DispatchKind::Worker, "item", "abcdef1"));
    }
}
