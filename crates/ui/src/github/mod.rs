//! PR review sync v1, client side (contract: `mast_proto::pr_review_sync`,
//! user docs: `docs/pr-review.md` "PR review sync").
//!
//! - Per Space the user picks ONE work item as the sync destination
//!   (`setPrReviewSyncDestination`, Space-root details or the item's menu).
//!   The host then keeps one child per PR that requests the user's review,
//!   each linked with a `github` / `pullRequest` reference, plus one
//!   system-created Required Action per review round. Nothing here writes
//!   those items: the UI only shows them.
//! - Every item with a `github` / `pullRequest` reference shows a live PR
//!   chip (`PrStatus`, cached in [`store::GithubStore`]), a "Pull request"
//!   section in Details, and starts a code review (`StartPrReview` with its
//!   `workItemId`) on ⌘↩.
//! - The Overview's left column gets a GitHub section ([`panel`]): Review
//!   requested (`PrReviewRequested`) and My open PRs (`PrMyOpen`).
//! - A host that predates the RPCs answers `UnknownMethod`: every surface
//!   shows a calm "not available on this host" state.
//!
//! Files: [`client`] (typed RPCs + error mapping), [`store`] (status cache
//! and last sync results in `AppState`), [`chip`] (the PR chip), [`prefs`]
//! (panel section folds), [`panel`] (the left-column section), [`menu`]
//! (Outline right-click entries). Outline / details / Overview / Shell hooks
//! live in `work_outline/pr_sync_outline.rs`, `work_outline/details_pr_sync.rs`,
//! `overview/github_host.rs`, and `shell/github_ui.rs`.

pub(crate) mod chip;
pub(crate) mod client;
pub(crate) mod menu;
pub(crate) mod panel;
pub(crate) mod prefs;
pub(crate) mod row_icons;
pub(crate) mod store;

use std::collections::HashMap;

use mast_proto::{
    GITHUB_PROVIDER, GITHUB_PULL_REQUEST_REFERENCE, PrReference, PullRequestRef,
    WorkOutlineSnapshot,
};

#[allow(unused_imports)]
pub(crate) use client::{GithubFailure, GithubUiError};

/// The origin label a system-created Required Action shows.
pub(crate) const SYSTEM_ORIGIN_LABEL: &str = "GitHub";

/// The PR a live item of `snapshot` links (`github` / `pullRequest`), if any
/// (the earliest linked, when it links several).
pub(crate) fn item_pull_request(
    snapshot: &WorkOutlineSnapshot,
    item_id: &str,
) -> Option<PullRequestRef> {
    let reference = snapshot.github_pull_request_reference(item_id)?;
    let mut pr = PullRequestRef::parse_external_id(&reference.external_id)?;
    if !reference.url.trim().is_empty() {
        pr.url = reference.url.clone();
    }
    Some(pr)
}

/// Every PR the item links, earliest linked first (an item can link
/// several: a ticket's UI and Flagship PRs, from Linear or its Chats).
pub(crate) fn item_pull_requests(
    snapshot: &WorkOutlineSnapshot,
    item_id: &str,
) -> Vec<PullRequestRef> {
    let references = snapshot.external_references.iter().filter(|r| {
        r.work_item_id == item_id
            && r.provider == GITHUB_PROVIDER
            && r.reference_type == GITHUB_PULL_REQUEST_REFERENCE
    });
    prs_of_references(references.collect())
}

/// The PRs the Item tab shows (D-161), first seen first, duplicates
/// removed: the item's own links ([`item_pull_requests`]), then for each of
/// the item's chats its `linked_pr_url` and the PR links of its link status
/// (the branch's PR included). A PR URL merely mentioned in a transcript is
/// left out.
pub(crate) fn item_tab_pull_requests<'a>(
    snapshot: &WorkOutlineSnapshot,
    item_id: &str,
    chats: impl IntoIterator<
        Item = (
            Option<&'a str>,
            Option<&'a mast_engine::pr_ticket_cache::ChatLinkStatus>,
        ),
    >,
) -> Vec<PullRequestRef> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    let mut push = |pr: PullRequestRef| {
        if seen.insert(pr.key()) {
            out.push(pr);
        }
    };
    item_pull_requests(snapshot, item_id).into_iter().for_each(&mut push);
    for (linked, status) in chats {
        if let Some(pr) = linked.and_then(crate::chat_work_context::parse_pr_url) {
            push(pr);
        }
        for chat_pr in status.map(crate::chat_work_context::chat_prs).unwrap_or_default() {
            if chat_pr.source != Some(mast_proto::ChatLinkSource::Mentioned) {
                push(chat_pr.pr);
            }
        }
    }
    out
}

