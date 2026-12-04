//! Synced observations for a project documentation inventory task, and the
//! re-sync job state recorded beside them.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InventoryArtifact {
    pub id: String,
    pub owner_item_id: String,
    pub title: String,
    pub revision: u32,
    pub primary_plan: bool,
    /// Hash of the current revision's stored bytes. Empty on rows recorded
    /// before re-sync existed.
    #[serde(default)]
    pub content_hash: String,
}

/// Where a re-sync job stands. `Checking` and `Applying` are recoverable: a
/// restart resumes or fails them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ResyncStatus {
    #[default]
    Idle,
    Checking,
    Aligned,
    ReadyForReview,
    Applying,
    Applied,
    Declined,
    Failed,
    /// The model found a discrepancy it cannot settle without a decision from
    /// the user; each open question is a Required Action on the project.
    NeedsDecision,
}

/// A discrepancy the model could not settle: who approved the change, what
/// it covers, or whether it supersedes the pinned plan. `key` identifies the
/// discrepancy across retries and names its Required Action.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResyncQuestion {
    pub key: String,
    pub text: String,
    /// The conflicting documents or revisions, as the model named them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
}

/// One re-sync run. The proposal body lives in an engine-local file keyed by
/// `proposal_hash`; only its hash and bounded metadata are synced.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResyncJob {
    pub status: ResyncStatus,
    /// Fingerprint of the inputs this run started from.
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal_hash: Option<String>,
    #[serde(default)]
    pub target_artifact_id: String,
    #[serde(default)]
    pub base_revision: u32,
    #[serde(default)]
    pub base_hash: String,
    /// Operation id the apply publishes under; stored before the write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(default)]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_revision: Option<u32>,
    /// Proposals the user declined; never raised again for the same hash.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub declined_hashes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// Questions the latest successful check raised; kept through a failed
    /// retry so the project never reads as uneventful while they are open.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<ResyncQuestion>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DocumentationInventory {
    pub project_id: String,
    pub task_id: String,
    pub destination_id: String,
    pub owner_device_id: String,
    pub observed_at: i64,
    pub artifacts: Vec<InventoryArtifact>,
    pub pending: Vec<String>,
    /// False while any source could not be read or is external. Older rows
    /// read as incomplete, so they never count as aligned.
    #[serde(default)]
    pub coverage_complete: bool,
    /// Digest of the inputs (membership, pin, revision hashes).
    #[serde(default)]
    pub fingerprint: String,
    /// The fingerprint last reviewed or verified as aligned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<ResyncJob>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LivingDocClass {
    Spec,
    Arch,
    Subsystem,
    #[default]
    Item,
    Changelog,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DocDriftStatus {
    #[default]
    Fresh,
    OwedUpdate,
    DriftDetected,
    PendingReview,
}

/// A queued worker note referring to a shared documentation update.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DocDeltaRef {
    pub work_item_id: String,
    pub summary: String,
    /// Identity of a delta that must not repeat (`directive:<directive id>`
    /// for a retired directive's owed edit); empty for a worker note.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub key: String,
    /// 1-based line of the document where the stale text was found, when the
    /// recorder could read the document. Absent from older peers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LivingDocRow {
    /// Stable locator, for example `artifact:<id>` or `repo:docs/mcp.md`.
    pub doc_id: String,
    pub class: LivingDocClass,
    pub owner_scope_item_id: String,
    pub watch_globs: Vec<String>,
    pub linked_req_ids: Vec<String>,
    pub current_hash: String,
    pub verified_at_commit: Option<String>,
    pub owed_since_commit: Option<String>,
    pub pending_deltas: Vec<DocDeltaRef>,
    pub drift_status: DocDriftStatus,
    /// An orchestrator registered this row (`RegisterLivingDoc`). Seeding and
    /// the land hook never touch the owner or `linked_req_ids` of such a row.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub registered: bool,
}

/// `RegisterLivingDoc`: register, update or unregister one Living Doc row.
/// Forwardable with `targetDeviceId` (the device hosting the project's ledger).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RegisterLivingDocParams {
    pub space_id: String,
    pub project_id: String,
    /// `register` (default) or `unregister`.
    pub op: String,
    /// `repo:<path>` or `artifact:<id>`; a bare path means `repo:`.
    pub doc_id: String,
    /// Owner item, inside the project. Empty keeps the row's owner (the project on a new row).
    pub owner_scope_item_id: String,
    /// `None` keeps the row's links; `Some(vec![])` clears them.
    pub linked_req_ids: Option<Vec<String>>,
    /// Repo-relative globs merged into the row's watch globs (deduped). Empty keeps them.
    pub watch_globs: Vec<String>,
    pub operation_id: String,
    /// Globs removed from the row's watch globs (register only). A glob a
    /// built-in seed rule adds is refused: the next land would add it back.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub remove_watch_globs: Vec<String>,
}

/// The reply: the row after the call (absent once unregistered or when none existed).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RegisterLivingDocReply {
    pub row: Option<LivingDocRow>,
    pub changed: bool,
    pub replayed: bool,
}

