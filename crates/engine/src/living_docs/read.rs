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
}
