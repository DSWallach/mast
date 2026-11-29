//! When a worker chat is *finished*: safe to archive without losing anything
//! the user still needs. One pure rule, shared by the Team tab (rows and
//! "Archive finished"), `list_chats` / `get_chat`, and the `archive_chat`
//! agent tool, plus the project-scope test for which chats an orchestrator may
//! archive and a small in-memory log of agent archives.
//!
//! A chat is archivable when it is idle (not working, awaiting input, or with
//! a queued message), has no open Required Actions, and at least one of:
//! its item is completed; all its own linked PRs are merged or closed; it raised a
//! "Ready to merge" that was resolved; it has been idle for more than
//! [`IDLE_DAYS`] days with its item completed or archived.

use std::collections::HashSet;
use std::sync::{Mutex, MutexGuard, PoisonError};

use chrono::{DateTime, Duration, Utc};
use mast_proto::{
    Chat, ChatIndicator, UserActionRequestView, WorkItemEffectiveStatus, WorkItemView,
    WorkOutlineSnapshot,
};
use serde::{Deserialize, Serialize};

/// Idle longer than this, with the item completed or archived, is finished.
pub const IDLE_DAYS: i64 = 3;

/// The verdict, shaped for JSON (`archivable` + `reason`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Archivable {
    pub archivable: bool,
    pub reason: String,
}

impl Archivable {
    fn yes(reason: impl Into<String>) -> Self {
        Self {
            archivable: true,
            reason: reason.into(),
        }
    }

    fn no(reason: impl Into<String>) -> Self {
        Self {
            archivable: false,
            reason: reason.into(),
        }
    }
}

/// Everything the rule reads about one chat.
pub struct ArchivableInput<'a> {
    pub chat: &'a Chat,
    pub indicator: ChatIndicator,
    /// The chat has a queued (not yet sent) message.
    pub queued: bool,
    /// The chat's work item, when it has one.
    pub item: Option<&'a WorkItemView>,
    /// Every Required Action the chat originated (open and resolved).
    pub requests: Vec<&'a UserActionRequestView>,
    /// States of the chat's own linked PRs ("MERGED", "CLOSED", "OPEN", ...).
    pub pr_states: Vec<String>,
    pub now: DateTime<Utc>,
}

/// Additional evidence required before an automatic archive. Unknown evidence
/// must be represented as `false`; old chats may predate these receipts.
pub struct AutomaticArchiveEvidence {
    pub assignment_relinquished: bool,
    pub final_report_delivered: bool,
    pub owned_work_absent: bool,
    pub explicitly_kept: bool,
}

/// The automatic policy is stricter than the manual "Archive finished"
/// suggestion. Callers must re-evaluate these facts at the archive boundary.
pub fn automatic_archivable(
    input: &ArchivableInput<'_>,
    evidence: &AutomaticArchiveEvidence,
) -> Archivable {
    if evidence.explicitly_kept {
        return Archivable::no("the handoff explicitly kept this chat");
    }
    if !evidence.assignment_relinquished {
        return Archivable::no("assignment completion is not confirmed");
    }
    if !evidence.final_report_delivered {
        return Archivable::no("final report delivery is not confirmed");
    }
    if !evidence.owned_work_absent {
        return Archivable::no("absence of owned background work is not confirmed");
    }
    // Reuse the existing safety gates, but an explicitly relinquished
    // assignment can finish even while its work item remains active.
    safety_block(input)
        .unwrap_or_else(|| Archivable::yes("assignment ended and final report was delivered"))
}

/// Whether a durable PR link represents work owned by the chat.
pub fn owns_pr_link(link: &mast_proto::ChatPrLink) -> bool {
    matches!(
        link.source,
        mast_proto::ChatLinkSource::Manual
            | mast_proto::ChatLinkSource::CreatedInChat
            | mast_proto::ChatLinkSource::Branch
            | mast_proto::ChatLinkSource::DiffTarget
    )
}