/// Canonical pins and outstanding documentation work carried across handoffs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DocLedgerSummary {
    pub spec_artifact_id: Option<String>,
    pub spec_sha256: Option<String>,
    pub primary_plan_id: Option<String>,
    pub primary_plan_rev: Option<u32>,
    pub matrix_artifact_id: Option<String>,
    pub matrix_rev: Option<u32>,
    pub pending_rows: Vec<LivingDocRow>,
    pub resync_job: Option<ResyncJob>,
}

/// The one status the living-docs ledger shows for a row. Derived from
/// [`LivingDocRow::drift_status`] and its owed updates: a row carrying an owed
/// update reads as owed even while its drift status is fresh.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LivingDocLedgerStatus {
    #[default]
    Fresh,
    Owed,
    Drifted,
    PendingReview,
    #[serde(other)]
    Unknown,
}

impl LivingDocLedgerStatus {
    /// Drifted wins over owed, owed over a pending review.
    pub fn of(row: &LivingDocRow) -> Self {
        match row.drift_status {
            DocDriftStatus::DriftDetected => Self::Drifted,
            DocDriftStatus::OwedUpdate => Self::Owed,
            _ if !row.pending_deltas.is_empty() => Self::Owed,
            DocDriftStatus::PendingReview => Self::PendingReview,
            DocDriftStatus::Fresh => Self::Fresh,
        }
    }
}

/// What put a row in its current status.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LivingDocSince {
    /// The landed or checked commit; for a fresh row, the commit it was verified at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// The owed update's key (`directive:<directive id>`) when a delta, not a
    /// commit, made the row owed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta_key: Option<String>,
    /// Unix milliseconds; absent for rows recorded before history existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<i64>,
}

/// One reference in the document that no longer matches the code.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LivingDocFinding {
    /// `missingFile`, `linePastEof`, `unknownTool`, `unknownCliSubcommand` or `other`.
    pub kind: String,
    /// The reference as written, or the missing tool or command.
    pub symbol: String,
    /// 1-based line in the document.
    pub line: u32,
}

/// A declaration that one commit needed no update to the document.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LivingDocExemption {
    pub commit: String,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LivingDocEventKind {
    /// The row appeared (seeded, registered, or created by an owed update).
    Added,
    Registered,
    Unregistered,
    /// The ledger status changed; `status` holds the new one.
    StatusChanged,
    /// The document was verified fresh at a new commit.
    Verified,
    DeltaAdded,
    DeltaCleared,
    Exempted,
    WatchGlobsChanged,
    LinksChanged,
    OwnerChanged,
    #[default]
    #[serde(other)]
    Other,
}

/// One line of a row's history, newest last.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LivingDocEvent {
    /// Unix milliseconds.
    pub at: i64,
    pub kind: LivingDocEventKind,
    /// The ledger status after the event, on `added` and `statusChanged`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<LivingDocLedgerStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub text: String,
}

/// What the ledger's detail pane shows for one row, beyond the row itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LivingDocDetail {
    pub doc_id: String,
    pub status: LivingDocLedgerStatus,
    /// Why the row is owed or drifted, in one line; empty when fresh.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<LivingDocSince>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<LivingDocFinding>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exemptions: Vec<LivingDocExemption>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<LivingDocEvent>,
}

/// The reply to `GetLivingDocs { projectId, spaceId? }`. `details` follows
/// `rows` one to one, in the same order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GetLivingDocsReply {
    pub rows: Vec<LivingDocRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<LivingDocDetail>,
    /// `{docId: [reqId]}`: linked ids the pinned plan no longer has (only with `spaceId`).
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub stale_req_ids: std::collections::BTreeMap<String, Vec<String>>,
    /// The commit the last structural drift check read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drift_checked_commit: Option<String>,
}

/// `ExemptLivingDocCommit`: record that `commit` needs no update to `docId`.
/// Forwardable with `targetDeviceId` (the device hosting the project's ledger).
/// Repeating the call with the same document and commit replaces the reason.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ExemptLivingDocCommitParams {
    pub space_id: String,
    pub project_id: String,
    pub doc_id: String,
    /// A full commit id, or a prefix the project's repository resolves.
    pub commit: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ExemptLivingDocCommitReply {
    pub doc_id: String,
    /// The full commit id recorded.
    pub commit: String,
    /// `false`: the commit already landed, so any debt it created stays.
    pub applies: bool,
    /// A land whose doc-debt apply had failed and is now released.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub released_land: Option<String>,
}

/// `CheckLivingDocDrift`: run the structural drift check now, against the
/// project's last landed commit (the commit checked out in the Space folder
/// only before anything has landed). Forwardable with `targetDeviceId`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CheckLivingDocDriftParams {
    pub space_id: String,
    pub project_id: String,
}

/// A row whose drift status the check changed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LivingDocStatusChange {
    pub doc_id: String,
    pub from: DocDriftStatus,
    pub to: DocDriftStatus,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CheckLivingDocDriftReply {
    /// The commit the check read.
    pub commit: String,
    pub changes: Vec<LivingDocStatusChange>,
}

