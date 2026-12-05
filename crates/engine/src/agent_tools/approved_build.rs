//! `approved_build_verdict` and `approved_build_control`, and the engine's side of the
//! approved-build sweep (`docs/internal/approved-build-recovery-matrix.md`).
//!
//! The reviewer's verdict is bound to the review Mast itself started (its `Started` dispatch
//! record), never to anything the caller says. The item's Manager freezes the suite a build runs
//! and retries a finished build. The sweep needs no chat: it turns the stored approval into one
//! job, and this module supplies what only the engine knows: rules, cards, repositories, chats.

use mast_proto::{DispatchKind, DispatchState};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{AgentGrant, AgentToolError, AgentToolErrorCode, AgentToolsService, CallContext, lock, parse_args};
use crate::build_jobs::approved::{
    ApprovedBuild, ApprovedBuildHost, Binding, Decision, FrozenSpec, FrozenSuite, HeadCheck, Intake,
    IntakeKind, OwnerCheck, ShaCheck,
};
use crate::build_jobs::{BuildJobs, Job};

/// Longest suite id a Manager may name.
const MAX_SUITE_ID: usize = 64;
/// Hand-offs followed to find a live owner.
const MAX_OWNER_HOPS: usize = 8;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VerdictArgs {
    sha: String,
    approved: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ControlArgs {
    action: String,
    item: String,
    #[serde(default)]
    suite_id: String,
    #[serde(default)]
    argv: Option<Vec<String>>,
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    timeout_secs: Option<u64>,
    #[serde(default)]
    sha: Option<String>,
}

/// A full commit id, lower case, or `None`.
fn full_sha(text: &str) -> Option<String> {
    let sha = text.trim().to_ascii_lowercase();
    (sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())).then_some(sha)
}

/// Whether `sha` is a commit in `dir`, asked of git itself.
fn check_commit(dir: &str, sha: &str) -> ShaCheck {
    if !std::path::Path::new(dir).is_dir() {
        return ShaCheck::Unreadable(format!("{dir} is not a directory"));
    }
    let probe = format!("{sha}^{{commit}}");
    match mast_harness::git_command().arg("-C").arg(dir).args(["rev-parse", "--verify", "--quiet", &probe]).output() {
        Ok(out) if out.status.success() => ShaCheck::Resolved,
        Ok(out) if out.status.code() == Some(1) => ShaCheck::Missing,
        Ok(out) => ShaCheck::Unreadable(String::from_utf8_lossy(&out.stderr).trim().to_owned()),
        Err(error) => ShaCheck::Unreadable(error.to_string()),
    }
}

/// The commit local branch `branch` points at in `dir`, asked of git itself. The ref is spelled
/// out under `refs/heads/`, so a branch name can never be read as an option.
fn check_head(dir: &str, branch: &str) -> HeadCheck {
    if !std::path::Path::new(dir).is_dir() {
        return HeadCheck::Unreadable(format!("{dir} is not a directory"));
    }
    let probe = format!("refs/heads/{branch}^{{commit}}");
    match mast_harness::git_command().arg("-C").arg(dir).args(["rev-parse", "--verify", "--quiet", &probe]).output() {
        Ok(out) if out.status.success() => HeadCheck::At(String::from_utf8_lossy(&out.stdout).trim().to_ascii_lowercase()),
        Ok(out) if out.status.code() == Some(1) => HeadCheck::Missing,
        Ok(out) => HeadCheck::Unreadable(String::from_utf8_lossy(&out.stderr).trim().to_owned()),
        Err(error) => HeadCheck::Unreadable(error.to_string()),
    }
}

/// The full id of the commit `rev` names in `dir`, asked of git itself.
fn expand_commit(dir: &str, rev: &str) -> Option<String> {
    let probe = format!("{rev}^{{commit}}");
    let out = mast_harness::git_command().arg("-C").arg(dir).args(["rev-parse", "--verify", "--quiet", &probe]).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_ascii_lowercase())
}

fn row_view(row: &ApprovedBuild, job: Option<&Job>) -> Value {
    json!({
        "id": row.id, "item": row.item, "sha": row.sha, "suiteId": row.suite_id,
        "generation": row.generation, "state": row.view_state(job), "reason": row.view_reason(job),
        "jobId": row.job_id, "needsCard": row.needs_card, "flagged": row.flagged,
    })
}

impl AgentToolsService {
    fn approved_jobs(&self) -> Result<BuildJobs, AgentToolError> {
        lock(&self.build_jobs)
            .clone()
            .map_err(|why| AgentToolError::invalid(format!("build queue is unavailable: {why}")))
    }

