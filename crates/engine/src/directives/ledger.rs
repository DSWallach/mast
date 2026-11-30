//! Engine-side reads of the directive ledger: the listing (optionally the
//! directives that apply to one item), the current set and its latest
//! revision, and the conflict candidates for a new proposal.

use std::collections::BTreeSet;

use mast_proto::directives::{
    CopyStateKind, DirectiveScopeKind, DirectiveSetReply, DirectiveStatus, DirectiveView, GetDirectiveSetParams,
    ListDirectivesParams, ListDirectivesReply, current_entries, set_hash,
};
use mast_proto::work_outline::{WorkOutlineError, WorkOutlineErrorCode};
use mast_proto::work_outline_instructions::WorkItemInstructionView;

use super::conflicts::{Candidate, CandidateKind};
use crate::WorkspaceHost;

fn not_found(message: impl Into<String>) -> WorkOutlineError {
    WorkOutlineError::new(WorkOutlineErrorCode::NotFound, message)
}

/// Whether `view` applies to an item whose ancestry (itself first) is
/// `ancestry`: Space-root directives apply everywhere.
pub fn applies_to(view: &DirectiveView, ancestry: &[String]) -> bool {
    match view.scope.scope {
        DirectiveScopeKind::SpaceRoot => true,
        DirectiveScopeKind::WorkItem => view
            .scope
            .work_item_id
            .as_ref()
            .is_some_and(|item| ancestry.contains(item)),
        DirectiveScopeKind::Unknown => false,
    }
}

/// Whether `view` matches a `status` filter: `current` (the default) is in
/// force or proposed; `retired` is superseded or expired; `all` is every
/// directive; any other value names one status.
pub fn matches_status(view: &DirectiveView, status: Option<&str>) -> bool {
    match status.unwrap_or("current") {
        "current" => matches!(view.status, DirectiveStatus::Active | DirectiveStatus::Proposed),
        "retired" => view.status.is_retired(),
        "all" => true,
        other => view.status.as_str() == other,
    }
}

/// A copy whose owning device is not in this registry reads `orphanedDevice`:
/// nothing can retire it, so the user may dismiss it.
pub fn mark_orphaned_copies(workspace: &WorkspaceHost, views: &mut [DirectiveView]) {
    let Ok(devices) = workspace.read_devices() else { return };
    let known: BTreeSet<&str> = devices.iter().map(|d| d.id.as_str()).collect();
    for view in views {
        for copy in &mut view.copies {
            let unknown = copy.device_id.as_deref().is_some_and(|id| !known.contains(id));
            if unknown && copy.state.kind == CopyStateKind::Pending {
                copy.state.kind = CopyStateKind::OrphanedDevice;
            }
        }
    }
}

/// `listDirectives`.
pub fn list(
    workspace: &WorkspaceHost,
    params: &ListDirectivesParams,
    now_ms: i64,
) -> Result<ListDirectivesReply, WorkOutlineError> {
    let views = workspace.directive_views(&params.space_id, now_ms);
    let ancestry = match &params.work_item_id {
        Some(item) => {
            let (ancestry, _) = workspace.item_ancestry(&params.space_id, item);
            if ancestry.is_empty() {
                return Err(not_found("Work item not found in this Space"));
            }
            Some(ancestry)
        }
        None => None,
    };
    let status = params.status.as_deref().or(Some("all"));
    let directives = views
        .into_iter()
        .filter(|v| ancestry.as_deref().is_none_or(|a| applies_to(v, a)))
        .filter(|v| matches_status(v, status))
        .filter(|v| params.topic.as_deref().is_none_or(|t| v.topic == t))
        .collect();
    Ok(ListDirectivesReply { directives, ..Default::default() })
}

/// `getDirectiveSet`: a stored revision by id, or the current entries of
/// the project's set with its latest revision.
pub fn get_set(
    workspace: &WorkspaceHost,
    params: &GetDirectiveSetParams,
    now_ms: i64,
) -> Result<DirectiveSetReply, WorkOutlineError> {
    let revisions = workspace.directive_set_revisions(&params.space_id);
    if let Some(id) = &params.revision_id {
        let revision = revisions
            .into_iter()
            .find(|r| r.id == *id)
            .ok_or_else(|| not_found("Directive set revision not found"))?;
        return Ok(DirectiveSetReply { revision: Some(revision), ..Default::default() });
    }
    let current = current_entries(
        &workspace.directive_views(&params.space_id, now_ms),
        params.project_item_id.as_deref(),
    );
    Ok(DirectiveSetReply {
        revision: revisions
            .into_iter()
            .rev()
            .find(|r| r.project_item_id == params.project_item_id),
        current_hash: set_hash(&current),
        current,
    })
}

/// What a new directive is compared with: the Space's directives in force
/// or proposed, and its live instructions; `exclude` drops ids (the
/// directive itself on a replay, and those it already supersedes).
pub fn conflict_candidates(
    views: &[DirectiveView],
    instructions: &[WorkItemInstructionView],
    exclude: &BTreeSet<String>,
) -> Vec<Candidate> {
    let directives = views
        .iter()
        .filter(|v| matches!(v.status, DirectiveStatus::Active | DirectiveStatus::Proposed))
        .filter(|v| !exclude.contains(&v.id))
        .map(|v| Candidate {
            id: v.id.clone(),
            label: Some(v.label.clone()),
            kind: CandidateKind::Directive,
            text: v.text.clone(),
            topic: Some(v.topic.clone()).filter(|t| !t.is_empty()),
        });
    let instructions = instructions
        .iter()
        .filter(|i| !i.archived() && !exclude.contains(&i.id))
        .map(|i| Candidate {
            id: i.id.clone(),
            label: None,
            kind: CandidateKind::Instruction,
            text: i.text.clone(),
            topic: None,
        });
    directives.chain(instructions).collect()
}
