//! The doc debt gate: while a project has living documents owed an update (or
//! drifted), the spec audit and project or item closeout are refused.
//!
//! The refusal is hard. There is no warning mode and no override; only
//! clearing the debt lifts it. The text names each owed document and says how
//! to clear it.

use super::{DocDriftStatus, LivingDocRow};

/// Rows that block the audit and closeout: documentation still owed or drifted.
pub fn blocking_rows(rows: &[LivingDocRow]) -> Vec<&LivingDocRow> {
    rows.iter()
        .filter(|row| matches!(row.drift_status, DocDriftStatus::OwedUpdate | DocDriftStatus::DriftDetected))
        .collect()
}

/// The refusal for `action` (for example "the spec audit"), or `None` when no
/// row blocks it.
pub fn refusal(action: &str, rows: &[LivingDocRow]) -> Option<String> {
    let blocking = blocking_rows(rows);
    if blocking.is_empty() {
        return None;
    }
    let list = blocking
        .iter()
        .map(|row| {
            let state = match row.drift_status {
                DocDriftStatus::DriftDetected => "drifted from the code".to_owned(),
                _ => match row.owed_since_commit.as_deref().filter(|c| !c.is_empty()) {
                    Some(commit) => format!("owed an update since {}", commit.chars().take(10).collect::<String>()),
                    None => "owed an update".to_owned(),
                },
            };
            format!("{} ({state})", row.doc_id)
        })
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "Refused: {action} is blocked while living documents are owed: {list}. \
         This is a hard gate with no override. Clear each: update the repo document and land it, \
         or publish a new revision of the artifact document; for a commit that needs no \
         documentation, a Manager or admin records living_doc_register op exempt (doc, commit, reason) \
         before that commit lands. Then retry."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(doc: &str, status: DocDriftStatus, since: Option<&str>) -> LivingDocRow {
        LivingDocRow {
            doc_id: doc.into(),
            drift_status: status,
            owed_since_commit: since.map(Into::into),
            ..LivingDocRow::default()
        }
    }

    #[test]
    fn fresh_and_pending_review_rows_do_not_block() {
        let rows = [row("repo:a.md", DocDriftStatus::Fresh, None), row("repo:b.md", DocDriftStatus::PendingReview, None)];
        assert!(refusal("the spec audit", &rows).is_none());
    }

    #[test]
    fn refusal_names_each_owed_doc_and_how_to_clear_it() {
        let rows = [
            row("repo:docs/mcp.md", DocDriftStatus::OwedUpdate, Some("abc1234567890")),
            row("artifact:plan", DocDriftStatus::DriftDetected, None),
            row("repo:ok.md", DocDriftStatus::Fresh, None),
        ];
        let text = refusal("project closeout", &rows).unwrap();
        assert!(text.contains("repo:docs/mcp.md (owed an update since abc1234567)"), "{text}");
        assert!(text.contains("artifact:plan (drifted from the code)"), "{text}");
        assert!(!text.contains("repo:ok.md"), "{text}");
        assert!(text.contains("publish a new revision") && text.contains("op exempt") && text.contains("no override"), "{text}");
    }
}
