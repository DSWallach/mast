//! The engine's [`ProjectPort`] for the spec loop: `S3`-`S7` read from the work
//! outline, the merge queue and git, and closeout and the user requests written
//! through the registry.
//!
//! The driver observes; it never lands, merges, pushes or launches anything.
//! `S4` waits until every Lead lane's integration branch, armed or disarmed,
//! is on `main` (promoting one is the Manager's fast-forward), and `S5` reads
//! the commit on `main` that holds every landing of the project. A lane
//! promoted without a fast-forward, or deleted before its work reached `main`,
//! raises a Required Action that says how to point its branch at `main`.
//! `S6` fills the audit request from the project's landings
//! ([`ProjectPort::audit_context`]). Closeout archives only the chats
//! [`crate::archivable::reconcile`] calls finished, as the archive sweep
//! judges them, and removes only clean, landed linked worktrees of chats it
//! archived.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use mast_proto::work_outline::{derive_id, roles};
use mast_proto::work_outline_user_actions::UserActionKind;
use mast_proto::{ExecutionScale, WorkOutlineSnapshot};

use crate::archivable::{ArchivableInput, WorktreeState, inspect_worktree_async, reconcile, requests_of};
use crate::merge_queue::MergeQueue;
use crate::review_dispatch::ReviewerCandidate;
use crate::spec_orchestrator::{Closeout, Executed, Integrated, LeadMerge};
use crate::spec_world::{AuditContext, ProjectPort};
use crate::work_outline::WorkOutlineService;
use crate::workspace_host::WorkspaceHost;

/// The branch the project lands on.
pub const MAIN_REF: &str = "refs/heads/main";

/// [`ProjectPort`] over the engine's own state.
pub struct OutlineProject {
    pub workspace: WorkspaceHost,
    pub work_outline: Arc<WorkOutlineService>,
    pub space_id: String,
    /// `None` on an engine without a merge queue: no Lead lanes, and no
    /// integrated commit to read.
    pub merge_queue: Option<MergeQueue>,
    /// Live turn state, so closeout never archives a chat mid-turn.
    pub activity: Arc<dyn ChatActivity>,
}

/// A chat's live turn state, as the worker archive sweep reads it.
pub trait ChatActivity: Send + Sync {
    /// The chat's dispatch lock, held while closeout archives it. `None` while
    /// a turn is being dispatched.
    fn lock_dispatch(&self, chat_id: &str) -> Option<Box<dyn Send>>;
    /// `Working` or `AwaitingInput` from the live session; `None` otherwise.
    fn live_indicator(&self, chat_id: &str) -> Option<mast_proto::ChatIndicator>;
    /// Whether the chat has a turn queued.
    fn queued(&self, chat_id: &str) -> bool;
    /// After the chat is archived: cancel its queued builds.
    fn archived(&self, chat_id: &str);
}

/// No live sessions, queue or builds (an engine without them, and tests).
pub struct NoActivity;

impl ChatActivity for NoActivity {
    fn lock_dispatch(&self, _: &str) -> Option<Box<dyn Send>> {
        Some(Box::new(()))
    }
    fn live_indicator(&self, _: &str) -> Option<mast_proto::ChatIndicator> {
        None
    }
    fn queued(&self, _: &str) -> bool {
        false
    }
    fn archived(&self, _: &str) {}
}

/// The engine's sessions, turn queue and build queue.
pub struct EngineChatActivity {
    pub workspace: WorkspaceHost,
    pub sessions: crate::sessions::SessionsEngine,
    pub doc_host: crate::doc_host::DocHost,
    pub build_jobs: Option<crate::build_jobs::BuildJobs>,
}

impl ChatActivity for EngineChatActivity {
    fn lock_dispatch(&self, chat_id: &str) -> Option<Box<dyn Send>> {
        self.sessions.try_lock_dispatch(chat_id).map(|guard| Box::new(guard) as Box<dyn Send>)
    }
    fn live_indicator(&self, chat_id: &str) -> Option<mast_proto::ChatIndicator> {
        self.sessions.session_status(chat_id).and_then(|session| match session.status {
            mast_proto::SessionStatus::Working => Some(mast_proto::ChatIndicator::Working),
            mast_proto::SessionStatus::AwaitingInput => Some(mast_proto::ChatIndicator::AwaitingInput),
            _ => None,
        })
    }
    fn queued(&self, chat_id: &str) -> bool {
        self.doc_host.queued_count(chat_id) > 0
    }
    fn archived(&self, chat_id: &str) {
        // As the archive sweep: not when a hand-off successor took the work.
        if let Some(jobs) = &self.build_jobs
            && self.workspace.archived_without_successor(chat_id)
        {
            jobs.cancel_for_archived_chat(chat_id);
        }
    }
}

impl OutlineProject {
    /// The project's live descendants (not the project item itself).
    fn descendants(snapshot: &WorkOutlineSnapshot, project_id: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![project_id.to_owned()];
        while let Some(parent) = stack.pop() {
            for item in snapshot.items.iter().filter(|i| i.parent_work_item_id.as_deref() == Some(parent.as_str())) {
                if item.archived_at.is_none() {
                    out.push(item.id.clone());
                }
                stack.push(item.id.clone());
            }
        }
        out
    }

    /// Unarchived chats assigned to an item below the project. The project's
    /// own chats (its Manager) are never closed out by the loop.
    fn project_chats(&self, project_id: &str) -> Result<(WorkOutlineSnapshot, Vec<mast_proto::Chat>), String> {
        let snapshot = self.work_outline.snapshot(&self.space_id);
        snapshot.item(project_id).ok_or("the project is not in the work outline")?;
        let below: HashSet<String> = Self::descendants(&snapshot, project_id).into_iter().collect();
        let assigned: HashSet<&str> = snapshot
            .assignments
            .iter()
            .filter(|a| a.state == mast_proto::work_outline::WorkItemChatAssignmentState::Associated)
            .filter(|a| a.work_item_id.as_deref().is_some_and(|item| below.contains(item)))
            .map(|a| a.chat_id.as_str())
            .collect();
        let chats = self
            .workspace
            .read_chats()
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|c| !c.archived && c.space_id.as_deref() == Some(self.space_id.as_str()) && assigned.contains(c.id.as_str()))
            .collect();
        Ok((snapshot, chats))
    }

    /// The checkouts a chat works in: the worktrees it bound with
    /// `bind_chat_worktree` (or the Changes pane), else its `cwd`. Canonical.
    fn chat_worktrees(&self, chat: &mast_proto::Chat) -> Result<Vec<String>, String> {
        let bound = self.workspace.chat_diff_targets(&chat.id).map_err(|e| e.to_string())?.map(|row| row.targets).unwrap_or_default();
        let paths: Vec<String> = if bound.is_empty() { chat.cwd.iter().cloned().collect() } else { bound.into_iter().map(|t| t.path).collect() };
        Ok(paths.into_iter().map(|p| canonical(&p)).collect())
    }

    /// Every checkout a live chat anywhere uses: its `cwd` and each bound worktree.
    fn paths_in_use(&self) -> Result<HashSet<String>, String> {
        let rows: HashMap<String, Vec<String>> = self
            .workspace
            .all_chat_diff_targets()
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|row| (row.chat_id, row.targets.into_iter().map(|t| t.path).collect()))
            .collect();
        let mut in_use = HashSet::new();
        for chat in self.workspace.read_chats().map_err(|e| e.to_string())?.into_iter().filter(|c| !c.archived) {
            in_use.extend(chat.cwd.iter().map(|p| canonical(p)));
            in_use.extend(rows.get(&chat.id).into_iter().flatten().map(|p| canonical(p)));
        }
        Ok(in_use)
    }

    /// One open request per key: a repeat returns the open one whatever its
    /// text; once the user resolved it, the next call raises a fresh one.
    fn request(&self, project_id: &str, key: &str, text: &str, kind: Option<UserActionKind>) -> Result<String, String> {
        for _ in 0..8 {
            let snapshot = self.work_outline.snapshot(&self.space_id);
            let mine: Vec<_> = snapshot
                .user_action_requests
                .iter()
                .filter(|r| r.work_item_id == project_id && r.dedupe_key.as_deref() == Some(key))
                .collect();
            if let Some(open) = mine.iter().find(|r| r.is_open() && !r.deduped) {
                return Ok(open.id.clone());
            }
            // Derived from the key and the requests raised under it so far, so a
            // retry of the same call replays and a later one is new.
            match self.raise(project_id, key, mine.len(), text, kind) {
                Err(e) if e.code == mast_proto::WorkOutlineErrorCode::OperationConflict => continue,
                other => return other.map_err(|e| e.message),
            }
        }
        Err(format!("could not raise the request {key}: its operation ids kept conflicting"))
    }

    fn raise(
        &self,
        project_id: &str,
        key: &str,
        generation: usize,
        text: &str,
        kind: Option<UserActionKind>,
    ) -> Result<String, mast_proto::WorkOutlineError> {
        let actor = mast_proto::WorkOutlineActor {
            kind: mast_proto::WorkOutlineActorKind::System,
            device_id: self.workspace.device_id().to_owned(),
            chat_id: None,
            message_id: None,
        };
        let mutation = mast_proto::WorkOutlineMutation::CreateUserActionRequest(mast_proto::CreateUserActionRequestParams {
            options: vec![],
            links: vec![],
            facts: vec![],
            kind,
            priority: None,
            work_item_id: project_id.to_owned(),
            origin: mast_proto::UserActionRequestOrigin { kind: mast_proto::UserActionOriginKind::System, ..Default::default() },
            text: text.to_owned(),
            info: None,
            dedupe_key: Some(key.to_owned()),
            operation_id: derive_id(&format!("spec-loop:{key}:{generation}"), roles::REQUEST),
        });
        self.workspace.work_outline_mutate(&mutation, &actor, &[])?.user_action_request_id.ok_or_else(|| mast_proto::WorkOutlineError {
            code: mast_proto::WorkOutlineErrorCode::Invalid,
            message: "the request was not created".into(),
        })
    }
}

