use serde_json::{Value, json};

use super::*;

fn chat(extra: Value) -> Chat {
    let mut base = json!({
        "id": "w1", "deviceId": "d", "createdAt": "2026-10-01T00:00:00Z",
        "archived": false, "spaceId": "s",
    });
    base.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    serde_json::from_value(base).expect("chat fixture")
}

fn item(status: &str, archived_at: Option<i64>) -> WorkItemView {
    serde_json::from_value(json!({
        "id": "i1", "spaceId": "s", "title": "t", "status": "active",
        "effectiveStatus": status, "archivedAt": archived_at,
    }))
    .expect("item fixture")
}

fn request(text: &str, state: &str) -> UserActionRequestView {
    serde_json::from_value(json!({
        "id": "r", "chatId": "w1", "workItemId": "i1", "text": text, "state": state,
    }))
    .expect("request fixture")
}

fn now() -> DateTime<Utc> {
    "2026-11-02T00:00:00Z".parse().unwrap()
}

struct Case {
    chat: Chat,
    indicator: ChatIndicator,
    queued: bool,
    item: Option<WorkItemView>,
    requests: Vec<UserActionRequestView>,
    prs: Vec<&'static str>,
}

impl Case {
    fn new() -> Self {
        Self {
            chat: chat(json!({ "lastMessageAt": "2026-11-01T00:00:00Z" })),
            indicator: ChatIndicator::Idle,
            queued: false,
            item: Some(item("active", None)),
            requests: Vec::new(),
            prs: Vec::new(),
        }
    }

    fn verdict(&self) -> Archivable {
        archivable(&ArchivableInput {
            chat: &self.chat,
            indicator: self.indicator,
            queued: self.queued,
            item: self.item.as_ref(),
            requests: self.requests.iter().collect(),
            pr_states: self.prs.iter().map(|s| s.to_string()).collect(),
            now: now(),
        })
    }

    fn automatic_verdict(&self, evidence: &AutomaticArchiveEvidence) -> Archivable {
        automatic_archivable(
            &ArchivableInput {
                chat: &self.chat,
                indicator: self.indicator,
                queued: self.queued,
                item: self.item.as_ref(),
                requests: self.requests.iter().collect(),
                pr_states: self.prs.iter().map(|s| s.to_string()).collect(),
                now: now(),
            },
            evidence,
        )
    }
}

#[test]
fn automatic_archival_requires_evidence_and_rechecks_shared_safety_gates() {
    let mut c = Case::new();
    let mut evidence = AutomaticArchiveEvidence {
        assignment_relinquished: false,
        final_report_delivered: false,
        owned_work_absent: false,
        explicitly_kept: false,
    };
    c.item = Some(item("completed", None));
    assert_eq!(
        c.automatic_verdict(&evidence).reason,
        "assignment completion is not confirmed"
    );
    evidence.assignment_relinquished = true;
    assert_eq!(
        c.automatic_verdict(&evidence).reason,
        "final report delivery is not confirmed"
    );
    evidence.final_report_delivered = true;
    assert_eq!(
        c.automatic_verdict(&evidence).reason,
        "absence of owned background work is not confirmed"
    );
    evidence.owned_work_absent = true;
    // Finished assignments also occur on still-active items.
    c.item = Some(item("active", None));
    assert!(c.automatic_verdict(&evidence).archivable);
    c.indicator = ChatIndicator::Working;
    assert_eq!(c.automatic_verdict(&evidence).reason, "still working");
    c.indicator = ChatIndicator::Idle;
    c.queued = true;
    assert_eq!(
        c.automatic_verdict(&evidence).reason,
        "has a queued message"
    );
    c.queued = false;
    c.requests.push(request("Action", "open"));
    assert_eq!(
        c.automatic_verdict(&evidence).reason,
        "has an open Required Action"
    );
    c.requests.clear();
    evidence.explicitly_kept = true;
    assert_eq!(
        c.automatic_verdict(&evidence).reason,
        "the handoff explicitly kept this chat"
    );
}

#[test]
fn automatic_archival_never_infers_completion_from_age_or_item_status() {
    let mut c = Case::new();
    c.chat = chat(json!({ "lastMessageAt": "2026-10-01T00:00:00Z" }));
    c.item = Some(item("completed", None));
    let evidence = AutomaticArchiveEvidence {
        assignment_relinquished: false,
        final_report_delivered: false,
        owned_work_absent: false,
        explicitly_kept: false,
    };
    assert!(c.verdict().archivable);
    assert_eq!(
        c.automatic_verdict(&evidence).reason,
        "assignment completion is not confirmed"
    );
}