/// Open handoffs that explicitly identify a branch in a diff link or Branch fact.
pub fn open_handoffs_for_branch<'a>(
    snapshot: &'a WorkOutlineSnapshot,
    branch: &str,
) -> Vec<&'a UserActionRequestView> {
    open_handoffs_for_pr(snapshot, branch, "")
}

/// Open handoffs that explicitly identify this PR or its head branch.
pub fn open_handoffs_for_pr<'a>(
    snapshot: &'a WorkOutlineSnapshot,
    branch: &str,
    pr_url: &str,
) -> Vec<&'a UserActionRequestView> {
    use mast_proto::work_outline_user_actions::{RequestLinkTarget, UserActionKind};
    let canonical_link = |value: &str| {
        value
            .trim()
            .to_ascii_lowercase()
            .starts_with("https://github.com/")
            .then(|| crate::chat_links::canonicalize_pr_url(value))
    };
    let canonical = crate::chat_links::canonicalize_pr_url(pr_url);
    let external_id = canonical
        .strip_prefix("https://github.com/")
        .and_then(|path| path.split_once("/pull/"))
        .map(|(repo, number)| format!("{repo}#{number}"));
    snapshot.user_action_requests.iter().filter(|request| {
        let branch_matches = !branch.is_empty() && (request.links.iter().any(|link| {
            matches!(&link.target, RequestLinkTarget::Diff { branch: Some(value) } if value == branch)
        }) || request.facts.iter().any(|fact| {
            fact.label.eq_ignore_ascii_case("branch") && fact.value.trim() == branch
        }));
        let pr_matches = !canonical.is_empty() && (request.links.iter().any(|link| {
            matches!(&link.target, RequestLinkTarget::Pr { url } | RequestLinkTarget::Url { url } if canonical_link(url).as_deref() == Some(canonical.as_str()))
        }) || request.facts.iter().any(|fact| {
            (fact.label.eq_ignore_ascii_case("pr") || fact.label.eq_ignore_ascii_case("pull request")) && (canonical_link(&fact.value).as_deref() == Some(canonical.as_str())
                || external_id.as_ref().is_some_and(|id| fact.value.trim().eq_ignore_ascii_case(id)))
        }));
        request.is_open() && request.effective_kind() == UserActionKind::Handoff
            && (branch_matches || pr_matches)
    }).collect()
}

/// The requests a chat originated, from the outline snapshot.
pub fn requests_of<'a>(
    snapshot: &'a WorkOutlineSnapshot,
    chat_id: &str,
) -> Vec<&'a UserActionRequestView> {
    snapshot
        .user_action_requests
        .iter()
        .filter(|r| r.chat_id == chat_id && !r.deduped)
        .collect()
}

/// The rule. The first failing gate names the reason; otherwise the first
/// matching finish condition does.
pub fn archivable(input: &ArchivableInput<'_>) -> Archivable {
    if let Some(block) = safety_block(input) {
        return block;
    }
    let item_completed = input
        .item
        .is_some_and(|i| matches!(i.effective_status, WorkItemEffectiveStatus::Completed));
    if item_completed {
        return Archivable::yes("its item is completed");
    }
    let closed = |s: &String| matches!(s.to_ascii_uppercase().as_str(), "MERGED" | "CLOSED");
    if !input.pr_states.is_empty() && input.pr_states.iter().all(closed) {
        let merged = input
            .pr_states
            .iter()
            .all(|s| s.eq_ignore_ascii_case("MERGED"));
        return Archivable::yes(if merged {
            "its PR is merged"
        } else {
            "its PR is merged or closed"
        });
    }
    if input.requests.iter().any(|r| {
        !r.is_open()
            && r.effective_kind() == mast_proto::work_outline_user_actions::UserActionKind::Handoff
    }) {
        return Archivable::yes("its Ready to merge was resolved");
    }
    let item_archived = input.item.is_some_and(|i| i.archived_at.is_some());
    if item_completed || item_archived {
        let last = input.chat.last_message_at.unwrap_or(input.chat.created_at);
        if input.now - last > Duration::days(IDLE_DAYS) {
            return Archivable::yes(format!("idle for more than {IDLE_DAYS} days"));
        }
    }
    Archivable::no("not finished: item open, no merged PR, no resolved Ready to merge")
}

