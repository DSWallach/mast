//! The doc debt gate: while a project has living documents owed an update (or
//! drifted), the spec audit and project or item closeout are refused.
//!
//! The refusal is hard. There is no warning mode and no override; only
//! clearing the debt lifts it. The text names each owed document and says how
//! to clear it.

use super::{DocDriftStatus, LivingDocRow, LivingDocStore};
use mast_proto::{WorkItemStatus, WorkOutlineActor, WorkOutlineActorKind, WorkOutlineMutation, WorkOutlineSnapshot};

/// The ONE exemption from the completion gate: the user's own status change
/// from the UI or RPC. Pending David's decision on whether the gate applies to
/// him; to make it apply, make this return `false` (a one-line change).
fn user_status_change_is_exempt(actor: &WorkOutlineActor) -> bool {
    actor.kind == WorkOutlineActorKind::User
}

fn in_subtree(snapshot: &WorkOutlineSnapshot, root: &str, target: &str) -> bool {
    let mut cursor = Some(target.to_owned());
    let mut steps = 0usize;
    while let Some(id) = cursor {
        if id == root {
            return true;
        }
        steps += 1;
        if steps > snapshot.items.len() {
            return false;
        }
        cursor = snapshot.item(&id).and_then(|item| item.parent_work_item_id.clone());
    }
    false
}

/// The completion gate, applied at the one shared write path
/// (`WorkspaceHost::work_outline_mutate_admin_with_receipt`) so every caller
/// is covered: `work_outline_set_status`, the `work_outline_admin` batch,
/// queue tools, merged-PR auto-completion and Linear sync. Returns the refusal
/// when `mutation` completes a project (any owed row) or an item (a row it, or
/// an item under it, owns) while documents are owed. Automatic callers log the
/// refusal and leave the item active.
pub fn completion_refusal(
    store: &LivingDocStore,
    snapshot: &WorkOutlineSnapshot,
    mutation: &WorkOutlineMutation,
    actor: &WorkOutlineActor,
) -> Option<String> {
    // An item created already completed is a completion too, made inside its
    // parent: it is held by whatever would hold the parent's line, so creating
    // it completed is no way around the gate.
    let target = match mutation {
        WorkOutlineMutation::UpdateWorkItem(params) if params.changes.status == Some(WorkItemStatus::Completed) => params.work_item_id.as_str(),
        WorkOutlineMutation::CreateWorkItem(params) if params.status == Some(WorkItemStatus::Completed) => params.parent_work_item_id.as_deref()?,
        _ => return None,
    };
    if user_status_change_is_exempt(actor) {
        return None;
    }
    let project = snapshot.project_root(target)?.id.clone();
    if let Some(pending) = pending_refusal("completing this work item", store, &project) {
        return Some(pending);
    }
    let rows: Vec<LivingDocRow> = store
        .ledger(&project)
        .rows
        .into_iter()
        .filter(|row| project == target || row.owner_scope_item_id == target || in_subtree(snapshot, target, &row.owner_scope_item_id))
        .collect();
    refusal("completing this work item", &rows)
}

/// The refusal while a land in `project` is still being checked for doc debt:
/// the debt for it may not be recorded yet, so nothing can be told to be clear.
/// A land whose apply failed is named, with the way out.
pub fn pending_refusal(action: &str, store: &LivingDocStore, project: &str) -> Option<String> {
    if let Some(sha) = store.apply_failed(project).first() {
        return Some(failed_text(action, sha));
    }
    (!store.apply_pending(project).is_empty()).then(|| pending_text(action))
}

/// The refusal for a land still being checked.
pub fn pending_text(action: &str) -> String {
    format!("Refused: {action} is blocked: a land is still being checked for doc debt; retry shortly.")
}

/// The refusal for a land whose doc-debt check failed and is being retried.
pub fn failed_text(action: &str, sha: &str) -> String {
    format!(
        "Refused: {action} is blocked: the doc-debt check failed for {sha}; retrying (Manager can exempt: \
         living_doc_register op exempt naming that commit releases it and the lands held behind it)."
    )
}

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
