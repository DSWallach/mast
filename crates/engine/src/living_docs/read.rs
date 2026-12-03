//! `GetLivingDocs`: one project's Living Doc rows, for the Details Swarm view
//! and the living-docs ledger, with each row's status, reason, since,
//! findings, exemptions and history ([`GetLivingDocsReply`]). Read-only; a
//! project with no ledger, or an engine whose ledger file could not be
//! opened, answers an empty list.
use mast_proto::project_document_inventory::{
    GetLivingDocsReply, LivingDocDetail, LivingDocEventKind, LivingDocExemption, LivingDocFinding,
    LivingDocLedgerStatus, LivingDocRow, LivingDocSince,
};
use serde_json::{Value, json};

use super::store::{LivingDocStore, ProjectLedger};

/// The reply to `GetLivingDocs { projectId }`.
pub fn read(store: Option<&LivingDocStore>, params: &Value) -> Result<Value, String> {
    let project = params
        .get("projectId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or("projectId is required")?;
    let ledger = store.map(|store| store.ledger(project)).unwrap_or_default();
    serde_json::to_value(reply(&ledger)).map_err(|e| e.to_string())
}

/// The typed reply for one ledger: `details` follows `rows` one to one.
pub fn reply(ledger: &ProjectLedger) -> GetLivingDocsReply {
    GetLivingDocsReply {
        rows: ledger.rows.clone(),
        details: ledger.rows.iter().map(|row| detail(ledger, row)).collect(),
        stale_req_ids: Default::default(),
        drift_checked_commit: ledger.drift_checked_commit.clone(),
    }
}

/// What the detail pane shows for `row`.
pub fn detail(ledger: &ProjectLedger, row: &LivingDocRow) -> LivingDocDetail {
    let status = LivingDocLedgerStatus::of(row);
    let history = ledger.history.get(&row.doc_id).cloned().unwrap_or_default();
    LivingDocDetail {
        doc_id: row.doc_id.clone(),
        status,
        reason: super::history::reason(ledger, row),
        since: since(ledger, row, status, &history),
        findings: ledger
            .findings
            .get(&row.doc_id)
            .into_iter()
            .flatten()
            .map(|finding| LivingDocFinding {
                kind: serde_json::to_value(finding.kind)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default(),
                symbol: finding.symbol.clone(),
                line: u32::try_from(finding.doc_line).unwrap_or(u32::MAX),
            })
            .collect(),
        exemptions: ledger
            .exempt_receipts
            .iter()
            .filter(|receipt| receipt.doc_id == row.doc_id)
            .map(|receipt| LivingDocExemption { commit: receipt.commit.clone(), reason: receipt.reason.clone() })
            .collect(),
        history,
    }
}

/// The newest history line that put the row in `status`; rows recorded
/// before history existed fall back to the row's own commits.
fn since(
    ledger: &ProjectLedger,
    row: &LivingDocRow,
    status: LivingDocLedgerStatus,
    history: &[mast_proto::project_document_inventory::LivingDocEvent],
) -> Option<LivingDocSince> {
    let event = history.iter().rev().find(|event| {
        matches!(event.kind, LivingDocEventKind::Added | LivingDocEventKind::StatusChanged) && event.status == Some(status)
    });
    let delta_key = (status == LivingDocLedgerStatus::Owed && row.owed_since_commit.is_none())
        .then(|| row.pending_deltas.iter().find(|d| !d.key.is_empty()).map(|d| d.key.clone()))
        .flatten();
    let commit = match status {
        LivingDocLedgerStatus::Fresh => row.verified_at_commit.clone(),
        LivingDocLedgerStatus::Owed => row.owed_since_commit.clone(),
        LivingDocLedgerStatus::Drifted => event
            .and_then(|e| e.commit.clone())
            .or_else(|| row.owed_since_commit.clone())
            .or_else(|| ledger.drift_checked_commit.clone()),
        _ => event.and_then(|e| e.commit.clone()),
    };
    let at = event.map(|e| e.at);
    (commit.is_some() || delta_key.is_some() || at.is_some()).then_some(LivingDocSince { commit, delta_key, at })
}

/// `{docId: [reqId]}` of the linked ids in `reply["rows"]` that `known` lacks.
pub fn stale_req_ids(reply: &Value, known: &[String]) -> Value {
    let mut stale = serde_json::Map::new();
    for row in reply["rows"].as_array().into_iter().flatten() {
        let gone: Vec<&str> = row["linkedReqIds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|id| !known.iter().any(|k| k == id))
            .collect();
        if let (false, Some(doc)) = (gone.is_empty(), row["docId"].as_str()) {
            stale.insert(doc.to_owned(), json!(gone));
        }
    }
    Value::Object(stale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_linked_ids_the_plan_no_longer_has() {
        let reply = json!({"rows": [
            {"docId": "repo:a.md", "linkedReqIds": ["REQ-1", "REQ-9"]},
            {"docId": "repo:b.md", "linkedReqIds": ["REQ-1"]},
        ]});
        let stale = stale_req_ids(&reply, &["REQ-1".to_owned()]);
        assert_eq!(stale, json!({"repo:a.md": ["REQ-9"]}));
    }

    #[test]
    fn needs_a_project_and_answers_empty_without_a_ledger() {
        assert!(read(None, &json!({})).is_err());
        assert_eq!(read(None, &json!({"projectId": "p"})).unwrap(), json!({"rows": []}));
    }

    #[test]
    fn reads_the_projects_rows() {
        let dir = tempfile::tempdir().unwrap();
        let store = LivingDocStore::open(dir.path()).unwrap();
        store
            .update("p", |ledger| {
                ledger.rows.push(mast_proto::LivingDocRow { doc_id: "repo:a.md".into(), ..Default::default() });
            })
            .unwrap();
        let reply = read(Some(&store), &json!({"projectId": "p"})).unwrap();
        assert_eq!(reply["rows"][0]["docId"], "repo:a.md");
        assert_eq!(read(Some(&store), &json!({"projectId": "q"})).unwrap()["rows"], json!([]));
    }

    #[test]
    fn details_carry_status_since_findings_exemptions_and_history() {
        use crate::living_docs::{DocDriftStatus, DriftFinding, DriftKind};
        let dir = tempfile::tempdir().unwrap();
        let store = LivingDocStore::open(dir.path()).unwrap();
        store
            .update("p", |ledger| {
                ledger.rows.push(LivingDocRow { doc_id: "repo:a.md".into(), verified_at_commit: Some("v1".into()), ..Default::default() });
                ledger.rows.push(LivingDocRow { doc_id: "repo:b.md".into(), ..Default::default() });
            })
            .unwrap();
        store
            .update("p", |ledger| {
                ledger.drift_checked_commit = Some("c2".into());
                ledger.rows[1].drift_status = DocDriftStatus::DriftDetected;
                ledger.findings.insert(
                    "repo:b.md".into(),
                    vec![DriftFinding { kind: DriftKind::MissingFile, symbol: "gone.md".into(), doc_line: 118 }],
                );
            })
            .unwrap();
        store.owe_update_at("p", "repo:a.md", "p", "directive:d1", "D-1 is replaced", Some(42)).unwrap();
        store.record_exempt("p", "repo:b.md", "c3", "no doc change").unwrap();
        let reply: GetLivingDocsReply = serde_json::from_value(read(Some(&store), &json!({"projectId": "p"})).unwrap()).unwrap();
        assert_eq!(reply.drift_checked_commit.as_deref(), Some("c2"));
        let [a, b] = &reply.details[..] else { panic!("one detail per row") };
        assert_eq!((a.status, a.reason.as_str()), (LivingDocLedgerStatus::Owed, "1 update"));
        let since = a.since.clone().unwrap();
        assert_eq!((since.commit, since.delta_key.as_deref()), (None, Some("directive:d1")));
        assert!(since.at.is_some());
        assert_eq!(reply.rows[0].pending_deltas[0].line, Some(42));
        assert_eq!((b.status, b.reason.as_str()), (LivingDocLedgerStatus::Drifted, "1 finding"));
        assert_eq!(b.since.as_ref().unwrap().commit.as_deref(), Some("c2"));
        assert_eq!(b.findings, [LivingDocFinding { kind: "missingFile".into(), symbol: "gone.md".into(), line: 118 }]);
        assert_eq!(b.exemptions, [LivingDocExemption { commit: "c3".into(), reason: "no doc change".into() }]);
        let kinds: Vec<_> = b.history.iter().map(|e| e.kind).collect();
        assert_eq!(kinds, [LivingDocEventKind::Added, LivingDocEventKind::StatusChanged, LivingDocEventKind::Exempted]);
    }
}
