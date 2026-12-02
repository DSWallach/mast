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
    /// Repo-relative globs merged into the row's watch globs (deduped, never removed). Empty keeps them.
    pub watch_globs: Vec<String>,
    pub operation_id: String,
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
