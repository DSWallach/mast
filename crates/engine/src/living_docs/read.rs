//! `GetLivingDocs`: one project's Living Doc rows, for the Details Swarm view.
//! Read-only; a project with no ledger, or an engine whose ledger file could
//! not be opened, answers an empty list.
use serde_json::{Value, json};

use super::store::LivingDocStore;

/// The reply to `GetLivingDocs { projectId }`.
pub fn read(store: Option<&LivingDocStore>, params: &Value) -> Result<Value, String> {
    let project = params
        .get("projectId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or("projectId is required")?;
    let rows = store.map(|store| store.ledger(project).rows).unwrap_or_default();
    Ok(json!({ "rows": rows }))
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