    fn store_error(error: crate::build_jobs::BuildJobError) -> AgentToolError {
        AgentToolError::invalid(error.to_string())
    }

    /// The reviewer's verdict. Anyone but the reviewer Mast started for this item and commit is
    /// refused, and a refusal is only audited: it never takes a slot or changes a row (V2).
    pub(super) fn approved_build_verdict(&self, context: &CallContext, arguments: &Value) -> Result<Value, AgentToolError> {
        let args: VerdictArgs = parse_args(arguments)?;
        let jobs = self.approved_jobs()?;
        let caller = context.grant.chat_id.clone();
        let refuse = |reason: &str, detail: &str| -> Result<Value, AgentToolError> {
            jobs.record_refusal(&caller, reason, detail).map_err(Self::store_error)?;
            Ok(json!({"outcome": "refused", "reason": reason, "detail": detail}))
        };
        let Some(sha) = full_sha(&args.sha) else {
            return refuse("not a full commit id", "sha must be the 40 hex digits of the commit you reviewed");
        };
        let Some(item) = context.current_item_id() else {
            return refuse("no work item", "this chat has no work item");
        };
        let Some(dispatcher) = lock(&self.review_dispatch).clone() else {
            return refuse("no review dispatch", "this engine starts no reviews");
        };
        // V1: a review Mast started for this item with this chat as its reviewer. Which commit it
        // was for is settled below, against the full id, once the repository is known.
        let candidates: Vec<_> = dispatcher
            .records_for_item(&item)
            .into_iter()
            .filter(|record| {
                record.kind == DispatchKind::Review
                    && matches!(&record.state, DispatchState::Started { chat_id } if *chat_id == caller)
                    && !record.commit_sha.is_empty()
            })
            .collect();
        if candidates.is_empty() {
            return refuse("not the reviewer", "no review Mast started for this item has you as its reviewer");
        }
        // The reviewer chat's creation time is its first round's real start: it never changes.
        // A later round sent to the same chat records its own start (C43).
        let Some(created_at) = self.workspace.chat(&caller).ok().flatten().map(|chat| chat.created_at.timestamp_millis())
        else {
            return refuse("not the reviewer", "this chat no longer exists");
        };
        let space_id = context.grant.space_id.clone();
        for _ in 0..3 {
            let suite = jobs.frozen_suite(&item).map_err(Self::store_error)?;
            let repo_dir = match &suite {
                Some(suite) => Some(suite.spec.cwd.clone()),
                None => self.workspace.chat(&caller).ok().flatten().and_then(|chat| chat.cwd),
            };
            let Some(repo_dir) = repo_dir else {
                return refuse("no repository", "neither the frozen suite nor this chat has a directory");
            };
            match check_commit(&repo_dir, &sha) {
                ShaCheck::Resolved => {}
                ShaCheck::Missing => return refuse("unresolvable commit", &format!("{sha} is not a commit in {repo_dir}")),
                ShaCheck::Unreadable(why) => return refuse("repository unreadable", &why),
            }
            // The commit the dispatch was for, expanded to its full id, must be this one: an
            // abbreviation that merely begins the same way does not count.
            let Some(record) = candidates
                .iter()
                .find(|record| expand_commit(&repo_dir, &record.commit_sha).as_deref() == Some(sha.as_str()))
            else {
                return refuse("not the reviewer", "the review Mast started for you was for a different commit");
            };
            let binding = Binding {
                item: item.clone(),
                space_id: space_id.clone(),
                sha: sha.clone(),
                repo_dir,
                reviewer_chat: caller.clone(),
                dispatch_op_id: record.operation_id.clone(),
                dispatch_started_at: record.round_started_at.unwrap_or(created_at),
                owner_chat: record.manager_chat_id.clone(),
                // The implementer's branch: the commit reviewed was its head (R7).
                branch: self
                    .workspace
                    .chat(&record.worker_chat_id)
                    .ok()
                    .flatten()
                    .and_then(|worker| worker.branch)
                    .unwrap_or_default(),
            };
            let intake = if args.approved {
                // P5: the rule-or-card decision is the coordinator's, taken now.
                let decision = suite.as_ref().and_then(|suite| {
                    let chat = ApprovedHost { service: self }.deciding_chat(&suite.frozen_by, &space_id, &item)?;
                    let rule_id = ApprovedHost { service: self }.decide(&chat, &suite.spec);
                    Some(Decision { decided_by: chat, rule_id })
                });
                if suite.is_some() && decision.is_none() {
                    return refuse("no coordinator", "no live chat holds the Manager role for this item");
                }
                jobs.record_approval(&binding, suite.as_ref(), decision.as_ref()).map_err(Self::store_error)?
            } else {
                jobs.record_rejection(&binding).map_err(Self::store_error)?
            };
            if intake.kind == IntakeKind::SuiteChanged {
                continue;
            }
            return Ok(self.intake_reply(&jobs, &intake));
        }
        Err(AgentToolError::invalid("the frozen suite kept changing; try again"))
    }