#[test]
fn an_open_item_with_nothing_else_is_not_finished() {
    let v = Case::new().verdict();
    assert!(!v.archivable, "{v:?}");
}

#[test]
fn a_completed_item_finishes_the_chat() {
    let mut c = Case::new();
    c.item = Some(item("completed", None));
    assert_eq!(c.verdict(), Archivable::yes("its item is completed"));
}

#[test]
fn a_merged_or_closed_pr_finishes_the_chat() {
    let mut c = Case::new();
    c.prs = vec!["MERGED"];
    assert_eq!(c.verdict(), Archivable::yes("its PR is merged"));
    c.prs = vec!["CLOSED"];
    assert!(c.verdict().archivable);
    c.prs = vec!["MERGED", "OPEN"];
    assert!(!c.verdict().archivable);
    c.prs = vec!["MERGED", "MERGED"];
    assert!(c.verdict().archivable);
    c.prs = vec!["MERGED", ""];
    assert!(!c.verdict().archivable);
    c.prs = vec!["OPEN"];
    assert!(!c.verdict().archivable);
}

#[test]
fn a_resolved_ready_to_merge_finishes_the_chat() {
    let mut c = Case::new();
    c.requests = vec![request("Ready to merge: feature", "resolved")];
    assert_eq!(
        c.verdict(),
        Archivable::yes("its Ready to merge was resolved")
    );
    // A resolved ordinary question does not.
    c.requests = vec![request("Which colour?", "resolved")];
    assert!(!c.verdict().archivable);
    c.requests[0].kind = Some(mast_proto::work_outline_user_actions::UserActionKind::Handoff);
    assert!(c.verdict().archivable);
    c.requests[0].text = "Ready to merge: feature".into();
    c.requests[0].kind = Some(mast_proto::work_outline_user_actions::UserActionKind::Ask);
    assert!(!c.verdict().archivable);
}

#[test]
fn idle_for_days_needs_a_completed_or_archived_item() {
    let mut c = Case::new();
    c.chat = chat(json!({ "lastMessageAt": "2026-10-20T00:00:00Z" }));
    // Long idle but the item is still open: not finished.
    assert!(!c.verdict().archivable);
    c.item = Some(item("active", Some(5)));
    assert_eq!(c.verdict(), Archivable::yes("idle for more than 3 days"));
    // Archived item but the chat was active within the window.
    c.chat = chat(json!({ "lastMessageAt": "2026-10-31T12:00:00Z" }));
    assert!(!c.verdict().archivable);
}

#[test]
fn busy_chats_are_never_archivable() {
    let mut c = Case::new();
    c.item = Some(item("completed", None));
    c.indicator = ChatIndicator::Working;
    assert_eq!(c.verdict().reason, "still working");
    c.indicator = ChatIndicator::AwaitingInput;
    assert_eq!(c.verdict().reason, "waiting for input");
    c.indicator = ChatIndicator::Idle;
    c.queued = true;
    assert_eq!(c.verdict().reason, "has a queued message");
    c.queued = false;
    // An unseen completed turn is idle for this purpose.
    c.indicator = ChatIndicator::Completed;
    assert!(c.verdict().archivable);
}

#[test]
fn an_open_required_action_blocks_every_branch() {
    let mut c = Case::new();
    c.item = Some(item("completed", None));
    c.prs = vec!["MERGED"];
    c.requests = vec![request("Which colour?", "open")];
    assert_eq!(c.verdict().reason, "has an open Required Action");
}

#[test]
fn an_archived_chat_is_not_archivable_again() {
    let mut c = Case::new();
    c.item = Some(item("completed", None));
    c.chat = chat(json!({ "archived": true }));
    assert_eq!(c.verdict().reason, "already archived");
}

#[test]
fn the_log_numbers_entries_and_serves_since() {
    let log = AgentArchiveLog::default();
    for n in 0..3 {
        log.record(AgentArchive {
            space_id: "s".into(),
            chat_id: format!("c{n}"),
            chat_title: None,
            orchestrator_chat_id: "o".into(),
            orchestrator_title: None,
            reason: "r".into(),
            forced: false,
            at_ms: 0,
            seq: 0,
        });
    }
    assert_eq!(log.since(0).len(), 3);
    let after = log.since(1);
    assert_eq!(after.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![2, 3]);
}