/// The automatic reconcile verdict for a chat the Team tab counts. It archives
/// only on confirmed completion (the chat's work item is completed) and never
/// because of idle time, a merged PR or a resolved Ready to merge alone. Every
/// other chat is kept, and the reason says what evidence is missing.
pub fn reconcile(input: &ArchivableInput<'_>) -> Archivable {
    if let Some(block) = safety_block(input) {
        return block;
    }
    let Some(item) = input.item else {
        return Archivable::no("no work item assignment, so completion cannot be confirmed");
    };
    if matches!(item.effective_status, WorkItemEffectiveStatus::Completed) {
        return Archivable::yes("its work item is completed");
    }
    let merged = !input.pr_states.is_empty()
        && input.pr_states.iter().all(|s| s.eq_ignore_ascii_case("MERGED"));
    let title = item.title.trim();
    Archivable::no(if item.archived_at.is_some() {
        format!("its work item \"{title}\" was archived without being completed")
    } else if merged {
        format!("its PR is merged but its work item \"{title}\" is not completed")
    } else {
        format!("its work item \"{title}\" is not completed")
    })
}

/// The chats a finished project's closeout archives, and why it keeps the rest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CloseoutArchive {
    /// Chat ids to archive.
    pub archive: Vec<String>,
    /// Chat ids kept, each with the reason [`reconcile`] gave.
    pub keep: Vec<(String, String)>,
}

/// Decide, chat by chat, what closeout archives. This only ever names chats:
/// the project's child Work Items stay visible and unarchived (D5), and a chat
/// whose item is not completed, or that is busy or has an open Required
/// Action, is kept with its reason.
pub fn plan_closeout(inputs: &[ArchivableInput<'_>]) -> CloseoutArchive {
    let mut plan = CloseoutArchive::default();
    for input in inputs {
        let verdict = reconcile(input);
        if verdict.archivable {
            plan.archive.push(input.chat.id.clone());
        } else {
            plan.keep.push((input.chat.id.clone(), verdict.reason));
        }
    }
    plan
}

/// What a project worktree still holds that closeout must not throw away.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorktreeState {
    pub path: String,
    /// Uncommitted or untracked changes.
    pub dirty: bool,
    /// Commits on the worktree's HEAD that are not on the integration target.
    pub unlanded_commits: u32,
}

/// Why closeout must wait, or `Ok` when archiving the chats and pruning the
/// worktrees loses nothing. Run it before either: pruning a worktree with
/// unlanded commits or uncommitted changes destroys that work.
pub fn closeout_guard(worktrees: &[WorktreeState]) -> Result<(), String> {
    let held: Vec<String> = worktrees
        .iter()
        .filter(|w| w.dirty || w.unlanded_commits > 0)
        .map(|w| match (w.dirty, w.unlanded_commits) {
            (true, 0) => format!("{} has uncommitted changes", w.path),
            (false, n) => format!("{} has {n} unlanded commit(s)", w.path),
            (true, n) => format!("{} has uncommitted changes and {n} unlanded commit(s)", w.path),
        })
        .collect();
    if held.is_empty() {
        Ok(())
    } else {
        Err(format!("closeout would lose work: {}", held.join("; ")))
    }
}

/// Read one worktree's state: dirty, and how many commits it has beyond
/// `target_ref` (the branch the project lands on). Any git failure is an
/// error, never "clean".
pub fn inspect_worktree(path: &std::path::Path, target_ref: &str) -> Result<WorktreeState, String> {
    let run = |args: &[&str]| -> Result<String, String> {
        let _permit = crate::git_gate::acquire_blocking("archivable:worktree");
        let out = mast_harness::git_command()
            .current_dir(path)
            .args(["-c", "core.fsmonitor=false"])
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            // A read-only look must not take the index lock a user's own git
            // command (or a worker's) may be holding.
            .env("GIT_OPTIONAL_LOCKS", "0")
            .output()
            .map_err(|e| format!("git {}: {e}", args.join(" ")))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
        } else {
            Err(format!("git {} in {}: {}", args.join(" "), path.display(), String::from_utf8_lossy(&out.stderr).trim()))
        }
    };
    let dirty = !run(&["status", "--porcelain", "--untracked-files=all"])?.is_empty();
    let range = format!("{target_ref}..HEAD");
    let unlanded_commits = run(&["rev-list", "--count", &range])?
        .parse()
        .map_err(|e| format!("git rev-list --count {range}: {e}"))?;
    Ok(WorktreeState { path: path.display().to_string(), dirty, unlanded_commits })
}