    fn intake_reply(&self, jobs: &BuildJobs, intake: &Intake) -> Value {
        for job in &intake.cancelled {
            if let Err(error) = self.close_cancelled_build_approval(job) {
                tracing::warn!(job = %job.id, ?error, "approval card of a cancelled build was not closed");
            }
        }
        let job = intake.row.as_ref().and_then(|row| row.job_id.as_deref()).and_then(|id| jobs.get(id).ok());
        let outcome = match intake.kind {
            IntakeKind::Recorded => "recorded",
            IntakeKind::Refused => "refused",
            IntakeKind::Withdrawn => "withdrawn",
            IntakeKind::NoChange => "noChange",
            IntakeKind::SuiteChanged => "suiteChanged",
        };
        json!({
            "outcome": outcome, "replay": intake.replay, "reason": intake.reason, "jobId": intake.job_id,
            "build": intake.row.as_ref().map(|row| row_view(row, job.as_ref())),
        })
    }

    /// Manager-only: freeze the suite approved builds run for an item, or retry a finished build.
    pub(super) fn approved_build_control(&self, context: &CallContext, arguments: &Value) -> Result<Value, AgentToolError> {
        let args: ControlArgs = parse_args(arguments)?;
        let jobs = self.approved_jobs()?;
        let space_id = context.grant.space_id.clone();
        // Only the Manager of the item's project: a Lead, a Worker or an admin chat is refused.
        let manager_of_item = context.manager_scope.as_deref().is_some_and(|project| {
            context.workspace.item_ancestry(&space_id, &args.item).0.iter().any(|id| id == project)
        });
        if !manager_of_item {
            return Err(AgentToolError::refused(
                AgentToolErrorCode::Forbidden,
                "only the Manager of this item's project can freeze a suite or retry a build",
            ));
        }
        if !["freeze", "retry", "withdraw"].contains(&args.action.as_str()) {
            return Err(AgentToolError::invalid(format!(
                "unknown action {}; use freeze, retry or withdraw",
                args.action
            )));
        }
        let suite_id = args.suite_id.trim().to_owned();
        // A withdraw names the commit only: it covers every suite the request was bound to.
        if args.action != "withdraw"
            && (suite_id.is_empty()
                || suite_id.chars().count() > MAX_SUITE_ID
                || suite_id.chars().any(char::is_control))
        {
            return Err(AgentToolError::invalid("suiteId must be 1 to 64 characters with no control characters"));
        }
        match args.action.as_str() {
            "freeze" => {
                let argv = args.argv.clone().ok_or_else(|| AgentToolError::invalid("freeze needs argv"))?;
                crate::approval_commands::validate_build_argv(&argv).map_err(AgentToolError::invalid)?;
                let chat = self
                    .workspace
                    .chat(&context.grant.chat_id)
                    .ok()
                    .flatten()
                    .ok_or_else(|| AgentToolError::invalid("the Chat no longer exists"))?;
                let cwd = chat
                    .cwd
                    .as_deref()
                    .and_then(|dir| std::fs::canonicalize(dir).ok())
                    .ok_or_else(|| AgentToolError::invalid("the Chat has no working directory"))?;
                if let Some(manifest) = crate::approval_commands::build_manifest_path(&argv)
                    && let Ok(resolved) = std::fs::canonicalize(cwd.join(manifest))
                    && !resolved.starts_with(&cwd)
                {
                    return Err(AgentToolError::invalid("--manifest-path must stay inside cwd"));
                }
                let cwd_text = cwd.to_string_lossy().into_owned();
                let host = args.host.clone().filter(|host| !host.trim().is_empty());
                // The approval card shows these faithfully or not at all (see raise_build_approval).
                let shown = host.clone().unwrap_or_default();
                if [cwd_text.as_str(), shown.as_str()].iter().any(|text| crate::approval_commands::unsafe_on_a_card(text)) {
                    return Err(AgentToolError::invalid("the directory or host name cannot be shown faithfully on an approval card"));
                }
                let spec = FrozenSpec {
                    argv,
                    cwd: cwd_text.clone(),
                    worktree_key: cwd_text,
                    host,
                    timeout_secs: args.timeout_secs,
                    branch: chat.branch.clone(),
                    device_id: context.grant.device_id.clone(),
                };
                // Rejected here, where the Manager sees it: env cannot be expressed, a remote host
                // runs cargo only, and the host must be one that can fence a lost start.
                jobs.check_spec(&spec).map_err(AgentToolError::invalid)?;
                let suite = FrozenSuite::new(&args.item, &space_id, &suite_id, spec, &context.grant.chat_id);
                jobs.freeze_suite(&suite).map_err(Self::store_error)?;
                Ok(json!({"frozen": true, "item": args.item, "suiteId": suite_id, "argvHash": suite.argv_hash}))
            }
            "retry" => {
                let sha = args
                    .sha
                    .as_deref()
                    .and_then(full_sha)
                    .ok_or_else(|| AgentToolError::invalid("retry needs sha, the full 40-hex commit"))?;
                // An omitted key also takes this commit's approved build
                // rows: a retry of the same call replays until a build has
                // moved on, then retrying again is a new retry.
                let rows = jobs
                    .approved_builds_for_item(&args.item)
                    .map_err(Self::store_error)?
                    .into_iter()
                    .filter(|row| row.sha == sha && row.suite_id == suite_id)
                    .map(|row| format!("{}:{}:{}", row.id, row.generation, row.updated_at))
                    .collect::<Vec<_>>()
                    .join(",");
                let operation = context.state_operation_id(mast_proto::agent_tools::tools::APPROVED_BUILD_CONTROL, arguments, &[&rows])?;
                match jobs
                    .retry_approved(&args.item, &sha, &suite_id, &context.grant.chat_id, &operation)
                    .map_err(Self::store_error)?
                {
                    Ok((row, cancelled)) => {
                        for job in &cancelled {
                            let _ = self.close_cancelled_build_approval(job);
                        }
                        Ok(json!({"outcome": "recorded", "build": row_view(&row, None)}))
                    }
                    Err(reason) => Err(AgentToolError::invalid(reason)),
                }
            }
            "withdraw" => {
                // Before a job exists the Manager can call a request off. Once it has a job, the
                // job is cancelled with build_cancel and the request follows it (R11).
                let sha = args
                    .sha
                    .as_deref()
                    .and_then(full_sha)
                    .ok_or_else(|| AgentToolError::invalid("withdraw needs sha, the full 40-hex commit"))?;
                let (withdrawn, cancelled) = jobs.withdraw_approved(&args.item, &sha).map_err(Self::store_error)?;
                for job in &cancelled {
                    self.close_cancelled_build_approval(job)?;
                }
                Ok(json!({"outcome": "withdrawn", "withdrawn": withdrawn}))
            }
            other => Err(AgentToolError::invalid(format!("unknown action {other}; use freeze, retry or withdraw"))),
        }
    }

