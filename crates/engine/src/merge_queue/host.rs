//! The engine side of auto-landing: the registry-backed [`AutolandPolicy`] and
//! the [`LandPlanResolver`] that serves armed lanes.
//!
//! A completion lands only when its Manager's project has an armed lane. The
//! lane fixes the repository, the integration ref and the build; the worker's
//! branch is the one local branch at the reported commit. Anything ambiguous
//! returns `Ok(None)`: the completion then lands by hand as before.

use super::autoland::{ArmRecord, AutolandPolicy, auto_lead};
use super::completion::{LandPlan, LandPlanResolver, completion_hook};
use super::terminal::RoutingProvenance;
use super::{BuildOwner, LandRequest, LandedRecord, MergeQueue, git};
use crate::review_dispatch::{CompletionEvent, ReviewDispatcher, ReviewerChoice, model_family};
use crate::work_outline_launch::WorkItemLaunchService;
use crate::workspace_host::WorkspaceHost;
use mast_proto::DispatchKind;
use std::{path::PathBuf, sync::Arc};

/// Writes one system notice into a chat; a repeat of its key is a no-op.
pub type NoticeSink = Arc<dyn Fn(&str, &str, &str) -> Result<(), String> + Send + Sync>;

/// Whether a chat is a dispatched reviewer of a work item: `(item, chat)`.
pub type ReviewerCheck = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

pub struct HostPolicy {
    workspace: WorkspaceHost,
    notice: NoticeSink,
    reviewer: ReviewerCheck,
}

impl HostPolicy {
    pub fn new(workspace: WorkspaceHost, notice: NoticeSink, reviewer: ReviewerCheck) -> Self {
        Self { workspace, notice, reviewer }
    }
}

impl AutolandPolicy for HostPolicy {
    fn manager_current(&self, arm: &ArmRecord) -> bool {
        self.workspace.chat_is_manager(&arm.armer_chat_id)
            && self.workspace.manager_scope_item_of_chat(&arm.armer_chat_id).as_deref()
                == Some(arm.project_id.as_str())
    }

    fn is_reviewer(&self, request: &LandRequest, chat: &str) -> bool {
        (self.reviewer)(&request.work_item_id, chat)
    }

    fn action_open(&self, request: &LandRequest) -> bool {
        let space = &request.owner.space_id;
        let snapshot = mast_doc::materialize_work_outline(space, &self.workspace.work_outline_inputs(space));
        snapshot
            .user_action_requests
            .iter()
            .any(|action| action.work_item_id == request.work_item_id && action.is_open() && !action.deduped)
    }

    fn landed(&self, request: &LandRequest, landing: &LandedRecord) {
        let Some(manager) = self
            .workspace
            .completion_manager(&request.owner.space_id, &request.work_item_id)
        else {
            return;
        };
        let text = landed_notice(request, landing);
        if let Err(error) = (self.notice)(&manager, &format!("autoland-landed-{}", request.id), &text) {
            tracing::warn!(request = %request.id, %error, "merge queue: could not tell the Manager about an auto-landing");
        }
    }
}

/// What the Manager is told of an auto landing: the item, the ref, the commit
/// the ref held before and the one it holds now.
pub fn landed_notice(request: &LandRequest, landing: &LandedRecord) -> String {
    let short = |sha: &str| sha.get(..9).unwrap_or(sha).to_owned();
    format!(
        "Auto-landed {} (work item {}, tested {}) on {}: {} to {}. Promotion to origin/v0.3.0 stays a manual fast-forward.",
        request.branch,
        request.work_item_id,
        short(&landing.tested_sha),
        landing.target_ref,
        request.expected_target.as_deref().map_or_else(|| "an unknown commit".to_owned(), short),
        short(&landing.landed_sha),
    )
}

pub struct HostResolver {
    workspace: WorkspaceHost,
    queue: MergeQueue,
    dispatch: ReviewDispatcher,
}

impl HostResolver {
    pub fn new(workspace: WorkspaceHost, queue: MergeQueue, dispatch: ReviewDispatcher) -> Self {
        Self { workspace, queue, dispatch }
    }

    /// The one armed lane of the event's project, if there is exactly one.
    fn lane(&self, event: &CompletionEvent) -> Result<Option<ArmRecord>, String> {
        let Some(project) = self.workspace.manager_scope_item_of_chat(&event.manager_chat_id) else {
            return Ok(None);
        };
        let mut arms: Vec<ArmRecord> = self
            .queue
            .arm_records()
            .map_err(|error| error.to_string())?
            .into_iter()
            .filter(|arm| arm.armed && arm.project_id == project)
            .collect();
        if arms.len() != 1 {
            return Ok(None);
        }
        let arm = arms.remove(0);
        Ok(auto_lead(&arm.integration_ref, &arm.project_id).map(|_| arm))
    }
}

