//! Moving a status written before the brief (D-94) to the brief, at its first
//! hand-off.
//!
//! A Manager or Coordinator status in the old layout is migrated when Mast
//! seeds a successor from it, and only then:
//!
//! - each Goals bullet becomes an unapproved focus directive proposal;
//! - the Decisions and Standing preferences bullets go through the import
//!   scanner as decision proposals;
//! - Open questions become the brief's waiting-on field (Next steps, from the
//!   old Coordinator status, its what-is-next field);
//! - Active work items, Workers, Pending wakes and Recent user requests are
//!   dropped: the hand-off packet renders them from records.
//!
//! The successor gets the brief, never the old Decisions text. Stored
//! revisions are not touched. The writes are idempotent (the import's
//! operation ids), so a second hand-off from the same status adds nothing.
//! When the ledger refuses a row (a paired device without ledger v2 refuses a
//! focus row), the seed falls back to the old status with its Decisions and
//! Standing preferences replaced by a pointer to the directive list.
//!
//! Nothing here runs on a directive review (D-118): the only caller is the
//! hand-off, and a status that is already a brief is passed through without
//! a write.

use mast_proto::directives::{DirectiveKind, DirectiveScope, DirectiveSource, DirectiveView};
use mast_proto::{StatusLayout, WorkOutlineActor, WorkOutlineActorKind};

use crate::WorkspaceHost;
use crate::directives::import::{self, Source};

/// Whose status is migrated: it names the record in each import locator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StatusOwner {
    Manager,
    Coordinator,
}

impl StatusOwner {
    fn locator_prefix(self) -> &'static str {
        match self {
            Self::Manager => "managerStatus",
            Self::Coordinator => "coordinatorStatus",
        }
    }

    /// Where the full text of a migrated status is: its stored revision.
    fn revision_pointer(self, revision: u32) -> String {
        match self {
            Self::Manager => format!("revision {revision} of the Manager status (`briefing_read` kind `manager-status`)"),
            Self::Coordinator => format!("revision {revision} of the Coordinator status artifact on this item"),
        }
    }
}

/// What migrating one old-layout status writes and seeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Migration {
    /// The brief the successor is seeded with.
    pub brief: String,
    /// Focus proposals (one per Goals bullet), then decision proposals.
    pub sources: Vec<Source>,
}

/// The migration of `status`, or `None` when it is already a brief.
/// `revision` is the stored revision the status was read from: a brief field
/// cut at the section limit points to it.
pub(crate) fn plan(
    owner: StatusOwner, item_id: &str, status: &str, now: &str, revision: Option<u32>,
) -> Option<Migration> {
    if mast_proto::status_layout(status) == StatusLayout::Brief {
        return None;
    }
    let mut legacy = mast_proto::parse_legacy_status(status);
    if legacy.updated.is_none() {
        legacy.updated = Some(now.to_owned());
    }
    let prefix = owner.locator_prefix();
    let locator = format!("{prefix}:{item_id}/goals");
    let mut sources: Vec<Source> = legacy
        .goals
        .iter()
        .map(|goal| import::clip(goal))
        .filter(|goal| !goal.is_empty())
        .map(|text| Source {
            locator: locator.clone(),
            kind: DirectiveKind::Focus,
            text,
            source: DirectiveSource::Import { locator: locator.clone() },
            scope: DirectiveScope::work_item(item_id),
            copy: None,
        })
        .collect();
    sources.extend(import::status_sources(prefix, item_id, status));
    // The same wording under Decisions and Standing preferences (or twice in
    // one section) is one proposal: the first is kept.
    let mut seen: Vec<(DirectiveKind, String)> = Vec::new();
    sources.retain(|source| {
        let key = (source.kind, bare(&source.text));
        let fresh = !seen.contains(&key);
        if fresh {
            seen.push(key);
        }
        fresh
    });
    let full_text = revision.map(|revision| owner.revision_pointer(revision));
    Some(Migration { brief: mast_proto::legacy_status_brief(&legacy, full_text.as_deref()), sources })
}