/// [`inspect_worktree`] for async callers: the git calls and the git gate block,
/// so they run on the blocking pool, not on a runtime worker.
pub async fn inspect_worktree_async(path: std::path::PathBuf, target_ref: String) -> Result<WorktreeState, String> {
    tokio::task::spawn_blocking(move || inspect_worktree(&path, &target_ref))
        .await
        .map_err(|e| format!("worktree inspection did not finish: {e}"))?
}

fn safety_block(input: &ArchivableInput<'_>) -> Option<Archivable> {
    if input.chat.archived {
        return Some(Archivable::no("already archived"));
    }
    match input.indicator {
        ChatIndicator::Working => return Some(Archivable::no("still working")),
        ChatIndicator::AwaitingInput => return Some(Archivable::no("waiting for input")),
        _ => {}
    }
    if input.queued {
        return Some(Archivable::no("has a queued message"));
    }
    if input.requests.iter().any(|r| r.is_open()) {
        return Some(Archivable::no("has an open Required Action"));
    }
    None
}

/// The chats an orchestrator may archive: chats it created (`parent_chat_id`)
/// and chats on items inside its project's worker destination. Never the
/// orchestrator itself.
pub fn worker_scope(
    snapshot: &WorkOutlineSnapshot,
    chats: &[Chat],
    orchestrator: &str,
    orchestrator_item: Option<&str>,
) -> HashSet<String> {
    let mut scope: HashSet<String> = chats
        .iter()
        .filter(|c| c.parent_chat_id.as_deref() == Some(orchestrator))
        .map(|c| c.id.clone())
        .collect();
    if let Some(item) = orchestrator_item
        && let Some(project) = snapshot.project_root(item)
        && let Some(destination) = project.worker_destination_id.as_deref()
    {
        scope.extend(
            snapshot
                .assignments
                .iter()
                .filter(|a| {
                    a.work_item_id
                        .as_deref()
                        .is_some_and(|i| snapshot.is_within(destination, i))
                })
                .map(|a| a.chat_id.clone()),
        );
    }
    scope.remove(orchestrator);
    scope
}

/// One agent archive, for the outline's Recent changes and undo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentArchive {
    pub space_id: String,
    pub chat_id: String,
    pub chat_title: Option<String>,
    pub orchestrator_chat_id: String,
    pub orchestrator_title: Option<String>,
    pub reason: String,
    /// Archived with `force: true` although the rule said no.
    pub forced: bool,
    pub at_ms: i64,
    /// Monotonic per process, so a poller can ask for "after N".
    pub seq: u64,
}

const LOG_CAP: usize = 200;

/// In-memory log of agent archives (not persisted).
#[derive(Default)]
pub struct AgentArchiveLog {
    entries: Mutex<(u64, Vec<AgentArchive>)>,
}

impl AgentArchiveLog {
    fn guard(&self) -> MutexGuard<'_, (u64, Vec<AgentArchive>)> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn record(&self, mut entry: AgentArchive) {
        let mut guard = self.guard();
        guard.0 += 1;
        entry.seq = guard.0;
        guard.1.push(entry);
        if guard.1.len() > LOG_CAP {
            guard.1.remove(0);
        }
    }

    /// Entries with `seq > after`, oldest first.
    pub fn since(&self, after: u64) -> Vec<AgentArchive> {
        self.guard()
            .1
            .iter()
            .filter(|e| e.seq > after)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests;