impl LandPlanResolver for HostResolver {
    fn resolve(&self, event: &CompletionEvent) -> Result<Option<LandPlan>, String> {
        let Some(arm) = self.lane(event)? else { return Ok(None) };
        let repo = PathBuf::from(&arm.repo);
        let listed = git::run(
            &repo,
            &["for-each-ref", "--points-at", &event.tested_sha, "--format=%(refname:short)", "refs/heads"],
        )
        .map_err(|error| error.to_string())?;
        let branches: Vec<&str> = listed.lines().filter(|b| !b.starts_with("mast/int/")).collect();
        let [branch] = branches.as_slice() else { return Ok(None) };
        let Some(worker) = self.workspace.chat(&event.worker_chat_id).map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        let implementer = worker.config.as_ref();
        let implementer_family =
            implementer.map(|c| model_family(c.harness, c.model.as_deref()));
        let reviewer = self
            .dispatch
            .records_for_item(&event.work_item_id)
            .into_iter()
            .rev()
            .filter(|record| {
                record.kind == DispatchKind::Review
                    && !record.commit_sha.is_empty()
                    && event.tested_sha.starts_with(&record.commit_sha)
            })
            .find_map(|record| record.reviewer)
            .zip(implementer_family)
            .map(|(recorded, implementer_family)| ReviewerChoice {
                harness: recorded.harness,
                family: model_family(recorded.harness, recorded.model.as_deref()),
                model: recorded.model,
                implementer_family,
                fallback_reason: recorded.fallback_reason,
            });
        Ok(Some(LandPlan {
            repo,
            project_id: arm.project_id,
            branch: (*branch).to_owned(),
            base_ref: arm.integration_ref.clone(),
            target_ref: arm.integration_ref,
            changelog_fragment: None,
            doc_deltas: Vec::new(),
            build: arm.build,
            owner: BuildOwner {
                chat_id: event.worker_chat_id.clone(),
                space_id: event.space_id.clone(),
                device_id: self.workspace.device_id().to_owned(),
            },
            routing: implementer.map(|c| RoutingProvenance {
                harness: c.harness,
                model: c.model.clone(),
                effort: c.reasoning,
                experiment_pinned: false,
            }),
            reviewer,
            auto: true,
        }))
    }
}

/// Wire the queue into the engine: the policy, the review-verdict feed, the
/// completion hook and the driver. Nothing here runs unless the arm store
/// reads; with it unreadable, no lane is armed and nothing auto-lands.
pub fn install(
    workspace: &WorkspaceHost,
    launch: &WorkItemLaunchService,
    queue: &MergeQueue,
    dispatch: &ReviewDispatcher,
    artifacts: &crate::artifacts::ArtifactsService,
    cancel: tokio_util::sync::CancellationToken,
) {
    if !queue.arm_store_readable() {
        tracing::warn!("merge queue: the auto-land arm store is unreadable; auto-landing is off");
        return;
    }
    let notifier = launch.clone();
    let notice: NoticeSink = Arc::new(move |chat, key, text| {
        notifier.notify_chat(chat, key, text).map_err(|error| error.to_string())
    });
    let reviewers = dispatch.clone();
    let reviewer: ReviewerCheck = Arc::new(move |item, chat| reviewers.is_reviewer_for(item, chat));
    queue.set_autoland_policy(Arc::new(HostPolicy::new(workspace.clone(), notice, reviewer)));
    let resolver = Arc::new(HostResolver::new(workspace.clone(), queue.clone(), dispatch.clone()));
    dispatch.set_completion_hook(completion_hook(workspace.clone(), queue.clone(), resolver));
    let feed = queue.clone();
    artifacts.set_review_published_hook(Some(Arc::new(move |chat, review| {
        let (feed, chat, review) = (feed.clone(), chat.to_owned(), review.clone());
        let run = move || feed.feed_review(&chat, &review);
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => drop(handle.spawn_blocking(run)),
            Err(_) => run(),
        }
    })));
    if tokio::runtime::Handle::try_current().is_ok() {
        drop(super::autoland::spawn_driver(queue.clone(), cancel));
    } else {
        tracing::warn!("merge queue: no async runtime; the auto-land driver is not running");
    }
}