/// Digest of the inputs a re-sync depends on: which artifacts the project
/// owns, which one is the primary plan, and each current revision's hash.
pub fn fingerprint(artifacts: &[InventoryArtifact]) -> String {
    let mut lines: Vec<String> = artifacts
        .iter()
        .map(|a| {
            format!(
                "{}|{}|{}|{}|{}",
                a.id, a.owner_item_id, a.revision, a.content_hash, a.primary_plan
            )
        })
        .collect();
    lines.sort();
    crate::artifacts::content_hash(lines.join("\n").as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn living_doc_wire_additions_read_older_and_newer_peers() {
        // An older peer's delta and register params lack the new fields.
        let delta: DocDeltaRef = serde_json::from_value(serde_json::json!({"workItemId": "w", "summary": "s"})).unwrap();
        assert_eq!(delta.line, None);
        assert!(!serde_json::to_string(&delta).unwrap().contains("line"));
        let params: RegisterLivingDocParams = serde_json::from_value(serde_json::json!({"projectId": "p", "docId": "a.md"})).unwrap();
        assert!(params.remove_watch_globs.is_empty());
        assert!(!serde_json::to_string(&params).unwrap().contains("removeWatchGlobs"));
        // A newer peer's status or event kind reads as unknown, not as an error.
        let status: LivingDocLedgerStatus = serde_json::from_value(serde_json::json!("archived")).unwrap();
        assert_eq!(status, LivingDocLedgerStatus::Unknown);
        let event: LivingDocEvent = serde_json::from_value(serde_json::json!({"at": 1, "kind": "renamed"})).unwrap();
        assert_eq!(event.kind, LivingDocEventKind::Other);
        // An empty reply is just the rows, as before.
        assert_eq!(serde_json::to_value(GetLivingDocsReply::default()).unwrap(), serde_json::json!({"rows": []}));
    }

    #[test]
    fn ledger_status_puts_drift_over_owed_over_pending_review() {
        let row = |drift_status, deltas: usize| LivingDocRow {
            drift_status,
            pending_deltas: vec![DocDeltaRef::default(); deltas],
            ..Default::default()
        };
        use LivingDocLedgerStatus as S;
        assert_eq!(S::of(&row(DocDriftStatus::Fresh, 0)), S::Fresh);
        assert_eq!(S::of(&row(DocDriftStatus::Fresh, 1)), S::Owed);
        assert_eq!(S::of(&row(DocDriftStatus::OwedUpdate, 0)), S::Owed);
        assert_eq!(S::of(&row(DocDriftStatus::PendingReview, 0)), S::PendingReview);
        assert_eq!(S::of(&row(DocDriftStatus::PendingReview, 1)), S::Owed);
        assert_eq!(S::of(&row(DocDriftStatus::DriftDetected, 1)), S::Drifted);
    }

    fn artifact(id: &str, revision: u32, hash: &str, primary: bool) -> InventoryArtifact {
        InventoryArtifact {
            id: id.into(),
            owner_item_id: "project".into(),
            title: id.into(),
            revision,
            primary_plan: primary,
            content_hash: hash.into(),
        }
    }

    #[test]
    fn fingerprint_ignores_order_and_follows_content_and_pin() {
        let a = artifact("a", 1, "h1", true);
        let b = artifact("b", 2, "h2", false);
        assert_eq!(
            fingerprint(&[a.clone(), b.clone()]),
            fingerprint(&[b.clone(), a.clone()])
        );
        assert_ne!(
            fingerprint(&[a.clone(), b.clone()]),
            fingerprint(&[artifact("a", 1, "h1x", true), b.clone()])
        );
        assert_ne!(
            fingerprint(&[a.clone(), b.clone()]),
            fingerprint(&[artifact("a", 1, "h1", false), b])
        );
    }

    #[test]
    fn rows_without_resync_fields_still_deserialize_and_read_incomplete() {
        let old = r#"{"projectId":"p","taskId":"t","destinationId":"p","ownerDeviceId":"d","observedAt":5,
            "artifacts":[{"id":"a","ownerItemId":"p","title":"A","revision":2,"primaryPlan":true}],"pending":[]}"#;
        let row: DocumentationInventory = serde_json::from_str(old).unwrap();
        assert!(!row.coverage_complete);
        assert!(row.reviewed_fingerprint.is_none());
        assert!(row.job.is_none());
        assert_eq!(row.artifacts[0].content_hash, "");
    }

    #[test]
    fn job_round_trips() {
        let job = ResyncJob {
            status: ResyncStatus::ReadyForReview,
            proposal_hash: Some("p".into()),
            declined_hashes: vec!["x".into()],
            questions: vec![ResyncQuestion { key: "k".into(), text: "q".into(), sources: vec!["s".into()] }],
            ..Default::default()
        };
        let text = serde_json::to_string(&job).unwrap();
        assert_eq!(serde_json::from_str::<ResyncJob>(&text).unwrap(), job);
    }
}