fn prs_of_references(
    mut references: Vec<&mast_proto::WorkItemExternalReferenceView>,
) -> Vec<PullRequestRef> {
    references.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    let mut keys = std::collections::HashSet::new();
    references
        .into_iter()
        .filter_map(|reference| {
            let mut pr = PullRequestRef::parse_external_id(&reference.external_id)?;
            if !reference.url.trim().is_empty() {
                pr.url = reference.url.clone();
            }
            keys.insert(pr.key()).then_some(pr)
        })
        .collect()
}

/// Everything the Outline rows need about PR links, computed once per
/// snapshot: each item's PRs (what [`item_pull_requests`] returns) and, per
/// PR key, the chats assigned to its review items (what
/// `review_chats::assigned_chat_ids` returns).
#[derive(Debug, Default)]
pub(crate) struct PrLinkIndex {
    item_prs: HashMap<String, Vec<PullRequestRef>>,
    assigned: HashMap<String, Vec<String>>,
}

impl PrLinkIndex {
    pub(crate) fn build(snapshot: &WorkOutlineSnapshot) -> Self {
        let mut grouped: HashMap<&str, Vec<&mast_proto::WorkItemExternalReferenceView>> =
            HashMap::new();
        for r in &snapshot.external_references {
            if r.provider == GITHUB_PROVIDER && r.reference_type == GITHUB_PULL_REQUEST_REFERENCE {
                grouped.entry(r.work_item_id.as_str()).or_default().push(r);
            }
        }
        let item_prs: HashMap<String, Vec<PullRequestRef>> = grouped
            .into_iter()
            .map(|(id, refs)| (id.to_owned(), prs_of_references(refs)))
            .filter(|(_, prs)| !prs.is_empty())
            .collect();
        let mut assigned: HashMap<String, Vec<String>> = HashMap::new();
        for item in &snapshot.items {
            let Some(prs) = item_prs.get(&item.id) else {
                continue;
            };
            for pr in prs {
                if crate::chat_work_context::is_review_item(snapshot, item, pr) {
                    let ids = assigned.entry(pr.key()).or_default();
                    for chat_id in &item.chat_ids {
                        if !ids.contains(chat_id) {
                            ids.push(chat_id.clone());
                        }
                    }
                }
            }
        }
        Self { item_prs, assigned }
    }

    /// Same as [`item_pull_requests`].
    pub(crate) fn item_pull_requests(&self, item_id: &str) -> &[PullRequestRef] {
        self.item_prs.get(item_id).map_or(&[], Vec::as_slice)
    }

    /// Same as `review_chats::assigned_chat_ids`.
    pub(crate) fn assigned_chat_ids(&self, pr: &PullRequestRef) -> Vec<String> {
        self.assigned.get(&pr.key()).cloned().unwrap_or_default()
    }
}

/// The PR of a PR review item: a live item linking a PR that the sync
/// manages (`externalSyncState` from `github`), that sits directly under
/// the sync destination, or whose title starts with `<repo>#<number>` (the
/// panel's manual Create). ⌘↩ on such an item starts a code review of the
/// PR instead of the generic Start Chat; any other PR-linked item (a
/// feature item linking its own PR) keeps the generic Start Chat.
pub(crate) fn pr_review_item(
    snapshot: &WorkOutlineSnapshot,
    item_id: &str,
) -> Option<PullRequestRef> {
    let item = snapshot
        .item(item_id)
        .filter(|item| item.archived_at.is_none())?;
    let pr = item_pull_request(snapshot, item_id)?;
    let synced = item
        .external_sync_state
        .as_ref()
        .is_some_and(|state| state.provider == GITHUB_PROVIDER);
    let under_destination = live_destination(snapshot)
        .is_some_and(|destination| item.parent_work_item_id.as_deref() == Some(destination));
    let titled = item
        .title
        .to_lowercase()
        .starts_with(&format!("{}#{}", pr.repo, pr.number).to_lowercase());
    (synced || under_destination || titled).then_some(pr)
}

