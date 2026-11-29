//! From a worker's reported commit to a land request (W3-T5b).
//!
//! [`ReviewDispatcher::dispatch`](crate::review_dispatch::ReviewDispatcher::dispatch)
//! reports each completion that belongs to a project run by a Manager as a
//! [`CompletionEvent`]. [`completion_hook`] turns it into a
//! [`MergeQueue::submit`], and assigns the reviewer chosen for it, through a
//! [`LandPlanResolver`].
//!
//! The resolver is the one piece that knows where a project lands: the
//! repository, the target ref (`main` or `mast/int/<project>/<lead>`), the
//! build command (already checked against the approval rules, see the module
//! docs of [`super`]), and which model did the work. Nothing in the engine
//! supplies that yet, so no resolver is installed and no land is submitted
//! until one is.
//!
//! Replays are safe: a repeated completion submits the same request, which
//! [`MergeQueue::submit`] answers with the one it already has.

use super::{
    BuildOwner, BuildSpec, DocDelta, LandRequest, MergeQueue, NewLandRequest,
    terminal::RoutingProvenance,
};
use crate::review_dispatch::{CompletionEvent, CompletionHook, ReviewerChoice};
use std::{path::PathBuf, sync::Arc};

/// Where and how one completed work item lands.
#[derive(Debug, Clone)]
pub struct LandPlan {
    /// Any checkout of the repository.
    pub repo: PathBuf,
    pub project_id: String,
    /// The worker's branch, for the record.
    pub branch: String,
    pub base_ref: String,
    pub target_ref: String,
    pub changelog_fragment: Option<String>,
    pub doc_deltas: Vec<DocDelta>,
    pub build: BuildSpec,
    pub owner: BuildOwner,
    /// Who did the work, for the terminal result.
    pub routing: Option<RoutingProvenance>,
    /// The reviewer to record on the request, from
    /// [`select_reviewer`](crate::review_dispatch::select_reviewer).
    pub reviewer: Option<ReviewerChoice>,
}

/// Decides how a completion lands. `Ok(None)` means this item does not land
/// through the merge queue. May block (it runs off the report path).
pub trait LandPlanResolver: Send + Sync {
    fn resolve(&self, event: &CompletionEvent) -> Result<Option<LandPlan>, String>;
}

/// Submit the land request for `event`, if the resolver has a plan. Returns the
/// request as it stands (a replay returns the earlier one).
pub fn land_for_completion(
    queue: &MergeQueue,
    resolver: &dyn LandPlanResolver,
    event: &CompletionEvent,
) -> Result<Option<LandRequest>, String> {
    let Some(plan) = resolver.resolve(event)? else {
        return Ok(None);
    };
    let reviewer = plan.reviewer;
    let mut request = queue
        .submit(NewLandRequest {
            repo: plan.repo,
            project_id: plan.project_id,
            work_item_id: event.work_item_id.clone(),
            branch: plan.branch,
            tested_sha: event.tested_sha.clone(),
            base_ref: plan.base_ref,
            target_ref: plan.target_ref,
            changelog_fragment: plan.changelog_fragment,
            doc_deltas: plan.doc_deltas,
            build: plan.build,
            owner: plan.owner,
            routing: plan.routing,
        })
        .map_err(|error| error.to_string())?;
    if let Some(choice) = reviewer
        && request.reviewer.is_none()
        && !request.state.is_terminal()
    {
        request = queue
            .assign_reviewer(&request.id, choice)
            .map_err(|error| error.to_string())?;
    }
    Ok(Some(request))
}

/// The [`CompletionHook`] that submits through `resolver`. Submitting runs git
/// and SQLite, so it goes to a blocking task when called inside a runtime. A
/// failure is logged: the report it rides on is not affected.
pub fn completion_hook(queue: MergeQueue, resolver: Arc<dyn LandPlanResolver>) -> CompletionHook {
    Arc::new(move |event| {
        let (queue, resolver, event) = (queue.clone(), resolver.clone(), event.clone());
        let run = move || match land_for_completion(&queue, resolver.as_ref(), &event) {
            Ok(Some(request)) => tracing::debug!(
                item = %event.work_item_id, request = %request.id, state = request.state.as_str(),
                "merge queue: land request recorded"
            ),
            Ok(None) => {}
            Err(error) => tracing::warn!(
                item = %event.work_item_id, %error,
                "merge queue: could not submit a land request for a completion"
            ),
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => drop(handle.spawn_blocking(run)),
            Err(_) => run(),
        }
    })
}
