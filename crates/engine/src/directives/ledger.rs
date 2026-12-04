//! Engine-side reads of the directive ledger: the listing (optionally the
//! directives that apply to one item), the current set and its latest
//! revision, and the conflict candidates for a new proposal.

use std::collections::BTreeSet;

use mast_proto::directives::{
    ApprovedBase, CopyStateKind, DirectiveScopeKind, DirectiveSetReply, DirectiveStatus, DirectiveView, GetDirectiveSetParams,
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

/// `listDirectives`. `approvedBase` is the latest approved set revision of the
/// requested project (the item itself, `None` for the Space level).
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
    let approved_base = approved_base(workspace, &params.space_id, params.work_item_id.as_deref());
    Ok(ListDirectivesReply { directives, approved_base, ..Default::default() })
}

/// The latest recorded revision (by generation) of `project`'s set that the
/// user approved. `project` is `None` for the Space-level set.
pub fn approved_base(workspace: &WorkspaceHost, space_id: &str, project: Option<&str>) -> Option<ApprovedBase> {
    workspace
        .directive_set_revisions(space_id)
        .into_iter()
        .filter(|revision| revision.project_item_id.as_deref() == project)
        .filter(|revision| revision.approved_at.is_some())
        .max_by_key(|revision| revision.generation)
        .map(|revision| ApprovedBase {
            revision_id: revision.id,
            generation: revision.generation,
            approved_at: revision.approved_at.unwrap_or_default(),
        })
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use mast_proto::directives::{
        DirectiveKind, DirectiveScope, ProposeDirectiveParams, RecordDirectiveSetRevisionParams, roles,
    };
    use mast_proto::{
        CreateWorkItemParams, UpdateWorkItemParams, WorkItemChanges, WorkOutlineActor, WorkOutlineActorKind,
        WorkOutlineMutation, WorkOutlinePlacement,
    };

    use super::*;

    const SPACE: &str = "sp-1";

    fn user() -> WorkOutlineActor {
        WorkOutlineActor {
            kind: WorkOutlineActorKind::User,
            device_id: "dev-a".into(),
            chat_id: None,
            message_id: None,
        }
    }

    struct Rig {
        _dir: tempfile::TempDir,
        host: WorkspaceHost,
        project: String,
    }

    impl Rig {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let host = WorkspaceHost::open(
                Arc::new(mast_sync::DocsStore::open(dir.path().join("store")).unwrap()),
                crate::workspace_host::WorkspaceHostConfig {
                    device_id: "dev-a".into(),
                    device_name: "Desktop".into(),
                    platform: "linux".into(),
                    org_id: "org".into(),
                    user_id: "user".into(),
                    edge: None,
                },
            )
            .unwrap();
            let path = dir.path().join("proj");
            std::fs::create_dir_all(&path).unwrap();
            host.create_space(SPACE, "dev-a", &path.to_string_lossy(), None, false).unwrap();
            let created = host
                .work_outline_mutate(
                    &WorkOutlineMutation::CreateWorkItem(CreateWorkItemParams {
                        space_id: SPACE.into(),
                        parent_work_item_id: None,
                        placement: WorkOutlinePlacement::Last,
                        title: "Alpha".into(),
                        description: None,
                        status: None,
                        operation_id: "op-project".into(),
                    }),
                    &user(),
                    &[],
                )
                .unwrap();
            let project = created.work_item_id.unwrap();
            host.work_outline_mutate(
                &WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
                    work_item_id: project.clone(),
                    changes: WorkItemChanges { is_project: Some(true), ..Default::default() },
                    operation_id: "op-mark".into(),
                }),
                &user(),
                &[],
            )
            .unwrap();
            host.work_outline_mutate(
                &WorkOutlineMutation::ProposeDirective(Box::new(ProposeDirectiveParams {
                    space_id: Some(SPACE.into()),
                    scope: DirectiveScope::space_root(),
                    kind: DirectiveKind::Decision,
                    topic: String::new(),
                    text: "Desktop slots a to f".into(),
                    source: None,
                    supersedes: Vec::new(),
                    expires_when: None,
                    rationale: None,
                    overrides: None,
                    routing_reason: None,
                    operation_id: "op-rule".into(),
                })),
                &user(),
                &[],
            )
            .unwrap();
            Rig { _dir: dir, host, project }
        }

        /// Record the project's set; returns the new revision's id.
        fn record(&self, op: &str, approved: bool) -> String {
            self.host
                .work_outline_mutate(
                    &WorkOutlineMutation::RecordDirectiveSetRevision(Box::new(RecordDirectiveSetRevisionParams {
                        space_id: SPACE.into(),
                        project_item_id: Some(self.project.clone()),
                        holder_chat_id: None,
                        approved,
                        operation_id: op.into(),
                    })),
                    &user(),
                    &[],
                )
                .unwrap()
                .directive_set_revision_id
                .unwrap()
        }

        fn listed(&self, work_item: Option<&str>) -> ListDirectivesReply {
            let params = ListDirectivesParams {
                space_id: SPACE.into(),
                work_item_id: work_item.map(str::to_owned),
                ..Default::default()
            };
            list(&self.host, &params, chrono::Utc::now().timestamp_millis()).unwrap()
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_returns_approved_base() {
        let rig = Rig::new();
        // A hand-off records an unapproved revision: there is no base yet.
        rig.record("rev-1", false);
        assert_eq!(rig.listed(Some(&rig.project)).approved_base, None);
        // The user approves the set: that revision is the base.
        let approved = rig.record("rev-2", true);
        let base = rig.listed(Some(&rig.project)).approved_base.expect("an approved base");
        assert_eq!(base.revision_id, approved);
        assert_eq!(base.revision_id, mast_proto::derive_id("rev-2", roles::SET_REVISION));
        assert_eq!(base.generation, 2);
        assert!(base.approved_at > 0);
        // A later unapproved revision does not move it.
        rig.record("rev-3", false);
        assert_eq!(rig.listed(Some(&rig.project)).approved_base, Some(base.clone()));
        // The Space-level set has its own revisions and none is approved.
        assert_eq!(rig.listed(None).approved_base, None);
        // The reply carries it on the wire only when set.
        let wire = serde_json::to_value(rig.listed(Some(&rig.project))).unwrap();
        assert_eq!(wire["approvedBase"]["generation"], 2);
    }
}