/// Whether a live chat uses `worktree` or a directory inside it.
fn used_within(in_use: &HashSet<String>, worktree: &str) -> bool {
    in_use.iter().any(|used| Path::new(used).starts_with(worktree))
}

/// `path` with symlinks resolved, or as given when it does not exist.
fn canonical(path: &str) -> String {
    std::fs::canonicalize(path).map(|p| p.display().to_string()).unwrap_or_else(|_| path.to_owned())
}

/// One git command, read-only unless the caller says otherwise, under the git gate.
fn git(dir: &Path, args: &[&str]) -> Result<std::process::Output, String> {
    let _permit = crate::git_gate::acquire_blocking("spec-loop");
    mast_harness::git_command()
        .current_dir(dir)
        .args(["-c", "core.fsmonitor=false"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .map_err(|e| format!("git {}: {e}", args.join(" ")))
}

fn git_ok(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = git(dir, args)?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        Err(format!("git {} in {}: {}", args.join(" "), dir.display(), String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// Whether `ancestor` is on `descendant`'s history. Any other git failure is an error.
fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> Result<bool, String> {
    let out = git(repo, &["merge-base", "--is-ancestor", ancestor, descendant])?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(format!(
            "git merge-base --is-ancestor {ancestor} {descendant} in {}: {}",
            repo.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        )),
    }
}

/// Whether `dir` is a linked worktree, not a repository's main checkout.
fn is_linked_worktree(dir: &Path) -> Result<bool, String> {
    let git_dir = git_ok(dir, &["rev-parse", "--absolute-git-dir"])?;
    let common = git_ok(dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    Ok(Path::new(&git_dir) != Path::new(&common))
}

/// Remove `dir` when it is a clean, landed linked worktree. `Ok(false)` when
/// it is gone already or is a repository's main checkout.
fn remove_worktree(dir: &Path) -> Result<bool, String> {
    if !dir.exists() || !is_linked_worktree(dir)? {
        return Ok(false);
    }
    let common = git_ok(dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    // Clean and landed, checked again now: `git worktree remove` without
    // --force also refuses a dirty one.
    let state = crate::archivable::inspect_worktree(dir, MAIN_REF)?;
    if state.dirty {
        return Err("it has uncommitted changes".into());
    }
    if state.unlanded_commits > 0 {
        return Err(format!("{} commit(s) are not on main", state.unlanded_commits));
    }
    git_ok(Path::new(&common), &["worktree", "remove", &dir.display().to_string()])?;
    Ok(true)
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(f).await.map_err(|e| format!("git did not finish: {e}"))?
}

/// The commit, among `candidates` (all on `main`), that holds every other one.
/// `None` when no single one does (two lines of work met only in a later merge).
fn containing_commit(repo: &Path, candidates: &[String]) -> Result<Option<String>, String> {
    // The candidates no other one reaches: exactly one when it holds them all.
    let mut args = vec!["merge-base", "--independent"];
    args.extend(candidates.iter().map(String::as_str));
    let heads = git_ok(repo, &args)?;
    let heads: Vec<&str> = heads.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    Ok(match heads.as_slice() {
        [one] => Some((*one).to_owned()),
        _ => None,
    })
}

/// Whether `rev` names a commit in `repo`.
fn commit_exists(repo: &Path, rev: &str) -> Result<bool, String> {
    Ok(git(repo, &["rev-parse", "--verify", "--quiet", &format!("{rev}^{{commit}}")])?.status.success())
}

/// A branch name without `refs/heads/`, as a person types it.
fn short_ref(full: &str) -> &str {
    full.strip_prefix("refs/heads/").unwrap_or(full)
}

/// A Lead lane whose integration branch exists and is not on `main` yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneOffMain {
    pub lead: String,
    pub integration_ref: String,
    /// Every commit of the branch is on `main` as a copy (`git cherry`): it
    /// was promoted by a rebase or cherry-pick, not a fast-forward, so it
    /// never reaches `main` by itself.
    pub copied: bool,
}

/// The Leads (of `(repo, integration ref, lead)`) whose integration branch
/// exists and is not on `main` yet. A lane whose branch is gone has nothing left
/// to merge (`S5` still checks its last landing).
pub fn lanes_off_main(lanes: &[(PathBuf, String, String)]) -> Result<Vec<LaneOffMain>, String> {
    let mut open = Vec::new();
    for (repo, integration_ref, lead) in lanes {
        if commit_exists(repo, integration_ref)? && !is_ancestor(repo, integration_ref, MAIN_REF)? {
            let cherry = git_ok(repo, &["cherry", MAIN_REF, integration_ref])?;
            let copied = !cherry.is_empty() && cherry.lines().all(|line| line.starts_with('-'));
            open.push(LaneOffMain { lead: lead.clone(), integration_ref: integration_ref.clone(), copied });
        }
    }
    Ok(open)
}

/// What `S5` found on `main`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Integration {
    /// The integrated commit.
    At(String),
    /// A Lead lane whose branch is gone and whose last landing is not on
    /// `main` (promoted without a fast-forward, then deleted, or never
    /// promoted). Only a person can say which commit on `main` holds it.
    LaneGone { integration_ref: String, last_landing: String },
}

/// The integrated commit: of `candidates` (the project's landings on `main`)
/// and each lane of `lanes` (`(integration ref, last landing on it)`), the one
/// that holds all the others. A lane counts by its branch tip, or by its last
/// landing once the branch is gone. Each must be on `main`.
pub fn integrated_on_main(repo: &Path, mut candidates: Vec<String>, lanes: &[(String, Option<String>)]) -> Result<Integration, String> {
    for (lane, last_landing) in lanes {
        if let Ok(tip) = git_ok(repo, &["rev-parse", "--verify", "--quiet", &format!("{lane}^{{commit}}")]) {
            candidates.push(tip);
        } else if let Some(sha) = last_landing {
            if !commit_exists(repo, sha)? || !is_ancestor(repo, sha, MAIN_REF)? {
                return Ok(Integration::LaneGone { integration_ref: lane.clone(), last_landing: sha.clone() });
            }
            candidates.push(sha.clone());
        }
    }
    candidates.sort();
    candidates.dedup();
    if candidates.is_empty() {
        return Err("nothing of the project has landed on main yet".into());
    }
    for c in &candidates {
        if !is_ancestor(repo, c, MAIN_REF)? {
            return Err(format!("{c} is not on main yet"));
        }
    }
    containing_commit(repo, &candidates)?
        .map(Integration::At)
        .ok_or_else(|| "no single commit on main holds every landing of the project yet; land or fast-forward the rest".to_owned())
}

/// One landing of the project and its merge-queue request, as the audit reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandingReview {
    pub item: String,
    pub landed_sha: String,
    /// The implementer's harness and model (the request's routing).
    pub implementer: Option<ReviewerCandidate>,
    /// The target commit the landing's merge sat on.
    pub base: Option<String>,
    pub verdict: Option<crate::merge_queue::ReviewVerdict>,
}

/// The most landings the `pr-review` evidence lists one by one.
const EVIDENCE_LANDINGS: usize = 50;

fn short_sha(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

/// The audit context of `reviews` (newest first). The evidence opens with one
/// `pr-review:` line, `CLEAR` only when there is a landing and every one was
/// approved; each landing's line starts with its item, so a summary can never
/// pass for a verdict line. A landing with no recorded routing counts as an
/// implementer of unknown family (`Mock`), so the audit fails closed.
pub fn audit_context_of(manager_chat_id: String, reviews: &[LandingReview], integrated_sha: &str) -> AuditContext {
    let unknown = || ReviewerCandidate { harness: mast_proto::HarnessId::Mock, model: None };
    let mut implementers: Vec<ReviewerCandidate> = Vec::new();
    for implementer in reviews.iter().map(|r| r.implementer.clone().unwrap_or_else(unknown)) {
        if !implementers.contains(&implementer) {
            implementers.push(implementer);
        }
    }
    let unapproved = reviews.iter().filter(|r| !r.verdict.as_ref().is_some_and(|v| v.approved)).count();
    // The verdict line holds the bare verdict ([`crate::spec_audit::pr_review_is_clear`]).
    let (verdict, why) = match (reviews.len(), unapproved) {
        (0, _) => ("NOT CLEAR", "The project has no merge-queue landings.".to_owned()),
        (n, 0) => ("CLEAR", format!("All {n} landing(s) were approved by the merge gate.")),
        (n, k) => ("NOT CLEAR", format!("{k} of {n} landing(s) lack an approving review.")),
    };
    let mut lines = vec![format!("pr-review: {verdict}"), why];
    for review in reviews.iter().take(EVIDENCE_LANDINGS) {
        let judged = match &review.verdict {
            Some(v) => format!(
                "{} by {} at {}: {}",
                if v.approved { "approved" } else { "not approved" },
                v.reviewer_chat_id,
                short_sha(&v.reviewed_sha),
                v.summary.lines().next().unwrap_or_default().trim()
            ),
            None => "no recorded review".to_owned(),
        };
        lines.push(format!("{} landed {}: {judged}", review.item, short_sha(&review.landed_sha)));
    }
    if reviews.len() > EVIDENCE_LANDINGS {
        lines.push(format!("{} older landing(s) not listed", reviews.len() - EVIDENCE_LANDINGS));
    }
    let diff_range = reviews
        .iter()
        .rev()
        .find_map(|r| r.base.as_deref())
        .map(|base| format!("{base}..{integrated_sha}"))
        .unwrap_or_default();
    AuditContext { manager_chat_id, implementers, pr_review_evidence: lines.join("\n"), diff_range }
}

#[async_trait]
impl ProjectPort for OutlineProject {
    async fn execution(&self, project_id: &str, _: &[String], _: &[String], _: ExecutionScale) -> Result<Executed, String> {
        let snapshot = self.work_outline.snapshot(&self.space_id);
        snapshot.item(project_id).ok_or("the project is not in the work outline")?;
        let live = Self::descendants(&snapshot, project_id);
        let open = live
            .iter()
            .filter_map(|id| snapshot.item(id))
            .filter(|item| item.status != mast_proto::WorkItemStatus::Completed)
            .count();
        Ok(match (live.len(), open) {
            (0, _) => Executed::Waiting("the project has no work items yet".into()),
            (_, 0) => Executed::Complete,
            (_, n) => Executed::Waiting(format!("{n} work item(s) are not completed")),
        })
    }

    /// Merged once every Lead lane's integration branch is on `main`. A lane
    /// disarmed (by the Manager, or after failed auto-lands) still counts:
    /// its branch may hold landed work.
    async fn merge_leads(&self, project_id: &str) -> Result<LeadMerge, String> {
        let Some(queue) = &self.merge_queue else { return Ok(LeadMerge::Merged) };
        let lanes: Vec<_> = queue
            .arm_records()
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|arm| arm.project_id == project_id)
            .collect();
        let lanes: Vec<(PathBuf, String, String)> =
            lanes.into_iter().map(|lane| (PathBuf::from(lane.repo), lane.integration_ref, lane.lead)).collect();
        let open = blocking(move || lanes_off_main(&lanes)).await?;
        if open.is_empty() {
            return Ok(LeadMerge::Merged);
        }
        // A copied lane never reaches `main` by waiting: tell the user how to
        // point its branch at the work on `main`.
        for lane in open.iter().filter(|lane| lane.copied) {
            let branch = short_ref(&lane.integration_ref);
            self.request(
                project_id,
                &format!("spec-loop-lane-copied:{project_id}:{}", lane.lead),
                &format!(
                    "Lead lane {lead} was promoted to main by a rebase or cherry-pick, not a fast-forward, so its branch \
                     {branch} is not on main and the spec loop cannot tell which commit on main holds it. Point the branch \
                     at the commit on main that holds the last of its work (`git branch -f {branch} <commit>`), then start \
                     the loop again.",
                    lead = lane.lead,
                ),
                None,
            )?;
        }
        let leads: Vec<&str> = open.iter().map(|lane| lane.lead.as_str()).collect();
        Ok(LeadMerge::Waiting(format!(
            "Lead integration branch(es) not on main yet: {}; fast-forward main to each, then start the loop again",
            leads.join(", ")
        )))
    }

    /// The commit on `main` that holds every merge-queue landing of the
    /// project's items on `main` and every Lead integration branch. Stable while
    /// nothing of the project lands, so an audit in progress keeps its key.
    async fn integrate(&self, project_id: &str) -> Result<Integrated, String> {
        let queue = self.merge_queue.as_ref().ok_or("this engine has no merge queue to read the project's landings from")?;
        let snapshot = self.work_outline.snapshot(&self.space_id);
        snapshot.item(project_id).ok_or("the project is not in the work outline")?;
        let mut by_repo: HashMap<String, Vec<String>> = HashMap::new();
        // The newest landing on each other ref, so a Lead lane whose branch was
        // deleted still counts by what landed on it.
        let mut last_on_ref: HashMap<String, (i64, String)> = HashMap::new();
        for item in Self::descendants(&snapshot, project_id) {
            for landing in queue.landings(&item).map_err(|e| e.to_string())? {
                if landing.target_ref == MAIN_REF {
                    by_repo.entry(landing.repo).or_default().push(landing.landed_sha);
                } else if last_on_ref.get(&landing.target_ref).is_none_or(|(at, _)| *at < landing.landed_at) {
                    last_on_ref.insert(landing.target_ref.clone(), (landing.landed_at, landing.landed_sha));
                }
            }
        }
        let lanes: Vec<_> = queue.arm_records().map_err(|e| e.to_string())?.into_iter().filter(|a| a.project_id == project_id).collect();
        if by_repo.len() > 1 {
            return Err(format!("the project landed on main in {} repositories; the loop audits one", by_repo.len()));
        }
        let (repo, candidates) = match by_repo.into_iter().next() {
            Some(found) => found,
            None => match lanes.first() {
                Some(lane) => (lane.repo.clone(), Vec::new()),
                None => return Err("nothing of the project has landed on main yet".into()),
            },
        };
        if lanes.iter().any(|lane| lane.repo != repo) {
            return Err("the project's Lead lanes are in another repository than its landings; the loop audits one".into());
        }
        let lanes: Vec<(String, Option<String>)> = lanes
            .into_iter()
            .map(|lane| {
                let last = last_on_ref.get(&lane.integration_ref).map(|(_, sha)| sha.clone());
                (lane.integration_ref, last)
            })
            .collect();
        match blocking(move || integrated_on_main(Path::new(&repo), candidates, &lanes)).await? {
            Integration::At(sha) => Ok(Integrated { sha, doc_targets: Vec::new() }),
            Integration::LaneGone { integration_ref, last_landing } => {
                let branch = short_ref(&integration_ref);
                let short = &last_landing[..last_landing.len().min(12)];
                self.request(
                    project_id,
                    &format!("spec-loop-lane-gone:{project_id}:{integration_ref}"),
                    &format!(
                        "Lead lane branch {branch} is gone, and its last landing {short} is not on main. If main holds that \
                         work (a squash or rebase promotion), recreate the branch at the commit on main that holds it \
                         (`git branch {branch} <commit>`); if the work was lost, land it again. Then start the loop again."
                    ),
                    None,
                )?;
                Err(format!("Lead lane branch {branch} is gone and its last landing {short} is not on main"))
            }
        }
    }

    async fn consolidate_docs(&self, _: &str, _: &Integrated) -> Result<(), String> {
        Ok(())
    }

    /// From the merge queue's landings of the project's items (on `main` and
    /// on Lead lanes): who implemented them and how the merge gate judged
    /// them. The Manager is the chat holding the project's Manager role.
    async fn audit_context(&self, project_id: &str, integrated: &Integrated) -> Result<AuditContext, String> {
        let manager_chat_id = self
            .workspace
            .standing_roles()
            .into_iter()
            .find(|role| role.role == mast_proto::StandingRoleKind::Manager && role.scope_item_id == project_id)
            .and_then(|role| role.current_chat_id)
            .unwrap_or_default();
        let Some(queue) = &self.merge_queue else {
            return Ok(AuditContext { manager_chat_id, ..Default::default() });
        };
        let snapshot = self.work_outline.snapshot(&self.space_id);
        let mut landings = Vec::new();
        for item in Self::descendants(&snapshot, project_id) {
            landings.extend(queue.landings(&item).map_err(|e| e.to_string())?);
        }
        landings.sort_by_key(|landing| std::cmp::Reverse(landing.landed_at));
        let reviews: Vec<LandingReview> = landings
            .into_iter()
            .map(|landing| {
                let request = queue.get(&landing.request_id).ok();
                LandingReview {
                    item: landing.work_item_id,
                    landed_sha: landing.landed_sha,
                    implementer: request
                        .as_ref()
                        .and_then(|r| r.routing.as_ref())
                        .map(|routing| ReviewerCandidate { harness: routing.harness, model: routing.model.clone() }),
                    base: request.as_ref().and_then(|r| r.expected_target.clone()),
                    verdict: request.and_then(|r| r.verdict),
                }
            })
            .collect();
        Ok(audit_context_of(manager_chat_id, &reviews, &integrated.sha))
    }

    /// The worktrees the project's open chats work in (bound, else `cwd`),
    /// measured against `main`.
    async fn worktrees(&self, project_id: &str) -> Result<Vec<WorktreeState>, String> {
        let (_, chats) = self.project_chats(project_id)?;
        let mut paths = HashSet::new();
        for chat in &chats {
            paths.extend(self.chat_worktrees(chat)?.into_iter().filter(|p| Path::new(p).exists()));
        }
        // A repository's main checkout (the Space checkout) is shared, never
        // the project's to close out, so its state does not hold `S7`.
        let paths: Vec<String> = blocking(move || {
            let mut linked = Vec::new();
            for path in paths {
                // Not a git checkout at all: nothing to close out either.
                if is_linked_worktree(Path::new(&path)).unwrap_or(false) {
                    linked.push(path);
                }
            }
            Ok(linked)
        })
        .await?;
        let mut out = Vec::new();
        for path in paths {
            out.push(inspect_worktree_async(PathBuf::from(path), MAIN_REF.to_owned()).await?);
        }
        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }

    /// Archive each finished chat below the project, then remove the linked
    /// worktrees only those chats used. A repeat archives nothing new.
    async fn closeout(&self, project_id: &str) -> Result<Closeout, String> {
        let (snapshot, chats) = self.project_chats(project_id)?;
        let sessions: HashMap<String, mast_proto::Session> =
            self.workspace.read_sessions().map_err(|e| e.to_string())?.into_iter().map(|s| (s.chat_id.clone(), s)).collect();
        let activity = self.activity.clone();
        let now = chrono::Utc::now();
        let mut closed = Closeout::default();
        // As the archive sweep: the chat's Associated item, and no open
        // request on that item (raised by any chat or by the system).
        let item = |snapshot: &WorkOutlineSnapshot, id: &str| {
            snapshot
                .assignments
                .iter()
                .find(|a| a.chat_id == id && a.state == mast_proto::work_outline::WorkItemChatAssignmentState::Associated)
                .and_then(|a| a.work_item_id.clone())
        };
        let item_has_open_request = |snapshot: &WorkOutlineSnapshot, item: &str| {
            snapshot.user_action_requests.iter().any(|r| r.work_item_id == item && r.is_open())
        };
        for chat in &chats {
            match item(&snapshot, &chat.id) {
                None => {
                    closed.kept_chats.push((chat.id.clone(), "no longer assigned to an item".into()));
                    continue;
                }
                Some(id) if item_has_open_request(&snapshot, &id) => {
                    closed.kept_chats.push((chat.id.clone(), "its item has an open request".into()));
                    continue;
                }
                Some(_) => {}
            }
            // As the archive sweep: hold the dispatch lock, read the live
            // session and the turn queue, so no turn starts or waits mid-archive.
            let Some(_dispatch) = activity.lock_dispatch(&chat.id) else {
                closed.kept_chats.push((chat.id.clone(), "a turn is being dispatched".into()));
                continue;
            };
            let indicator =
                activity.live_indicator(&chat.id).unwrap_or_else(|| mast_proto::chat_indicator(chat, sessions.get(&chat.id)));
            let queued = activity.queued(&chat.id);
            let verdict = reconcile(&ArchivableInput {
                chat,
                indicator,
                queued,
                item: item(&snapshot, &chat.id).as_deref().and_then(|id| snapshot.item(id)),
                requests: requests_of(&snapshot, &chat.id),
                pr_states: Vec::new(),
                now,
            });
            if !verdict.archivable {
                closed.kept_chats.push((chat.id.clone(), verdict.reason));
                continue;
            }
            // Judged again under the archive lock against the current state.
            let archived = self
                .workspace
                .archive_chat_if(&chat.id, &self.space_id, |current, current_snapshot| {
                    let id = item(current_snapshot, &current.id);
                    id.as_deref().is_some_and(|id| !item_has_open_request(current_snapshot, id))
                        && reconcile(&ArchivableInput {
                        chat: current,
                        indicator,
                        queued,
                        item: id.as_deref().and_then(|id| current_snapshot.item(id)),
                        requests: requests_of(current_snapshot, &current.id),
                        pr_states: Vec::new(),
                        now,
                    })
                    .archivable
                })
                .map_err(|e| e.to_string())?;
            if archived {
                activity.archived(&chat.id);
                closed.archived_chats.push(chat.id.clone());
            } else {
                closed.kept_chats.push((chat.id.clone(), "changed while closing out".into()));
            }
        }
        // A worktree any live chat still uses (in any project, the Manager,
        // or no item at all), by `cwd` or binding, stays.
        let in_use = self.paths_in_use()?;
        let archived: HashSet<&str> = closed.archived_chats.iter().map(String::as_str).collect();
        let mut prune = Vec::new();
        for chat in chats.iter().filter(|c| archived.contains(c.id.as_str())) {
            prune.extend(self.chat_worktrees(chat)?.into_iter().filter(|p| !used_within(&in_use, p)));
        }
        prune.sort();
        prune.dedup();
        // A worktree that cannot be removed is reported, never an error: the
        // chats are archived already.
        let (pruned, kept) = blocking(move || {
            let (mut pruned, mut kept) = (Vec::new(), Vec::new());
            for path in prune {
                match remove_worktree(Path::new(&path)) {
                    Ok(true) => pruned.push(path),
                    Ok(false) => {}
                    Err(why) => kept.push((path, why)),
                }
            }
            Ok((pruned, kept))
        })
        .await?;
        closed.pruned_worktrees = pruned;
        closed.kept_worktrees = kept;
        Ok(closed)
    }

    async fn raise_required_action(&self, project_id: &str, key: &str, text: &str) -> Result<String, String> {
        self.request(project_id, key, text, None)
    }

    async fn raise_ready_to_merge(&self, project_id: &str, key: &str, summary: &str) -> Result<String, String> {
        self.request(project_id, key, summary, Some(UserActionKind::Handoff))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mast_proto::{WorkItemStatus, WorkOutlineActor, WorkOutlineActorKind, WorkOutlineMutation};

    #[allow(clippy::disallowed_methods)] // test fixture repository
    fn run(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn commit(dir: &Path, name: &str) -> String {
        std::fs::write(dir.join(name), name).unwrap();
        run(dir, &["add", name]);
        run(dir, &["commit", "-qm", name]);
        run(dir, &["rev-parse", "HEAD"])
    }

    fn repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        run(&repo, &["init", "-q", "-b", "main"]);
        commit(&repo, "base");
        (dir, repo)
    }

    #[test]
    fn a_lead_lane_is_merged_once_its_integration_branch_is_on_main() {
        let (_dir, repo) = repo();
        run(&repo, &["branch", "mast/int/p/lead"]);
        run(&repo, &["checkout", "-q", "mast/int/p/lead"]);
        commit(&repo, "lead-work");
        run(&repo, &["checkout", "-q", "main"]);
        let lanes = vec![
            (repo.clone(), "refs/heads/mast/int/p/lead".to_owned(), "lead".to_owned()),
            (repo.clone(), "refs/heads/mast/int/p/gone".to_owned(), "gone".to_owned()),
        ];
        let off = lanes_off_main(&lanes).unwrap();
        assert_eq!(off.len(), 1);
        assert_eq!((off[0].lead.as_str(), off[0].copied), ("lead", false));
        run(&repo, &["merge", "-q", "--ff-only", "mast/int/p/lead"]);
        assert!(lanes_off_main(&lanes).unwrap().is_empty());
    }

    #[test]
    fn a_lane_promoted_by_cherry_pick_is_seen_as_copied() {
        let (_dir, repo) = repo();
        run(&repo, &["checkout", "-q", "-b", "mast/int/p/lead"]);
        let work = commit(&repo, "lead-work");
        run(&repo, &["checkout", "-q", "main"]);
        commit(&repo, "other");
        let lanes = vec![(repo.clone(), "refs/heads/mast/int/p/lead".to_owned(), "lead".to_owned())];
        assert!(!lanes_off_main(&lanes).unwrap()[0].copied, "not on main in any form yet");
        run(&repo, &["cherry-pick", &work]);
        assert!(lanes_off_main(&lanes).unwrap()[0].copied);
    }

    #[test]
    fn the_integrated_commit_holds_every_landing_and_lead_tip() {
        let (_dir, repo) = repo();
        let first = commit(&repo, "first");
        let second = commit(&repo, "second");
        let at = |sha: &str| Integration::At(sha.to_owned());
        assert_eq!(integrated_on_main(&repo, vec![second.clone(), first.clone()], &[]).unwrap(), at(&second));
        // A Lead tip promoted to main after the landings is the integrated commit.
        run(&repo, &["branch", "mast/int/p/lead"]);
        run(&repo, &["checkout", "-q", "mast/int/p/lead"]);
        let tip = commit(&repo, "lead");
        run(&repo, &["checkout", "-q", "main"]);
        let lane = [("refs/heads/mast/int/p/lead".to_owned(), None)];
        assert!(integrated_on_main(&repo, vec![first.clone()], &lane).unwrap_err().contains("not on main yet"));
        run(&repo, &["merge", "-q", "--ff-only", "mast/int/p/lead"]);
        assert_eq!(integrated_on_main(&repo, vec![first.clone(), second], &lane).unwrap(), at(&tip));
        // Main moving on with other work does not move the integrated commit.
        commit(&repo, "someone-else");
        assert_eq!(integrated_on_main(&repo, vec![first.clone()], &lane).unwrap(), at(&tip));
        assert!(integrated_on_main(&repo, vec![], &[]).is_err());
        // Once the branch is deleted, the lane counts by its last landing.
        run(&repo, &["branch", "-D", "mast/int/p/lead"]);
        let gone = [("refs/heads/mast/int/p/lead".to_owned(), Some(tip.clone()))];
        assert_eq!(integrated_on_main(&repo, vec![first], &gone).unwrap(), at(&tip));
    }

    #[test]
    fn a_deleted_lane_whose_last_landing_is_off_main_needs_the_user() {
        let (_dir, repo) = repo();
        let first = commit(&repo, "first");
        run(&repo, &["checkout", "-q", "-b", "mast/int/p/lead"]);
        let landed = commit(&repo, "lead");
        run(&repo, &["checkout", "-q", "main"]);
        // Main moved on, so the copy gets a new id; then the branch is deleted.
        commit(&repo, "moved");
        run(&repo, &["cherry-pick", &landed]);
        run(&repo, &["branch", "-D", "mast/int/p/lead"]);
        let lanes = [("refs/heads/mast/int/p/lead".to_owned(), Some(landed.clone()))];
        let want = Integration::LaneGone { integration_ref: "refs/heads/mast/int/p/lead".into(), last_landing: landed };
        assert_eq!(integrated_on_main(&repo, vec![first.clone()], &lanes).unwrap(), want);
        // A landing git no longer has is the same case.
        let missing = [("refs/heads/mast/int/p/lead".to_owned(), Some("0".repeat(40)))];
        assert!(matches!(integrated_on_main(&repo, vec![first.clone()], &missing).unwrap(), Integration::LaneGone { .. }));
        // The fix the request names: recreate the branch at the commit on main.
        let head = run(&repo, &["rev-parse", "HEAD"]);
        run(&repo, &["branch", "mast/int/p/lead", &head]);
        assert_eq!(integrated_on_main(&repo, vec![first], &lanes).unwrap(), Integration::At(head));
    }

    #[test]
    fn two_lines_of_work_that_met_only_in_a_merge_have_no_integrated_commit() {
        let (_dir, repo) = repo();
        run(&repo, &["checkout", "-q", "-b", "a"]);
        let a = commit(&repo, "a");
        run(&repo, &["checkout", "-q", "main"]);
        let b = commit(&repo, "b");
        run(&repo, &["merge", "-q", "--no-edit", "a"]);
        assert!(integrated_on_main(&repo, vec![a, b], &[]).unwrap_err().contains("no single commit"));
    }

    fn host(dir: &Path) -> WorkspaceHost {
        let store = Arc::new(mast_sync::DocsStore::open(dir).unwrap());
        let workspace = WorkspaceHost::open(store, crate::workspace_host::WorkspaceHostConfig {
            device_id: "device".into(),
            device_name: "test".into(),
            platform: "test".into(),
            org_id: "org".into(),
            user_id: "user".into(),
            edge: None,
        })
        .unwrap();
        workspace.create_space("space", "device", "/tmp/project", None, false).unwrap();
        workspace
    }

    fn mutate(workspace: &WorkspaceHost, m: WorkOutlineMutation) -> mast_proto::WorkOutlineMutateReply {
        let actor = WorkOutlineActor { kind: WorkOutlineActorKind::System, device_id: "device".into(), chat_id: None, message_id: None };
        workspace.work_outline_mutate(&m, &actor, &[]).unwrap()
    }

    fn item(workspace: &WorkspaceHost, name: &str, parent: Option<&str>, status: WorkItemStatus) -> String {
        mutate(
            workspace,
            WorkOutlineMutation::CreateWorkItem(mast_proto::CreateWorkItemParams {
                space_id: "space".into(),
                parent_work_item_id: parent.map(str::to_owned),
                placement: Default::default(),
                title: name.into(),
                description: None,
                status: Some(status),
                operation_id: format!("item-{name}"),
            }),
        )
        .work_item_id
        .unwrap()
    }

    fn chat(workspace: &WorkspaceHost, name: &str, item: &str, cwd: Option<&Path>) {
        workspace.create_chat(name, Some("space"), Some("device"), None, cwd.map(|p| p.display().to_string())).unwrap();
        mutate(
            workspace,
            WorkOutlineMutation::AssignChatToWorkItem(mast_proto::AssignChatToWorkItemParams {
                chat_id: name.into(),
                work_item_id: item.into(),
                operation_id: format!("assign-{name}"),
            }),
        );
    }

    fn port(workspace: &WorkspaceHost) -> OutlineProject {
        OutlineProject {
            workspace: workspace.clone(),
            work_outline: Arc::new(WorkOutlineService::new(workspace.clone())),
            space_id: "space".into(),
            merge_queue: None,
            activity: Arc::new(NoActivity),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn requests_are_raised_once_per_key_on_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = host(dir.path());
        let project = item(&workspace, "project", None, WorkItemStatus::Active);
        let port = port(&workspace);
        let first = port.raise_required_action(&project, "k1", "Sign in an auditor").await.unwrap();
        assert_eq!(port.raise_required_action(&project, "k1", "Sign in an auditor").await.unwrap(), first);
        let handoff = port.raise_ready_to_merge(&project, "k2", "CLEAR").await.unwrap();
        assert_ne!(handoff, first);
        let snapshot = port.work_outline.snapshot("space");
        let open: Vec<_> = snapshot.user_action_requests.iter().filter(|r| r.work_item_id == project && !r.deduped).collect();
        assert_eq!(open.len(), 2);
        let ready = open.iter().find(|r| r.id == handoff).unwrap();
        assert_eq!(ready.effective_kind(), UserActionKind::Handoff);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_raised_again_with_new_text_returns_the_open_request_and_a_fresh_one_after_it_is_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = host(dir.path());
        let project = item(&workspace, "project", None, WorkItemStatus::Active);
        let port = port(&workspace);
        let first = port.raise_required_action(&project, "k", "worktree a is dirty").await.unwrap();
        // The text changed (a rerun's counts, a new error): still the open request.
        assert_eq!(port.raise_ready_to_merge(&project, "k", "worktree b is dirty").await.unwrap(), first);
        let user = WorkOutlineActor { kind: WorkOutlineActorKind::User, device_id: "device".into(), chat_id: None, message_id: None };
        workspace
            .work_outline_mutate(
                &WorkOutlineMutation::ResolveUserActionRequest(mast_proto::ResolveUserActionRequestParams {
                    outcome: None,
                    values: None,
                    via: None,
                    user_action_request_id: first.clone(),
                    note: None,
                    answer: None,
                    operation_id: "resolve-1".into(),
                }),
                &user,
                &[],
            )
            .unwrap();
        // Once resolved, the same key raises a fresh request, and a repeat returns that one.
        let second = port.raise_required_action(&project, "k", "worktree b is dirty").await.unwrap();
        assert_ne!(second, first);
        assert_eq!(port.raise_required_action(&project, "k", "worktree c is dirty").await.unwrap(), second);
        let snapshot = port.work_outline.snapshot("space");
        let open: Vec<_> = snapshot.user_action_requests.iter().filter(|r| r.work_item_id == project && r.is_open()).collect();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].text, "worktree b is dirty");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn closeout_archives_finished_chats_and_removes_only_their_clean_worktrees() {
        let dir = tempfile::tempdir().unwrap();
        let (_repo_dir, repo) = repo();
        let workspace = host(dir.path());
        let project = item(&workspace, "project", None, WorkItemStatus::Active);
        let done = item(&workspace, "done", Some(&project), WorkItemStatus::Completed);
        let shared = item(&workspace, "shared", Some(&project), WorkItemStatus::Completed);
        let open = item(&workspace, "open", Some(&project), WorkItemStatus::Active);
        let worktree = |name: &str| {
            let path = repo.parent().unwrap().join(name);
            run(&repo, &["worktree", "add", "-q", "-b", name, path.to_str().unwrap()]);
            path
        };
        let (done_wt, shared_wt) = (worktree("done-wt"), worktree("shared-wt"));
        chat(&workspace, "manager", &project, Some(&repo));
        chat(&workspace, "done-chat", &done, Some(&done_wt));
        chat(&workspace, "shared-chat", &shared, Some(&shared_wt));
        chat(&workspace, "open-chat", &open, Some(&shared_wt));
        let port = port(&workspace);
        let mut seen = port.worktrees(&project).await.unwrap();
        seen.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(seen.iter().all(|w| !w.dirty && w.unlanded_commits == 0));
        let closed = port.closeout(&project).await.unwrap();
        let mut archived = closed.archived_chats.clone();
        archived.sort();
        assert_eq!(archived, ["done-chat", "shared-chat"]);
        assert_eq!(closed.kept_chats.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["open-chat"]);
        // The done worktree is removed; the one the open chat still uses stays.
        assert_eq!(closed.pruned_worktrees, [canonical(&done_wt.display().to_string())]);
        assert!(!done_wt.exists() && shared_wt.exists());
        assert!(!workspace.chat("manager").unwrap().unwrap().archived, "the project's own chat is never closed out");
        // A repeat archives nothing new.
        let again = port.closeout(&project).await.unwrap();
        assert!(again.archived_chats.is_empty() && again.pruned_worktrees.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_dirty_worktree_is_reported_and_never_removed() {
        let dir = tempfile::tempdir().unwrap();
        let (_repo_dir, repo) = repo();
        let workspace = host(dir.path());
        let project = item(&workspace, "project", None, WorkItemStatus::Active);
        let done = item(&workspace, "done", Some(&project), WorkItemStatus::Completed);
        let path = repo.parent().unwrap().join("dirty-wt");
        run(&repo, &["worktree", "add", "-q", "-b", "dirty", path.to_str().unwrap()]);
        std::fs::write(path.join("scratch"), "x").unwrap();
        chat(&workspace, "worker", &done, Some(&path));
        let port = port(&workspace);
        let seen = port.worktrees(&project).await.unwrap();
        assert!(seen[0].dirty);
        assert!(crate::archivable::closeout_guard(&seen).is_err());
        // Even called directly, closeout keeps the files.
        let closed = port.closeout(&project).await.unwrap();
        assert!(closed.pruned_worktrees.is_empty() && path.join("scratch").exists());
        assert_eq!(closed.kept_worktrees.len(), 1, "{closed:?}");
        assert!(closed.kept_worktrees[0].1.contains("uncommitted"));
    }

    /// A fake turn state: chats with a queued turn, and chats mid-dispatch.
    #[derive(Default)]
    struct Busy {
        queued: HashSet<String>,
        dispatching: HashSet<String>,
        archived: std::sync::Mutex<Vec<String>>,
    }

    impl ChatActivity for Busy {
        fn lock_dispatch(&self, chat_id: &str) -> Option<Box<dyn Send>> {
            (!self.dispatching.contains(chat_id)).then(|| Box::new(()) as Box<dyn Send>)
        }
        fn live_indicator(&self, _: &str) -> Option<mast_proto::ChatIndicator> {
            None
        }
        fn queued(&self, chat_id: &str) -> bool {
            self.queued.contains(chat_id)
        }
        fn archived(&self, chat_id: &str) {
            self.archived.lock().unwrap().push(chat_id.to_owned());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn closeout_never_archives_a_chat_with_a_queued_or_dispatching_turn_nor_removes_its_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let (_repo_dir, repo) = repo();
        let workspace = host(dir.path());
        let project = item(&workspace, "project", None, WorkItemStatus::Active);
        let done = item(&workspace, "done", Some(&project), WorkItemStatus::Completed);
        let worktree = |name: &str| {
            let path = repo.parent().unwrap().join(name);
            run(&repo, &["worktree", "add", "-q", "-b", name, path.to_str().unwrap()]);
            path
        };
        let (queued_wt, dispatch_wt, idle_wt) = (worktree("queued-wt"), worktree("dispatch-wt"), worktree("idle-wt"));
        chat(&workspace, "queued", &done, Some(&queued_wt));
        chat(&workspace, "dispatching", &done, Some(&dispatch_wt));
        chat(&workspace, "idle", &done, Some(&idle_wt));
        let busy = Arc::new(Busy {
            queued: HashSet::from(["queued".to_owned()]),
            dispatching: HashSet::from(["dispatching".to_owned()]),
            ..Default::default()
        });
        let port = OutlineProject { activity: busy.clone(), ..port(&workspace) };
        let closed = port.closeout(&project).await.unwrap();
        assert_eq!(closed.archived_chats, ["idle"]);
        let mut kept: Vec<&str> = closed.kept_chats.iter().map(|(id, _)| id.as_str()).collect();
        kept.sort();
        assert_eq!(kept, ["dispatching", "queued"]);
        assert_eq!(*busy.archived.lock().unwrap(), ["idle"], "builds are cancelled for the archived chat only");
        assert_eq!(closed.pruned_worktrees, [canonical(&idle_wt.display().to_string())]);
        assert!(queued_wt.exists() && dispatch_wt.exists());
        for id in ["queued", "dispatching"] {
            assert!(!workspace.chat(id).unwrap().unwrap().archived);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_live_chat_in_a_subdirectory_keeps_the_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let (_repo_dir, repo) = repo();
        let workspace = host(dir.path());
        let project = item(&workspace, "project", None, WorkItemStatus::Active);
        let done = item(&workspace, "done", Some(&project), WorkItemStatus::Completed);
        let path = repo.parent().unwrap().join("nested-wt");
        run(&repo, &["worktree", "add", "-q", "-b", "nested", path.to_str().unwrap()]);
        let sub = path.join("crates");
        std::fs::create_dir(&sub).unwrap();
        chat(&workspace, "worker", &done, Some(&path));
        workspace.create_chat("elsewhere", Some("space"), Some("device"), None, Some(sub.display().to_string())).unwrap();
        let closed = port(&workspace).closeout(&project).await.unwrap();
        assert_eq!(closed.archived_chats, ["worker"]);
        assert!(closed.pruned_worktrees.is_empty() && path.exists(), "{closed:?}");
    }

    fn bind(workspace: &WorkspaceHost, chat: &str, path: &Path) {
        let path = canonical(&path.display().to_string());
        workspace
            .update_chat_diff_targets(chat, |row| {
                row.targets.push(mast_proto::StoredChatDiffTarget {
                    path,
                    source: mast_proto::ChatDiffTargetSource::Agent,
                    repo_id: "repo:test".into(),
                    worktree_id: "wt:test".into(),
                    bound_at: 1,
                })
            })
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn closeout_reads_bound_worktrees_and_keeps_any_a_live_chat_uses() {
        let dir = tempfile::tempdir().unwrap();
        let (_repo_dir, repo) = repo();
        let workspace = host(dir.path());
        let project = item(&workspace, "project", None, WorkItemStatus::Active);
        let a = item(&workspace, "a", Some(&project), WorkItemStatus::Completed);
        let b = item(&workspace, "b", Some(&project), WorkItemStatus::Completed);
        let c = item(&workspace, "c", Some(&project), WorkItemStatus::Completed);
        let worktree = |name: &str| {
            let path = repo.parent().unwrap().join(name);
            run(&repo, &["worktree", "add", "-q", "-b", name, path.to_str().unwrap()]);
            path
        };
        let (bound_wt, manager_wt, loose_wt) = (worktree("bound-wt"), worktree("manager-wt"), worktree("loose-wt"));
        // Workers start in the Space checkout and bind their worktree.
        chat(&workspace, "bound-chat", &a, Some(&repo));
        bind(&workspace, "bound-chat", &bound_wt);
        chat(&workspace, "manager-shared", &b, Some(&repo));
        bind(&workspace, "manager-shared", &manager_wt);
        chat(&workspace, "loose-shared", &c, Some(&loose_wt));
        // The project's Manager works in one; an unassigned chat binds another.
        chat(&workspace, "manager", &project, Some(&manager_wt));
        workspace.create_chat("unassigned", Some("space"), Some("device"), None, Some(repo.display().to_string())).unwrap();
        bind(&workspace, "unassigned", &loose_wt);
        let port = port(&workspace);
        let seen: Vec<String> = port.worktrees(&project).await.unwrap().into_iter().map(|w| w.path).collect();
        let mut want: Vec<String> = [&bound_wt, &manager_wt, &loose_wt].iter().map(|p| canonical(&p.display().to_string())).collect();
        want.sort();
        let mut got: Vec<String> = seen.iter().map(|p| canonical(p)).collect();
        got.sort();
        assert_eq!(got, want, "the bound worktree, not the Space checkout");
        let closed = port.closeout(&project).await.unwrap();
        assert_eq!(closed.archived_chats.len(), 3, "{closed:?}");
        assert_eq!(closed.pruned_worktrees, [canonical(&bound_wt.display().to_string())]);
        assert!(closed.kept_worktrees.is_empty(), "{closed:?}");
        assert!(!bound_wt.exists() && manager_wt.exists() && loose_wt.exists() && repo.exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_disarmed_lead_lane_with_work_off_main_still_blocks_s4() {
        let dir = tempfile::tempdir().unwrap();
        let (_repo_dir, repo) = repo();
        let workspace = host(dir.path());
        let project = item(&workspace, "project", None, WorkItemStatus::Active);
        let lane = format!("mast/int/{project}/lead");
        run(&repo, &["branch", &lane]);
        run(&repo, &["checkout", "-q", &lane]);
        commit(&repo, "lead-work");
        run(&repo, &["checkout", "-q", "main"]);
        let host_profile = crate::build_jobs::HostProfile::local(dir.path().to_path_buf());
        let builds = crate::build_jobs::BuildJobs::builder(crate::build_jobs::BuildJobsConfig::new(dir.path().join("builds"), vec![host_profile]))
            .open()
            .unwrap();
        let queue = MergeQueue::open(&dir.path().join("queue"), builds).unwrap();
        queue
            .arm(crate::merge_queue::autoland::ArmRequest {
                project_id: project.clone(),
                lead: "lead".into(),
                repo: repo.clone(),
                build: crate::merge_queue::BuildSpec { argv: vec!["true".into()], timeout_secs: None, awaiting_approval: false },
                armer_chat_id: "manager".into(),
                accept_same_family_reviewer: false,
                expected_generation: 0,
            })
            .unwrap();
        // Disarmed (as after three failed auto-lands) with its landed work still off main.
        queue.disarm(&project, "lead", "three failed auto-lands").unwrap();
        assert!(queue.arm_records().unwrap().iter().all(|arm| !arm.armed));
        let port = OutlineProject { merge_queue: Some(queue), ..port(&workspace) };
        assert!(matches!(port.merge_leads(&project).await.unwrap(), LeadMerge::Waiting(why) if why.contains("lead")));
        run(&repo, &["merge", "-q", "--ff-only", &lane]);
        assert_eq!(port.merge_leads(&project).await.unwrap(), LeadMerge::Merged);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_dirty_space_checkout_does_not_hold_closeout() {
        let dir = tempfile::tempdir().unwrap();
        let (_repo_dir, repo) = repo();
        let workspace = host(dir.path());
        let project = item(&workspace, "project", None, WorkItemStatus::Active);
        let task = item(&workspace, "task", Some(&project), WorkItemStatus::Completed);
        std::fs::write(repo.join("scratch"), "x").unwrap();
        // An unbound worker whose cwd is the (dirty) main checkout.
        chat(&workspace, "worker", &task, Some(&repo));
        let port = port(&workspace);
        let seen = port.worktrees(&project).await.unwrap();
        assert!(seen.is_empty(), "{seen:?}");
        assert!(crate::archivable::closeout_guard(&seen).is_ok());
        let closed = port.closeout(&project).await.unwrap();
        assert!(closed.pruned_worktrees.is_empty() && repo.join("scratch").exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn with_no_merge_queue_leads_count_as_merged_and_there_is_no_integrated_commit() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = host(dir.path());
        let project = item(&workspace, "project", None, WorkItemStatus::Active);
        let port = port(&workspace);
        assert_eq!(port.merge_leads(&project).await.unwrap(), LeadMerge::Merged);
        assert!(port.integrate(&project).await.unwrap_err().contains("no merge queue"));
        assert_eq!(
            port.execution(&project, &[], &[], ExecutionScale::default()).await.unwrap(),
            Executed::Waiting("the project has no work items yet".into())
        );
        item(&workspace, "task", Some(&project), WorkItemStatus::Completed);
        assert_eq!(port.execution(&project, &[], &[], ExecutionScale::default()).await.unwrap(), Executed::Complete);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn closeout_keeps_a_chat_whose_item_has_an_open_request() {
        let dir = tempfile::tempdir().unwrap();
        let (_repo_dir, repo) = repo();
        let workspace = host(dir.path());
        let project = item(&workspace, "project", None, WorkItemStatus::Active);
        let done = item(&workspace, "done", Some(&project), WorkItemStatus::Completed);
        let path = repo.parent().unwrap().join("asked-wt");
        run(&repo, &["worktree", "add", "-q", "-b", "asked", path.to_str().unwrap()]);
        chat(&workspace, "worker", &done, Some(&path));
        let port = port(&workspace);
        // A request on the item, raised by the system (not by the chat itself).
        port.raise_required_action(&done, "question", "Which export format?").await.unwrap();
        let closed = port.closeout(&project).await.unwrap();
        assert!(closed.archived_chats.is_empty(), "{closed:?}");
        assert_eq!(closed.kept_chats, [("worker".to_owned(), "its item has an open request".to_owned())]);
        assert!(path.exists() && closed.pruned_worktrees.is_empty());
        assert!(!workspace.chat("worker").unwrap().unwrap().archived);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_lane_promoted_by_cherry_pick_raises_one_request_with_the_fix() {
        let dir = tempfile::tempdir().unwrap();
        let (_repo_dir, repo) = repo();
        let workspace = host(dir.path());
        let project = item(&workspace, "project", None, WorkItemStatus::Active);
        let lane = format!("mast/int/{project}/lead");
        run(&repo, &["checkout", "-q", "-b", &lane]);
        let work = commit(&repo, "lead-work");
        run(&repo, &["checkout", "-q", "main"]);
        commit(&repo, "other");
        run(&repo, &["cherry-pick", &work]);
        let host_profile = crate::build_jobs::HostProfile::local(dir.path().to_path_buf());
        let builds = crate::build_jobs::BuildJobs::builder(crate::build_jobs::BuildJobsConfig::new(dir.path().join("builds"), vec![host_profile]))
            .open()
            .unwrap();
        let queue = MergeQueue::open(&dir.path().join("queue"), builds).unwrap();
        queue
            .arm(crate::merge_queue::autoland::ArmRequest {
                project_id: project.clone(),
                lead: "lead".into(),
                repo: repo.clone(),
                build: crate::merge_queue::BuildSpec { argv: vec!["true".into()], timeout_secs: None, awaiting_approval: false },
                armer_chat_id: "manager".into(),
                accept_same_family_reviewer: false,
                expected_generation: 0,
            })
            .unwrap();
        let port = OutlineProject { merge_queue: Some(queue), ..port(&workspace) };
        for _ in 0..2 {
            assert!(matches!(port.merge_leads(&project).await.unwrap(), LeadMerge::Waiting(_)));
        }
        let snapshot = port.work_outline.snapshot("space");
        let key = format!("spec-loop-lane-copied:{project}:lead");
        let open: Vec<_> =
            snapshot.user_action_requests.iter().filter(|r| r.dedupe_key.as_deref() == Some(key.as_str()) && r.is_open()).collect();
        assert_eq!(open.len(), 1, "one request, not one per run");
        assert!(open[0].text.contains(&format!("git branch -f {lane} <commit>")), "{}", open[0].text);
        // The fix: point the branch at main, which holds the copy.
        run(&repo, &["branch", "-f", &lane, "main"]);
        assert_eq!(port.merge_leads(&project).await.unwrap(), LeadMerge::Merged);
    }

    fn landing(item: &str, sha: &str, implementer: Option<(mast_proto::HarnessId, &str)>, approved: Option<bool>) -> LandingReview {
        LandingReview {
            item: item.into(),
            landed_sha: sha.into(),
            implementer: implementer.map(|(harness, model)| ReviewerCandidate { harness, model: Some(model.into()) }),
            base: Some(format!("base-of-{item}")),
            verdict: approved.map(|approved| crate::merge_queue::ReviewVerdict {
                approved,
                reviewed_sha: sha.into(),
                reviewer_chat_id: "reviewer".into(),
                summary: "VERDICT: CLEAR\nmore".into(),
            }),
        }
    }

    #[test]
    fn a_landing_without_routing_makes_the_audit_fail_closed() {
        use mast_proto::HarnessId::{Antigravity, ClaudeCode, Codex, Mock};
        let reviews = [
            landing("routed", "b".repeat(40).as_str(), Some((Codex, "gpt-6.1-terra")), Some(true)),
            landing("unrouted", "a".repeat(40).as_str(), None, Some(true)),
        ];
        let context = audit_context_of("manager".into(), &reviews, "head");
        assert!(context.implementers.contains(&ReviewerCandidate { harness: Mock, model: None }), "{:?}", context.implementers);
        let integrated = crate::spec_orchestrator::Integrated { sha: "head".into(), doc_targets: Vec::new() };
        let signed_in = vec![
            ReviewerCandidate { harness: ClaudeCode, model: Some("claude-opus-5-5".into()) },
            ReviewerCandidate { harness: Antigravity, model: Some("gemini-4-neon".into()) },
        ];
        let req = crate::spec_world::audit_request("p", "spec", &["REQ-1".into()], &integrated, context, signed_in);
        assert_eq!(req.implementer_harness, Mock, "the unknown implementer is the one checked");
        let choice = crate::review_dispatch::select_reviewer(req.implementer_harness, req.implementer_model.as_deref(), &req.candidates);
        assert!(choice.is_none_or(|c| c.fallback_reason.is_some()), "{req:?}");
    }

    #[test]
    fn the_audit_context_is_clear_only_when_every_landing_was_approved() {
        use mast_proto::HarnessId::{ClaudeCode, Codex};
        let reviews = [
            landing("newest", "b".repeat(40).as_str(), Some((Codex, "gpt-6.1-terra")), Some(true)),
            landing("older", "a".repeat(40).as_str(), Some((ClaudeCode, "claude-sonnet-5-5")), Some(true)),
            landing("oldest", "c".repeat(40).as_str(), Some((Codex, "gpt-6.1-terra")), Some(true)),
        ];
        let context = audit_context_of("manager".into(), &reviews, "head");
        assert_eq!(context.manager_chat_id, "manager");
        assert_eq!(context.implementers.len(), 2, "newest first, each once: {:?}", context.implementers);
        assert_eq!(context.implementers[0].harness, Codex);
        assert_eq!(context.diff_range, "base-of-oldest..head");
        assert!(crate::spec_audit::pr_review_is_clear(&context.pr_review_evidence), "{}", context.pr_review_evidence);
        // A summary's own `VERDICT:` line never reaches the evidence as a verdict.
        assert!(context.pr_review_evidence.lines().skip(2).all(|l| l.starts_with("newest") || l.starts_with("older") || l.starts_with("oldest")));
        // One landing without an approving review makes it not clear.
        for missing in [Some(false), None] {
            let mut reviews = reviews.clone();
            reviews[1] = landing("older", "a", None, missing);
            let context = audit_context_of("manager".into(), &reviews, "head");
            assert!(!crate::spec_audit::pr_review_is_clear(&context.pr_review_evidence), "{}", context.pr_review_evidence);
        }
        let none = audit_context_of(String::new(), &[], "head");
        assert!(!crate::spec_audit::pr_review_is_clear(&none.pr_review_evidence) && none.diff_range.is_empty());
    }
}