/// The `StartPrReview` reference of `pr`.
pub(crate) fn launch_reference(pr: &PullRequestRef) -> PrReference {
    PrReference {
        owner: pr.owner.clone(),
        name: pr.repo.clone(),
        number: pr.number,
    }
}

/// The Space's sync destination when it names a live item.
pub(crate) fn live_destination(snapshot: &WorkOutlineSnapshot) -> Option<&str> {
    let id = snapshot.pr_review_sync_destination()?;
    snapshot
        .item(id)
        .filter(|item| item.archived_at.is_none())
        .map(|item| item.id.as_str())
}

/// Whether the GitHub surfaces (left-column section, sync destination)
/// apply to the Space: its host advertises the PR review sync, or a
/// destination is already set.
pub(crate) fn space_available(
    state: &crate::state::AppState,
    space_id: &str,
    snapshot: &WorkOutlineSnapshot,
) -> bool {
    if snapshot.pr_review_sync_destination().is_some() {
        return true;
    }
    state.space_row(space_id).is_some_and(|space| {
        state.device_supports(
            &space.device_id,
            mast_proto::capabilities::PR_REVIEW_SYNC_V1,
        )
    })
}

/// PR key (`owner/repo#n`, lowercased) → the earliest live item that links
/// it, preferring an item under the sync destination (the synced item).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct PrIndex {
    items: HashMap<String, String>,
}

impl PrIndex {
    pub(crate) fn from_snapshot(snapshot: &WorkOutlineSnapshot) -> Self {
        let destination = live_destination(snapshot);
        let mut refs: Vec<_> = snapshot
            .external_references
            .iter()
            .filter(|r| {
                r.provider == GITHUB_PROVIDER && r.reference_type == GITHUB_PULL_REQUEST_REFERENCE
            })
            .filter(|r| {
                snapshot
                    .item(&r.work_item_id)
                    .is_some_and(|item| item.archived_at.is_none())
            })
            .collect();
        // Synced children of the destination first, then creation order.
        refs.sort_by_key(|r| {
            let synced = destination.is_some_and(|dest| {
                snapshot
                    .item(&r.work_item_id)
                    .is_some_and(|item| item.parent_work_item_id.as_deref() == Some(dest))
            });
            (!synced, r.created_at, r.id.clone())
        });
        let mut items = HashMap::new();
        for r in refs {
            if let Some(pr) = PullRequestRef::parse_external_id(&r.external_id) {
                items
                    .entry(pr.key())
                    .or_insert_with(|| r.work_item_id.clone());
            }
        }
        Self { items }
    }

    /// The item linking `pr`, if any.
    pub(crate) fn item(&self, pr: &PullRequestRef) -> Option<&str> {
        self.items.get(&pr.key()).map(String::as_str)
    }
}

/// The live children of the destination that link a PR, in Outline order
/// (⇧⌘P's destination list).
pub(crate) fn destination_pr_items(
    snapshot: &WorkOutlineSnapshot,
) -> Vec<(mast_proto::WorkItemView, PullRequestRef)> {
    let Some(destination) = live_destination(snapshot) else {
        return Vec::new();
    };
    let Some(parent) = snapshot.item(destination) else {
        return Vec::new();
    };
    parent
        .child_ids
        .iter()
        .filter_map(|id| snapshot.item(id))
        .filter(|item| item.archived_at.is_none())
        .filter_map(|item| item_pull_request(snapshot, &item.id).map(|pr| (item.clone(), pr)))
        .collect()
}

#[cfg(any(test, feature = "snapshot"))]
pub(crate) mod fixture {
    use mast_proto::{PullRequestRef, WorkItemExternalReferenceView};
    #[cfg(test)]
    use mast_proto::{
        PullRequestCiStatus, PullRequestMyReviewState, PullRequestReviewDecision, PullRequestState,
        PullRequestStatusSummary,
    };

    #[cfg(test)]
    pub(crate) fn summary(repo: &str, number: u64, title: &str) -> PullRequestStatusSummary {
        PullRequestStatusSummary {
            pr_ref: PullRequestRef::new("acme", repo, number),
            title: title.into(),
            author: "octo".into(),
            state: PullRequestState::Open,
            ci_status: PullRequestCiStatus::Passing,
            review_decision: Some(PullRequestReviewDecision::ReviewRequired),
            my_review_state: PullRequestMyReviewState::Requested,
            requested_reviewers: vec!["mikey".into()],
            updated_at: "2026-10-14T00:00:00Z".into(),
            head_ref_name: Some(format!("feature-{number}")),
            base_ref_name: Some("main".into()),
        }
    }

