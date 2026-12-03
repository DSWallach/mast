//! Project digests for the Space Manager (B2).
//!
//! A project role (a Manager or Coordinator scoped to a top-level item)
//! reports to the Space's Space Manager when that role is on and its holder
//! is live here; otherwise its report goes where it always went. What the
//! Space Manager receives is a bounded [`LeadDigest`] that names the sending
//! role, never the whole report, and one held digest per project: a newer
//! digest replaces the older one, so a batch wakes it once.
//!
//! Workers never report here: their events stop at their Lead or Manager
//! (see `parents_of` in `orchestrator_wakes`).

use mast_proto::{LeadDigest, LeadDigestStatus, StandingRole, StandingRoleKind};

use crate::workspace_host::WorkspaceHost;

/// Where a project role's report goes instead of its parent chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestRoute {
    /// The Space Manager's chat (before any hand-off redirect).
    pub space_manager_chat: String,
    pub space_id: String,
    /// The project the report is about: the role's scope item.
    pub project_item_id: String,
    pub from_role: StandingRoleKind,
}

/// Whether `role` is a project role: a Manager or Coordinator scoped to an
/// item with no parent in `space_id`.
pub fn is_project_role(workspace: &WorkspaceHost, space_id: &str, role: &StandingRole) -> bool {
    if !matches!(role.role, StandingRoleKind::Manager | StandingRoleKind::Coordinator) {
        return false;
    }
    let (ancestry, _) = workspace.item_ancestry(space_id, &role.scope_item_id);
    ancestry.len() == 1
}

/// The chat holding `space_id`'s Space Manager role, when the role is on and
/// that chat exists, is not archived, is in the Space and runs on
/// `device_id`. `None` means project reports go where they always went.
pub fn live_space_manager(workspace: &WorkspaceHost, space_id: &str, device_id: &str) -> Option<String> {
    let role = workspace.space_manager(space_id)?;
    if !role.is_enabled_space_manager() {
        return None;
    }
    let holder = role.current_chat_id?;
    let chat = workspace.chat(&holder).ok().flatten()?;
    (!chat.archived && chat.device_id == device_id && chat.space_id.as_deref() == Some(space_id)).then_some(holder)
}

/// Where `from`'s project digest goes, when `from` holds a project role and
/// its Space has a live Space Manager here. The report itself still goes to
/// a live parent; the Space Manager then gets a digest copy.
pub fn route(workspace: &WorkspaceHost, from: &str, device_id: &str) -> Option<DigestRoute> {
    let chat = workspace.chat(from).ok().flatten()?;
    let space_id = chat.space_id?;
    let role = workspace.standing_role_of_chat(from)?;
    if !is_project_role(workspace, &space_id, &role) {
        return None;
    }
    let space_manager_chat = live_space_manager(workspace, &space_id, device_id)?;
    (space_manager_chat != from).then_some(DigestRoute {
        space_manager_chat,
        space_id,
        project_item_id: role.scope_item_id,
        from_role: role.role,
    })
}

/// The digest the Space Manager reads for a project role's `report`, within
/// [`mast_proto::MAX_LEAD_DIGEST_TOKENS`]. `done` marks a completion.
pub fn project_digest(route: &DigestRoute, from: &str, report: &str, done: bool) -> String {
    let (blockers, rest): (Vec<&str>, Vec<&str>) = report.lines().partition(|line| blocker_text(line).is_some());
    let mut digest = LeadDigest::from_report(&route.project_item_id, from, &rest.join("\n"));
    digest.blockers = blockers.into_iter().filter_map(blocker_text).map(str::to_owned).collect();
    digest.from_role = Some(route.from_role);
    if done {
        digest.status = LeadDigestStatus::Done;
    }
    digest.bounded().render()
}

/// When `space_id`'s current Space status was written: the earlier of what
/// it says (`updatedAtMs`, agent-supplied) and when Mast recorded it, or 0
/// when it has none or it cannot be read.
pub fn space_status_updated_at(workspace: &WorkspaceHost, space_id: &str) -> i64 {
    workspace
        .artifacts_of_space(space_id)
        .into_iter()
        .filter(|artifact| artifact.archived_at.is_none())
        .filter(|artifact| artifact.role.as_deref().is_some_and(mast_proto::is_space_status_role))
        .filter_map(|artifact| {
            let content = std::fs::read_to_string(&artifact.stored_path).ok()?;
            let status = mast_proto::validate_space_status(&content).ok()?;
            Some(status.updated_at_ms.min(artifact.updated_at))
        })
        .max()
        .unwrap_or(0)
}

/// The text of a `Blocker: …` or `Blocked: …` line (any case), if it is one.
fn blocker_text(line: &str) -> Option<&str> {
    let line = line.trim();
    let (head, text) = line.split_once(':')?;
    let head = head.trim().trim_start_matches(['-', '*']).trim();
    (head.eq_ignore_ascii_case("blocker") || head.eq_ignore_ascii_case("blocked"))
        .then(|| text.trim())
        .filter(|text| !text.is_empty())
}

/// Whether a rendered project digest says Done.
pub fn is_done(rendered: &str) -> bool {
    rendered.lines().next().is_some_and(|header| header.ends_with("status: Done"))
}

/// The key prefix of `project`'s held digests: a newer one replaces them.
pub fn key_prefix(project_item_id: &str) -> String {
    format!("digest:{project_item_id}:")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route() -> DigestRoute {
        DigestRoute {
            space_manager_chat: "sm".into(),
            space_id: "space".into(),
            project_item_id: "proj".into(),
            from_role: StandingRoleKind::Manager,
        }
    }

    #[test]
    fn a_project_digest_names_its_role_and_stays_bounded() {
        let long = format!("Release cut.\n{}", "detail ".repeat(3_000));
        let digest = project_digest(&route(), "mgr", &long, false);
        assert!(digest.starts_with("[Project digest, manager, project proj, chat mgr] status: InProgress"), "{digest}");
        assert!(digest.contains("Release cut."));
        assert!(mast_proto::approx_tokens(&digest) <= mast_proto::MAX_LEAD_DIGEST_TOKENS);
        assert!(project_digest(&route(), "mgr", "All done", true).contains("status: Done"));
    }

    #[test]
    fn blocker_lines_become_the_digests_blockers() {
        let digest = project_digest(&route(), "mgr", "Release slipped\nBlocker: CI is red\n- blocked: waiting on keys", false);
        assert!(digest.contains("\nBlocker: CI is red") && digest.contains("\nBlocker: waiting on keys"), "{digest}");
        assert!(!digest.contains("blocked:"), "{digest}");
        assert!(!is_done(&digest));
        assert!(is_done(&project_digest(&route(), "mgr", "Shipped", true)));
    }

    #[test]
    fn digests_from_one_project_share_a_prefix_and_others_do_not() {
        assert!(format!("{}abc", key_prefix("proj")).starts_with(&key_prefix("proj")));
        assert!(!key_prefix("proj-2").starts_with(&key_prefix("proj")));
    }
}