    /// One sweep of the approved builds, with the engine's rules, cards, repositories and chats.
    pub fn sweep_approved_builds(&self, jobs: &BuildJobs) {
        // An answered card queues its job first, so the sweep never raises a second card.
        super::apply_build_approvals(jobs, &self.workspace);
        jobs.sweep_approved(&ApprovedHost { service: self });
    }
}

struct ApprovedHost<'a> {
    service: &'a AgentToolsService,
}

impl ApprovedHost<'_> {
    fn chat_is_live(&self, chat_id: &str) -> bool {
        self.service.workspace.chat(chat_id).ok().flatten().is_some_and(|chat| !chat.archived)
    }

    /// The live chat that holds the Manager role of the item's project now.
    fn live_manager(&self, space_id: &str, item: &str) -> Option<String> {
        let workspace = &self.service.workspace;
        let project = workspace.item_ancestry(space_id, item).1?;
        workspace
            .standing_role(mast_proto::StandingRoleKind::Manager, &project)
            .and_then(|role| role.current_chat_id)
            .filter(|chat| self.chat_is_live(chat))
    }

    /// The live chat that took over `chat_id`: its hand-off successor, else the nearest live
    /// coordinating ancestor.
    fn successor_of(&self, chat_id: &str) -> Option<String> {
        let workspace = &self.service.workspace;
        let mut current = chat_id.to_owned();
        for _ in 0..MAX_OWNER_HOPS {
            let next = workspace.handed_off_to(&current).or_else(|| workspace.live_parent(&current))?;
            if self.chat_is_live(&next) {
                return Some(next);
            }
            current = next;
        }
        None
    }
}