/// A statement without a trailing attribution marker such as
/// `(user, 11-20)` or `(coordinator, 14:45Z)`, a final full stop and case.
/// The marker is one word, a comma and one more token; any other trailing
/// parenthetical, with a comma or not (`(see notes, p2)`), is the statement's.
fn bare(text: &str) -> String {
    let mut text = text.trim();
    if let Some(inner) = text.strip_suffix(')')
        && let Some(open) = inner.rfind('(')
        && is_attribution(&inner[open + 1..])
    {
        text = text[..open].trim_end();
    }
    text.trim_end_matches('.').split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// `who, when`: one word naming who said it, then one token naming when.
fn is_attribution(marker: &str) -> bool {
    let Some((who, when)) = marker.split_once(',') else { return false };
    let (who, when) = (who.trim(), when.trim());
    !who.is_empty()
        && who.chars().all(char::is_alphabetic)
        && !when.is_empty()
        && !when.contains(char::is_whitespace)
}

/// `sources` without those the ledger already holds in any state. A decision
/// David retired or replaced is never proposed again from an old status.
pub(crate) fn without_recorded(sources: Vec<Source>, views: &[DirectiveView]) -> Vec<Source> {
    let recorded: std::collections::BTreeSet<String> = views.iter().map(|view| bare(&view.text)).collect();
    sources.into_iter().filter(|source| !recorded.contains(&bare(&source.text))).collect()
}

/// The status a successor of `item_id` is seeded with: a brief as it stands;
/// an old-layout status migrated (see the module docs).
/// `revision` is the stored revision `status` was read from, when known.
pub(crate) fn migrate_for_handoff(
    workspace: &WorkspaceHost, space: Option<&str>, item_id: &str, owner: StatusOwner, status: String,
    revision: Option<u32>,
) -> String {
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M UTC").to_string();
    let Some(migration) = plan(owner, item_id, &status, &now, revision) else { return status };
    let fallback = |status: String| {
        crate::automatic_manager_handoff::substitute_directive_sections(workspace, space, item_id, status)
    };
    let Some(space) = space else { return fallback(status) };
    let views = workspace.directive_views(space, crate::now_ms());
    let sources = without_recorded(migration.sources, &views);
    let actor = WorkOutlineActor {
        kind: WorkOutlineActorKind::System,
        device_id: workspace.device_id().to_owned(),
        chat_id: None,
        message_id: None,
    };
    let written = import::write(space, workspace.device_id(), &sources, &views, |mutation| {
        workspace.work_outline_mutate(mutation, &actor, &[])
    });
    if written.failed > 0 {
        tracing::warn!(item = %item_id, failed = written.failed, "status migration: the ledger refused rows; seeding the old status");
        return fallback(status);
    }
    tracing::info!(item = %item_id, created = written.created.len(), unchanged = written.unchanged, "status migrated to the brief");
    migration.brief
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS: &str = include_str!("../tests/fixtures/directives/manager-status.md");
    const NOW: &str = "2026-12-04 09:00 UTC";

    fn migration() -> Migration {
        plan(StatusOwner::Manager, "proj", STATUS, NOW, None).expect("the fixture is the old layout")
    }

    #[test]
    fn status_migration_proposes_each_goal_as_focus() {
        let focus: Vec<_> = migration().sources.into_iter().filter(|s| s.kind == DirectiveKind::Focus).collect();
        assert_eq!(focus.len(), 1);
        assert_eq!(focus[0].text, "Ship v0.3.0.");
        assert_eq!(focus[0].scope, DirectiveScope::work_item("proj"));
        assert_eq!(focus[0].source, DirectiveSource::Import { locator: "managerStatus:proj/goals".into() });
    }

    #[test]
    fn status_migration_imports_decisions_and_preferences() {
        let decisions: Vec<_> =
            migration().sources.into_iter().filter(|s| s.kind == DirectiveKind::Decision).collect();
        assert_eq!(decisions, import::parse_status("proj", STATUS));
        assert_eq!(decisions.len(), 9);
    }

    #[test]
    fn status_migration_seeds_a_brief_without_the_decisions_text() {
        let brief = migration().brief;
        assert_eq!(mast_proto::validate_manager_status(&brief), Ok(()), "{brief}");
        assert!(brief.starts_with(&format!("Updated: {NOW}")));
        for absent in [
            "option A", "Haiku", "Prices synced", "Landing order", "Ship v0.3.0", "W5-T11", "24 follow up", "(user, ",
        ] {
            assert!(!brief.contains(absent), "{absent} reached the brief:\n{brief}");
        }
        let sections = mast_proto::status_sections(&brief);
        let waiting = &sections.iter().find(|(h, _)| *h == "What I am waiting on").unwrap().1;
        assert!(waiting.contains("Required Action 45e3dcf1") && waiting.contains("Retry MacBook pairing"));
    }

    #[test]
    fn status_migration_reads_an_old_coordinator_status() {
        let status = "## Goal\nShip the soak\n\n## Workers and what each is doing\n- w1: tests\n\n\
## Decisions\n- One job per slot a/b/c, cap 3 total (user, 11-20)\n\n## Next steps\n- merge w1\n";
        let migration = plan(StatusOwner::Coordinator, "item", status, NOW, None).unwrap();
        let locators: Vec<_> = migration.sources.iter().map(|s| (s.kind, s.locator.as_str())).collect();
        assert_eq!(
            locators,
            [
                (DirectiveKind::Focus, "coordinatorStatus:item/goals"),
                (DirectiveKind::Decision, "coordinatorStatus:item/decisions"),
            ]
        );
        assert!(!migration.brief.contains("cap 3") && !migration.brief.contains("w1: tests"));
        let next = &mast_proto::status_sections(&migration.brief)[1];
        assert_eq!(next, &("What is next", "- merge w1".to_owned()));
    }

    #[test]
    fn status_migration_is_idempotent_by_operation_id() {
        let first = migration();
        let again = plan(StatusOwner::Manager, "proj", STATUS, "2026-12-05 10:00 UTC", None).unwrap();
        let ids = |m: &Migration| m.sources.iter().map(|s| import::operation_id(s, 0)).collect::<Vec<_>>();
        assert_eq!(ids(&first), ids(&again));
    }

    #[test]
    fn status_migration_skips_what_the_ledger_already_holds() {
        let view: DirectiveView = serde_json::from_value(serde_json::json!({
            "id": "d1", "label": "D-1", "text": "Haiku 5.5, never Haiku 4.5, including the code constant.",
            "status": {"state": "proposed"}
        }))
        .unwrap();
        let sources = migration().sources;
        let kept = without_recorded(sources.clone(), std::slice::from_ref(&view));
        assert_eq!(kept.len(), sources.len() - 1);
        assert!(kept.iter().all(|s| !s.text.starts_with("Haiku 5.5, never")));
        assert_eq!(bare("One job per slot a/b/c, cap 3 total (user, 11-20)"), bare("One job per slot a/b/c, cap 3 total."));
        assert_eq!(bare("Use option A (see notes)"), "use option a (see notes)");
    }

    #[test]
    fn status_migration_bare_keeps_a_parenthetical_that_is_not_an_attribution() {
        assert_eq!(bare("Cap 3 total (coordinator, 14:45Z)"), "cap 3 total");
        assert_eq!(bare("Use option A (see notes, p2)."), "use option a (see notes, p2)");
        assert_eq!(bare("Slots a, b (or c, d)"), "slots a, b (or c, d)");
        assert_ne!(bare("Use option A (see notes, p2)"), bare("Use option A"));
    }

    #[test]
    fn status_migration_proposes_a_repeated_decision_once() {
        let status = "## Goals\n- Ship the soak\n\n## Decisions\n- One job per slot (user, 11-20)\n\n\
## Standing preferences\n- One job per slot.\n- Never push to fedora\n\n## Next steps\n- merge w1\n";
        let migration = plan(StatusOwner::Coordinator, "item", status, NOW, None).unwrap();
        let decisions: Vec<_> =
            migration.sources.iter().filter(|s| s.kind == DirectiveKind::Decision).map(|s| s.text.as_str()).collect();
        assert_eq!(decisions.len(), 2, "{decisions:?}");
        assert!(decisions[0].starts_with("One job per slot"), "{decisions:?}");
        assert!(decisions[1].starts_with("Never push to fedora"), "{decisions:?}");
    }

    #[test]
    fn status_migration_folds_nested_goals_into_one_proposal() {
        let status = "## Goals\n- Ship v0.3.0\n  - before the UI overhaul\n  - with the soak green\n\
- Keep the laptop cool\n\n## Next steps\n- merge w1\n";
        let migration = plan(StatusOwner::Coordinator, "item", status, NOW, None).unwrap();
        let focus: Vec<_> =
            migration.sources.iter().filter(|s| s.kind == DirectiveKind::Focus).map(|s| s.text.as_str()).collect();
        assert_eq!(focus.len(), 2, "{focus:?}");
        assert!(
            focus[0].contains("Ship v0.3.0")
                && focus[0].contains("before the UI overhaul")
                && focus[0].contains("with the soak green"),
            "{focus:?}"
        );
        assert_eq!(focus[1], "Keep the laptop cool");
    }

    #[test]
    fn status_migration_cut_field_points_to_the_stored_revision() {
        let status = format!("## Goals\n- Ship\n\n## Next steps\n- {}\n", "x".repeat(2_000));
        let migration = plan(StatusOwner::Coordinator, "item", &status, NOW, Some(4)).unwrap();
        let next = &mast_proto::status_sections(&migration.brief)[1].1;
        assert!(next.ends_with("revision 4 of the Coordinator status artifact on this item]"), "{next}");
    }

    /// D-118: a brief, which is what every status is once a role publishes
    /// after the change, is passed through with no plan and no write; and no
    /// directive review is a state-changing agent tool, so approving or
    /// accepting directives never makes a status owed or starts a hand-off.
    #[test]
    fn status_migration_and_manager_status_ignore_directive_review_commits() {
        let brief = mast_proto::render_status_brief(NOW, "x", "y", "None");
        assert_eq!(plan(StatusOwner::Manager, "proj", &brief, NOW, None), None);
        for tool in crate::manager_status::STATE_CHANGING_TOOLS {
            assert!(!tool.contains("review"), "{tool}");
        }
        assert!(!crate::manager_status::is_state_changing(mast_rpc::methods::REVIEW_DIRECTIVES));
    }
}
