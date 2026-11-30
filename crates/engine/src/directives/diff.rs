//! `compareDirectiveSets`: what changed between two generations of a
//! project's directive set (design §4.1), as a set difference.

use mast_proto::directives::{CompareDirectiveSetsParams, DirectiveDiff, current_entries, diff_sets};
use mast_proto::work_outline::{WorkOutlineError, WorkOutlineErrorCode};

use crate::WorkspaceHost;

/// `base` defaults to the project's latest revision (empty when it has
/// none); `target` defaults to the current set.
pub fn compare(
    workspace: &WorkspaceHost,
    params: &CompareDirectiveSetsParams,
    now_ms: i64,
) -> Result<DirectiveDiff, WorkOutlineError> {
    let views = workspace.directive_views(&params.space_id, now_ms);
    let revisions = workspace.directive_set_revisions(&params.space_id);
    let find = |id: &str| {
        revisions.iter().find(|r| r.id == id).ok_or_else(|| {
            WorkOutlineError::new(WorkOutlineErrorCode::NotFound, format!("Directive set revision {id} not found"))
        })
    };
    let base = match &params.base_revision_id {
        Some(id) => Some(find(id)?),
        None => revisions
            .iter()
            .rev()
            .find(|r| r.project_item_id == params.project_item_id),
    };
    let target_entries = match &params.target_revision_id {
        Some(id) => find(id)?.entries.clone(),
        None => current_entries(&views, params.project_item_id.as_deref()),
    };
    let base_entries = base.map(|r| r.entries.clone()).unwrap_or_default();
    let mut diff = diff_sets(&base_entries, &target_entries, &views);
    diff.base_revision_id = base.map(|r| r.id.clone());
    diff.target_revision_id = params.target_revision_id.clone();
    Ok(diff)
}