impl ApprovedBuildHost for ApprovedHost<'_> {
    fn resolve_sha(&self, repo_dir: &str, sha: &str) -> ShaCheck {
        check_commit(repo_dir, sha)
    }

    fn deciding_chat(&self, frozen_by: &str, space_id: &str, item: &str) -> Option<String> {
        if self.chat_is_live(frozen_by) {
            return Some(frozen_by.to_owned());
        }
        self.live_manager(space_id, item)
    }

    fn branch_head(&self, repo_dir: &str, branch: &str) -> HeadCheck {
        check_head(repo_dir, branch)
    }

    fn decide(&self, chat: &str, spec: &FrozenSpec) -> Option<String> {
        let sessions = lock(&self.service.sessions).clone()?;
        sessions.match_build_rule(chat, &spec.argv, &spec.cwd)
    }

    fn decide_in_space(&self, space_id: &str, spec: &FrozenSpec) -> Option<String> {
        let sessions = lock(&self.service.sessions).clone()?;
        sessions.match_build_rule_in_space(space_id, &spec.argv, &spec.cwd)
    }

    fn owner_check(&self, chat: &str) -> OwnerCheck {
        if self.chat_is_live(chat) {
            return OwnerCheck::Live;
        }
        match self.successor_of(chat) {
            Some(next) => OwnerCheck::MovedTo(next),
            None => OwnerCheck::Gone,
        }
    }

    fn owner_moved(&self, from: &str, to: &str) {
        crate::stale_needs_you::repoint_requests(&self.service.workspace, from, to);
    }

    fn ensure_card(&self, row: &ApprovedBuild, job: &Job) -> Result<(), String> {
        let key = format!("{}{}", super::BUILD_APPROVAL_KEY_PREFIX, job.id);
        // Any card for the job, open or answered, means there is nothing to raise: an answered one
        // is applied by `apply_build_approvals`, and a second card would re-ask the user.
        let snapshot = self.service.work_outline.snapshot(&job.space_id);
        if snapshot.user_action_requests.iter().any(|request| request.dedupe_key.as_deref() == Some(key.as_str())) {
            return Ok(());
        }
        // The card is raised under the item's live Manager chat (the owner if no Manager is live),
        // so the user's answer reaches whoever coordinates now. This context is built here and
        // nowhere else: it borrows no agent call. Giving the sweep a system actor instead of a
        // chat's context is a post-v0.3.0 follow-up.
        let owner = self
            .live_manager(&row.space_id, &row.item)
            .or_else(|| self.chat_is_live(&row.owner_chat).then(|| row.owner_chat.clone()))
            .or_else(|| self.successor_of(&row.owner_chat))
            .ok_or("no live chat holds the Manager role for this item")?;
        let chat = self.service.workspace.chat(&owner).ok().flatten().ok_or("the Manager chat no longer exists")?;
        let context = CallContext {
            grant: AgentGrant {
                chat_id: owner.clone(),
                run_id: format!("approved-build-{}", job.id),
                space_id: job.space_id.clone(),
                device_id: job.device_id.clone(),
                expires_at: None,
                ttl: None,
            },
            workspace: &self.service.workspace,
            admin_space: None,
            space_manager_space: None,
            personal_assistant: false,
            manager_scope: None,
            role_scope: None,
            standing_role: self.service.workspace.standing_role_of_chat(&owner),
            chat_title: chat.title.clone().unwrap_or_default(),
            chat_has_parent: chat.parent_chat_id.is_some(),
            publish_receipt: std::cell::Cell::new(None),
            admin_committed: std::cell::Cell::new(false),
            in_flight: None,
        };
        self.service.raise_build_approval(&context, job).map(|_| ()).map_err(|error| format!("{error:?}"))
    }

    fn close_card(&self, job: &Job) {
        if let Err(error) = self.service.close_cancelled_build_approval(job) {
            tracing::warn!(job = %job.id, ?error, "approval card of a cancelled build was not closed");
        }
    }

    fn record_rule_use(&self, owner: &str, rule_ids: &str, command: &str) {
        if let Some(sessions) = lock(&self.service.sessions).clone() {
            sessions.record_build_rule_use(owner, rule_ids, command);
        }
    }
}