#[test]
fn open_handoffs_match_explicit_branch_references() {
    let snapshot: WorkOutlineSnapshot = serde_json::from_value(json!({
        "spaceId": "s",
        "userActionRequests": [
            {"id":"link", "kind":"handoff", "state":"open", "links":[{"label":"Diff", "target":{"type":"diff", "branch":"feature/a"}}]},
            {"id":"fact", "kind":"handoff", "state":"open", "facts":[{"label":"Branch", "value":"feature/a"}]},
            {"id":"other", "kind":"handoff", "state":"open", "facts":[{"label":"Branch", "value":"feature/ab"}]},
            {"id":"review", "kind":"review", "state":"open", "facts":[{"label":"Branch", "value":"feature/a"}]},
            {"id":"resolved", "kind":"handoff", "state":"resolved", "facts":[{"label":"Branch", "value":"feature/a"}]}
        ]
    })).unwrap();
    let ids: Vec<_> = open_handoffs_for_branch(&snapshot, "feature/a")
        .iter()
        .map(|request| request.id.as_str())
        .collect();
    assert_eq!(ids, ["link", "fact"]);
    assert!(open_handoffs_for_branch(&snapshot, "").is_empty());
}

#[test]
fn open_handoffs_match_pr_links_without_matching_other_kinds() {
    let snapshot: WorkOutlineSnapshot = serde_json::from_value(json!({
        "spaceId": "s",
        "userActionRequests": [
            {"id":"pr", "kind":"handoff", "state":"open", "links":[{"label":"PR", "target":{"type":"pr", "url":"https://github.com/acme/app/pull/42"}}]},
            {"id":"fact", "kind":"handoff", "state":"open", "facts":[{"label":"PR", "value":"acme/app#42"}]},
            {"id":"foreign-host", "kind":"handoff", "state":"open", "links":[{"label":"PR", "target":{"type":"url", "url":"https://evilgithub.com/acme/app/pull/42"}}]},
            {"id":"other", "kind":"handoff", "state":"open", "links":[{"label":"PR", "target":{"type":"pr", "url":"https://github.com/acme/app/pull/43"}}]},
            {"id":"review", "kind":"review", "state":"open", "links":[{"label":"PR", "target":{"type":"pr", "url":"https://github.com/acme/app/pull/42"}}]},
            {"id":"resolved", "kind":"handoff", "state":"resolved", "links":[{"label":"PR", "target":{"type":"pr", "url":"https://github.com/acme/app/pull/42"}}]}
        ]
    })).unwrap();
    let ids: Vec<_> = open_handoffs_for_pr(&snapshot, "", "https://github.com/acme/app/pull/42")
        .iter()
        .map(|request| request.id.as_str())
        .collect();
    assert_eq!(ids, ["pr", "fact"]);
    assert!(open_handoffs_for_pr(&snapshot, "", "").is_empty());
}

fn reconcile_of(c: &Case) -> Archivable {
    reconcile(&ArchivableInput {
        chat: &c.chat,
        indicator: c.indicator,
        queued: c.queued,
        item: c.item.as_ref(),
        requests: c.requests.iter().collect(),
        pr_states: c.prs.iter().map(|s| s.to_string()).collect(),
        now: now(),
    })
}

#[test]
fn reconcile_archives_only_on_a_completed_item_and_names_why_it_keeps_the_rest() {
    let mut c = Case::new();
    c.chat = chat(json!({ "lastMessageAt": "2026-01-01T00:00:00Z" }));
    // Months idle on an open item is still kept: idle time never archives.
    let kept = reconcile_of(&c);
    assert!(!kept.archivable);
    assert_eq!(kept.reason, "its work item \"t\" is not completed");
    // A merged PR or a resolved Ready to merge is not completion either.
    c.prs = vec!["MERGED"];
    assert_eq!(
        reconcile_of(&c).reason,
        "its PR is merged but its work item \"t\" is not completed"
    );
    c.prs.clear();
    c.item = Some(item("active", Some(1)));
    assert_eq!(
        reconcile_of(&c).reason,
        "its work item \"t\" was archived without being completed"
    );
    c.item = None;
    assert_eq!(
        reconcile_of(&c).reason,
        "no work item assignment, so completion cannot be confirmed"
    );
    c.item = Some(item("completed", None));
    assert!(reconcile_of(&c).archivable);
    c.requests.push(request("Action", "open"));
    assert_eq!(reconcile_of(&c).reason, "has an open Required Action");
}