    /// A `github` / `pullRequest` reference view.
    pub(crate) fn reference(
        id: &str,
        space_id: &str,
        item_id: &str,
        repo: &str,
        number: u64,
    ) -> WorkItemExternalReferenceView {
        let pr = PullRequestRef::new("acme", repo, number);
        WorkItemExternalReferenceView {
            id: id.into(),
            space_id: space_id.into(),
            work_item_id: item_id.into(),
            provider: "github".into(),
            reference_type: "pullRequest".into(),
            external_id: pr.external_id(),
            url: pr.url.clone(),
            cached_title: Some(format!("PR {number}")),
            created_by: None,
            created_at: 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work_outline::store::fixture_ids::*;

    #[test]
    fn item_pull_request_reads_the_reference_and_prefers_its_url() {
        let mut snapshot = crate::work_outline::store::fixture_snapshot("s1");
        snapshot.external_references = vec![fixture::reference("r1", "s1", API, "app", 7)];
        let pr = item_pull_request(&snapshot, API).expect("linked");
        assert_eq!(
            (pr.owner.as_str(), pr.repo.as_str(), pr.number),
            ("acme", "app", 7)
        );
        assert_eq!(pr.url, "https://github.com/acme/app/pull/7");
        assert!(item_pull_request(&snapshot, UI).is_none());
        let reference = launch_reference(&pr);
        assert_eq!(reference.url(), "https://github.com/acme/app/pull/7");
    }

    #[test]
    fn index_prefers_the_synced_child_and_skips_archived_items() {
        let mut snapshot = crate::work_outline::store::fixture_snapshot("s1");
        snapshot.space_settings.pr_review_sync_work_item_id = Some(API.into());
        let mut early = fixture::reference("r0", "s1", UI, "app", 7);
        early.created_at = 0;
        snapshot.external_references = vec![
            early,
            fixture::reference("r1", "s1", API_AUTH, "app", 7),
            fixture::reference("r2", "s1", RETIRED, "app", 9),
        ];
        let index = PrIndex::from_snapshot(&snapshot);
        assert_eq!(
            index.item(&PullRequestRef::new("ACME", "App", 7)),
            Some(API_AUTH)
        );
        assert_eq!(index.item(&PullRequestRef::new("acme", "app", 9)), None);
        snapshot.space_settings.pr_review_sync_work_item_id = None;
        let index = PrIndex::from_snapshot(&snapshot);
        assert_eq!(index.item(&PullRequestRef::new("acme", "app", 7)), Some(UI));
        let items = destination_pr_items(&snapshot);
        assert!(items.is_empty(), "no destination");
    }

    #[test]
    fn item_tab_prs_merge_item_and_chat_links_without_duplicates() {
        use mast_engine::pr_ticket_cache::{ChatLinkStatus, PrLinkStatus};
        let mut snapshot = crate::work_outline::store::fixture_snapshot("s1");
        snapshot.external_references = vec![fixture::reference("r1", "s1", API, "app", 7)];
        let link = |n: u64, source| PrLinkStatus {
            url: format!("https://github.com/acme/app/pull/{n}"),
            source: Some(source),
            detail: None,
        };
        let status = ChatLinkStatus {
            pr_links: vec![
                link(7, mast_proto::ChatLinkSource::Branch),
                link(8, mast_proto::ChatLinkSource::Branch),
                link(9, mast_proto::ChatLinkSource::Mentioned),
            ],
            ..Default::default()
        };
        let prs = item_tab_pull_requests(
            &snapshot,
            API,
            [
                (Some("https://github.com/acme/app/pull/10"), Some(&status)),
                (Some("https://github.com/ACME/app/pull/8"), None),
            ],
        );
        let numbers: Vec<u64> = prs.iter().map(|pr| pr.number).collect();
        assert_eq!(numbers, vec![7, 10, 8], "item first, chats after, deduped, mentions left out");
        assert!(item_tab_pull_requests(&snapshot, UI, []).is_empty());
    }
}