#[test]
fn closeout_archives_finished_chats_and_keeps_the_rest_with_a_reason() {
    let done = chat(json!({ "id": "done" }));
    let busy = chat(json!({ "id": "busy" }));
    let open = chat(json!({ "id": "open" }));
    let (completed, active) = (item("completed", None), item("active", None));
    let input = |chat, indicator, item| ArchivableInput {
        chat,
        indicator,
        queued: false,
        item: Some(item),
        requests: Vec::new(),
        pr_states: Vec::new(),
        now: now(),
    };
    let plan = plan_closeout(&[
        input(&done, ChatIndicator::Idle, &completed),
        input(&busy, ChatIndicator::Working, &completed),
        input(&open, ChatIndicator::Idle, &active),
    ]);
    assert_eq!(plan.archive, ["done"]);
    assert_eq!(plan.keep.len(), 2);
    assert_eq!((plan.keep[0].0.as_str(), plan.keep[0].1.as_str()), ("busy", "still working"));
    assert!(plan.keep[1].1.contains("is not completed"), "{:?}", plan.keep[1]);
}

#[test]
fn the_closeout_guard_names_every_worktree_holding_work() {
    let clean = WorktreeState { path: "a".into(), ..Default::default() };
    assert_eq!(closeout_guard(std::slice::from_ref(&clean)), Ok(()));
    let dirty = WorktreeState { path: "b".into(), dirty: true, unlanded_commits: 0 };
    let ahead = WorktreeState { path: "c".into(), dirty: false, unlanded_commits: 2 };
    let both = WorktreeState { path: "d".into(), dirty: true, unlanded_commits: 1 };
    let error = closeout_guard(&[clean, dirty, ahead, both]).unwrap_err();
    assert!(error.contains("b has uncommitted changes;"), "{error}");
    assert!(error.contains("c has 2 unlanded commit(s)"), "{error}");
    assert!(error.contains("d has uncommitted changes and 1 unlanded commit(s)"), "{error}");
    assert!(!error.contains("a "), "{error}");
}

fn git_in(dir: &std::path::Path, args: &[&str]) {
    let status = mast_harness::git_command()
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
        .args(args)
        .status()
        .expect("git runs");
    assert!(status.success(), "git {args:?}");
}

#[test]
fn inspecting_a_worktree_sees_unlanded_commits_and_uncommitted_files() {
    let repo = tempfile::tempdir().unwrap();
    let dir = repo.path();
    git_in(dir, &["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("a.txt"), "a").unwrap();
    git_in(dir, &["add", "."]);
    git_in(dir, &["commit", "-q", "-m", "base"]);
    let state = inspect_worktree(dir, "main").unwrap();
    assert_eq!((state.dirty, state.unlanded_commits), (false, 0));
    assert_eq!(closeout_guard(&[state]), Ok(()));

    std::fs::write(dir.join("new.txt"), "untracked").unwrap();
    let state = inspect_worktree(dir, "main").unwrap();
    assert!(state.dirty, "an untracked file counts");
    git_in(dir, &["checkout", "-q", "-b", "work"]);
    git_in(dir, &["add", "."]);
    git_in(dir, &["commit", "-q", "-m", "unlanded"]);
    let state = inspect_worktree(dir, "main").unwrap();
    assert_eq!((state.dirty, state.unlanded_commits), (false, 1));
    assert!(closeout_guard(&[state]).is_err());

    // Landing it (the target moves to the same commit) clears the guard.
    git_in(dir, &["branch", "-f", "main", "work"]);
    assert_eq!(inspect_worktree(dir, "main").unwrap().unlanded_commits, 0);
    // A git failure is an error, never "clean".
    assert!(inspect_worktree(dir, "no-such-ref").is_err());
    assert!(inspect_worktree(&dir.join("missing"), "main").is_err());
}

#[tokio::test]
async fn the_async_inspection_reads_the_same_state_off_the_runtime() {
    let repo = tempfile::tempdir().unwrap();
    let dir = repo.path();
    git_in(dir, &["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("a.txt"), "a").unwrap();
    git_in(dir, &["add", "."]);
    git_in(dir, &["commit", "-q", "-m", "base"]);
    std::fs::write(dir.join("new.txt"), "untracked").unwrap();
    let state = inspect_worktree_async(dir.to_path_buf(), "main".into()).await.unwrap();
    assert_eq!(state, inspect_worktree(dir, "main").unwrap());
    assert!(state.dirty);
    assert!(inspect_worktree_async(dir.join("missing"), "main".into()).await.is_err());
}
