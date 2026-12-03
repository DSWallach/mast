//! The merge queue against real temporary git repositories and a real build
//! queue whose executor is a fake (no Cargo, no network).

#![allow(clippy::cloned_ref_to_slice_refs)] // assert_eq! against one-element array literals
#![allow(clippy::disallowed_methods)] // test repositories are built with plain `git`

use mast_engine::build_jobs::{
    BuildJobs, BuildJobsConfig, DiskProbe, Executor, ExitRecord, HostKind, HostProfile, Job,
    JobState, ListFilter, NewJob, Probe, StartCtx, StartError, Started, StopError,
};
use mast_engine::merge_queue::completion::{LandPlan, LandPlanResolver, land_for_completion};
use mast_engine::merge_queue::terminal::{
    InfraKind, RoutingProvenance, TerminalOutcome, TerminalResult, TerminalSink,
};
use mast_engine::merge_queue::{
    BuildOwner, BuildSpec, DocDelta, LandRequest, LandState, MergeQueue, MergeQueueError,
    NewLandRequest, ReviewVerdict, StepOutcome,
};
use mast_engine::review_dispatch::{CompletionEvent, ReviewerCandidate, select_reviewer};
use mast_engine::workspace_host::{WorkspaceHost, WorkspaceHostConfig};
use mast_proto::{HarnessId, ReasoningLevel, StandingRoleKind, WorkOutlineActor, WorkOutlineMutation};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const LEAD: &str = "mast/int/proj/lead";
const LEAD_REF: &str = "refs/heads/mast/int/proj/lead";

/// Ends every job with `exit` once one is set, and records the files each job
/// was started over.
#[derive(Default)]
struct Builder {
    exit: Mutex<Option<i32>>,
    /// Refuse to start a job, the way a host that lacks the commit does.
    start_error: Mutex<Option<String>>,
    /// Free disk the build host reports; 1000 GiB until set.
    free_gib: Mutex<Option<f64>>,
    /// The `CHANGELOG.md` (or empty) of every tree a job started in.
    trees: Mutex<Vec<(PathBuf, String)>>,
    /// The report a finished job carries, e.g. cargo's `test result:` line.
    summary: Mutex<Option<String>>,
}

impl DiskProbe for Builder {
    fn free_gib(&self, _: &HostProfile) -> Result<f64, String> {
        Ok(self.free_gib.lock().unwrap().unwrap_or(1000.0))
    }
}

impl Executor for Builder {
    fn start(&self, ctx: &StartCtx<'_>) -> Result<Started, StartError> {
        if let Some(why) = self.start_error.lock().unwrap().clone() {
            return Err(StartError::Failed(why));
        }
        let cwd = PathBuf::from(&ctx.job.cwd);
        let changelog = std::fs::read_to_string(cwd.join("CHANGELOG.md")).unwrap_or_default();
        self.trees.lock().unwrap().push((cwd, changelog));
        Ok(Started {
            pid: Some(1),
            pgid: matches!(ctx.host.kind, HostKind::Local { .. }).then_some(1),
            ..Started::default()
        })
    }
    fn probe(&self, _: &Job) -> Probe {
        match *self.exit.lock().unwrap() {
            Some(code) => Probe::Exited(ExitRecord {
                version: 1,
                exit_code: Some(code),
                summary: self.summary.lock().unwrap().clone(),
                ..ExitRecord::default()
            }),
            None => Probe::Running {
                waiting_for_lock: false,
                pid: None,
            },
        }
    }
    fn stop(&self, _: &Job, _: u32) -> Result<(), StopError> {
        Ok(())
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn commit(dir: &Path, files: &[(&str, &str)], message: &str) -> String {
    for (path, text) in files {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

struct Fixture {
    _temp: tempfile::TempDir,
    repo: PathBuf,
    root: PathBuf,
    base: String,
    builder: Arc<Builder>,
    builds: BuildJobs,
    queue: MergeQueue,
}

fn open(root: &Path, builder: &Arc<Builder>) -> (BuildJobs, MergeQueue) {
    open_with_host(root, builder, HostProfile::local(root.to_path_buf()))
}

fn open_with_host(root: &Path, builder: &Arc<Builder>, host: HostProfile) -> (BuildJobs, MergeQueue) {
    let host_id = host.id.clone();
    let config = BuildJobsConfig::new(root.join("builds"), vec![host]);
    let builds = BuildJobs::builder(config)
        .executor(&host_id, builder.clone())
        .disk(builder.clone())
        .open()
        .unwrap();
    let queue = MergeQueue::open(&root.join("queue"), builds.clone()).unwrap();
    (builds, queue)
}

impl Fixture {
    fn new(files: &[(&str, &str)]) -> Self {
        Self::on_host(files, |root| HostProfile::local(root.to_path_buf()))
    }

    fn on_host(files: &[(&str, &str)], host: impl FnOnce(&Path) -> HostProfile) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let root = temp.path().join("engine");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        let mut all = vec![("a.txt", "one\n")];
        all.extend_from_slice(files);
        let base = commit(&repo, &all, "base");
        let builder = Arc::new(Builder::default());
        let (builds, queue) = open_with_host(&root, &builder, host(&root));
        Self {
            _temp: temp,
            repo,
            root,
            base,
            builder,
            builds,
            queue,
        }
    }

    /// A commit on a new branch off the base; `main` stays checked out.
    fn branch(&self, name: &str, files: &[(&str, &str)]) -> String {
        git(&self.repo, &["checkout", "-q", "-b", name, &self.base]);
        let sha = commit(&self.repo, files, name);
        git(&self.repo, &["checkout", "-q", "main"]);
        sha
    }

    fn request(&self, item: &str, sha: &str, fragment: Option<&str>) -> NewLandRequest {
        NewLandRequest {
            repo: self.repo.clone(),
            project_id: "proj".into(),
            work_item_id: item.into(),
            branch: format!("work/{item}"),
            tested_sha: sha.into(),
            base_ref: self.base.clone(),
            target_ref: LEAD.into(),
            changelog_fragment: fragment.map(str::to_owned),
            doc_deltas: vec![DocDelta {
                path: "ARCHITECTURE.md".into(),
                note: format!("note from {item}"),
            }],
            build: BuildSpec {
                argv: vec!["true".into()],
                timeout_secs: None,
                awaiting_approval: false,
            },
            owner: BuildOwner {
                chat_id: "chat".into(),
                space_id: "space".into(),
                device_id: "device".into(),
            },
            routing: Some(routing(false)),
        }
    }

    /// Record every terminal result from now on.
    fn sink(&self) -> Arc<RecordingSink> {
        let sink = Arc::new(RecordingSink::default());
        self.queue.set_terminal_sink(sink.clone());
        sink
    }

    /// Run the merge queue and the build queue until neither moves.
    fn drive(&self) {
        for _ in 0..4 {
            self.queue.tick();
            self.builds.tick();
            self.builds.tick();
        }
    }

    fn state(&self, request: &LandRequest) -> LandRequest {
        self.queue.get(&request.id).unwrap()
    }

    fn target(&self) -> Option<String> {
        let out = git(
            &self.repo,
            &["for-each-ref", "--format=%(objectname)", LEAD_REF],
        );
        (!out.is_empty()).then_some(out)
    }

    fn show(&self, revision: &str) -> String {
        git(&self.repo, &["show", revision])
    }

    /// Nothing of the queue's is left in the repository.
    fn assert_clean(&self) {
        let worktrees = git(&self.repo, &["worktree", "list", "--porcelain"]);
        assert_eq!(worktrees.matches("worktree ").count(), 1, "{worktrees}");
        assert_eq!(git(&self.repo, &["for-each-ref", "refs/mast"]), "");
        assert_eq!(git(&self.repo, &["status", "--porcelain"]), "");
    }
}

fn routing(experiment_pinned: bool) -> RoutingProvenance {
    RoutingProvenance {
        harness: HarnessId::ClaudeCode,
        model: Some("claude-sonnet-5-5".into()),
        effort: Some(ReasoningLevel::High),
        experiment_pinned,
    }
}

/// Keeps every terminal result, and fails the test on a second result for one
/// attempt: the queue promises exactly one per terminal transition.
#[derive(Default)]
struct RecordingSink {
    results: Mutex<Vec<TerminalResult>>,
}

impl TerminalSink for RecordingSink {
    fn record(&self, result: &TerminalResult) {
        let mut results = self.results.lock().unwrap();
        assert!(
            results
                .iter()
                .all(|seen| seen.attempt_id != result.attempt_id),
            "a second terminal result for attempt {}: {result:?}",
            result.attempt_id
        );
        results.push(result.clone());
    }
}

impl RecordingSink {
    fn all(&self) -> Vec<TerminalResult> {
        self.results.lock().unwrap().clone()
    }

    fn only(&self) -> TerminalResult {
        let all = self.all();
        assert_eq!(all.len(), 1, "{all:?}");
        all.into_iter().next().unwrap()
    }
}

fn approve(sha: &str) -> ReviewVerdict {
    ReviewVerdict {
        approved: true,
        reviewed_sha: sha.into(),
        reviewer_chat_id: "reviewer".into(),
        summary: "looks right".into(),
    }
}

#[test]
fn a_clean_merge_lands_after_build_and_review() {
    let f = Fixture::new(&[]);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let request = f
        .queue
        .submit(f.request("item-1", &sha[..12], None))
        .unwrap();
    assert_eq!(request.state, LandState::Queued);
    assert_eq!(request.tested_sha, sha);
    assert!(request.conflict_check.as_ref().unwrap().is_clean());

    f.drive();
    let building = f.state(&request);
    assert_eq!(building.state, LandState::Building, "{:?}", building.reason);
    assert_eq!(f.target(), None);

    *f.builder.exit.lock().unwrap() = Some(0);
    f.drive();
    let waiting = f.state(&request);
    assert_eq!(
        waiting.state,
        LandState::AwaitingReview,
        "{:?}",
        waiting.reason
    );
    assert_eq!(f.target(), None, "no verdict, no land");
    assert_eq!(f.queue.landed("item-1").unwrap(), None);

    assert!(
        f.queue
            .record_verdict(&request.id, approve("abcdef1234"))
            .is_err()
    );
    f.queue.record_verdict(&request.id, approve(&sha)).unwrap();
    f.drive();
    let landed = f.state(&request);
    assert_eq!(landed.state, LandState::Landed, "{:?}", landed.reason);
    let candidate = landed.candidate_sha.clone().unwrap();
    assert_eq!(f.target().as_deref(), Some(candidate.as_str()));
    assert_eq!(
        git(&f.repo, &["log", "-1", "--format=%P", &candidate]),
        format!("{} {sha}", f.base)
    );
    assert_eq!(git(&f.repo, &["rev-parse", "main"]), f.base);
    let record = f.queue.landed("item-1").unwrap().unwrap();
    assert_eq!(record.landed_sha, candidate);
    assert_eq!(record.target_ref, LEAD_REF);
    assert_eq!(record.doc_deltas[0].note, "note from item-1");
    assert!(f.queue.cancel(&request.id, "late").is_err());
    // Submitting the landed commit again is the same request.
    let again = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    assert_eq!(again.id, request.id);
    f.assert_clean();
}

#[test]
fn a_conflict_is_reported_on_submit_without_touching_anything() {
    let f = Fixture::new(&[]);
    let theirs = f.branch("theirs", &[("a.txt", "theirs\n")]);
    let ours = f.branch("ours", &[("a.txt", "ours\n")]);
    git(&f.repo, &["update-ref", LEAD_REF, &ours]);
    let request = f.queue.submit(f.request("item-1", &theirs, None)).unwrap();
    assert_eq!(request.state, LandState::Conflicted);
    let check = request.conflict_check.clone().unwrap();
    assert_eq!(check.paths, vec!["a.txt".to_string()]);
    assert_eq!(check.target_sha, ours);
    assert!(request.reason.unwrap().contains("a.txt"));
    assert!(f.queue.tick().is_empty());
    assert_eq!(f.target(), Some(ours));
    assert!(f.builds.list(&ListFilter::default()).unwrap().is_empty());
    f.assert_clean();
}

#[test]
fn a_moved_target_fails_the_swap_and_requeues_without_clobbering() {
    let f = Fixture::new(&[]);
    git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let other = f.branch("other", &[("other.txt", "2\n")]);
    let request = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    *f.builder.exit.lock().unwrap() = Some(0);
    f.drive();
    let waiting = f.state(&request);
    assert_eq!(waiting.state, LandState::AwaitingReview);
    let stale = waiting.candidate_sha.clone().unwrap();

    // Someone else advances the target after the build.
    git(&f.repo, &["update-ref", LEAD_REF, &other]);
    // A review of the stale merge commit does not carry over to the next one.
    f.queue
        .record_verdict(&request.id, approve(&stale))
        .unwrap();
    let outcomes = f.queue.tick();
    assert_eq!(
        outcomes,
        vec![StepOutcome::Advanced {
            request_id: request.id.clone(),
            state: LandState::Queued
        }]
    );
    assert_eq!(f.target(), Some(other.clone()), "the ref is not clobbered");
    let queued = f.state(&request);
    assert_eq!((queued.attempts, queued.verdict.clone()), (1, None));
    assert!(queued.reason.unwrap().contains("moved"));

    f.drive();
    assert_eq!(f.state(&request).state, LandState::AwaitingReview);
    assert_eq!(f.target(), Some(other.clone()));
    f.queue.record_verdict(&request.id, approve(&sha)).unwrap();
    f.drive();
    let landed = f.state(&request);
    assert_eq!(landed.state, LandState::Landed, "{:?}", landed.reason);
    let head = f.target().unwrap();
    assert_ne!(head, stale);
    assert_eq!(f.show(&format!("{head}:one.txt")), "1");
    assert_eq!(f.show(&format!("{head}:other.txt")), "2");
    f.assert_clean();
}

#[test]
fn a_failed_build_leaves_the_target_and_frees_the_lane() {
    let f = Fixture::new(&[]);
    git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
    let bad = f.branch("bad", &[("bad.txt", "x\n")]);
    let next = f.branch("next", &[("next.txt", "y\n")]);
    let first = f.queue.submit(f.request("item-1", &bad, None)).unwrap();
    let second = f.queue.submit(f.request("item-2", &next, None)).unwrap();
    // An early approval does not excuse the build.
    f.queue.record_verdict(&first.id, approve(&bad)).unwrap();
    f.drive();
    assert_eq!(f.state(&first).state, LandState::Building);
    assert_eq!(
        f.state(&second).state,
        LandState::Queued,
        "one land per target"
    );

    *f.builder.exit.lock().unwrap() = Some(101);
    f.builds.tick();
    f.queue.tick();
    let failed = f.state(&first);
    assert_eq!(failed.state, LandState::Failed);
    assert!(failed.reason.unwrap().contains("exit 101"));
    assert_eq!(f.target(), Some(f.base.clone()));
    assert_eq!(f.queue.landed("item-1").unwrap(), None);
    assert_eq!(f.state(&second).state, LandState::Building);
    // A failed commit may be tried again.
    let retry = f.queue.submit(f.request("item-1", &bad, None)).unwrap();
    assert_ne!(retry.id, first.id);
    f.queue.cancel(&retry.id, "not needed").unwrap();
    f.queue.cancel(&second.id, "not needed").unwrap();
    f.assert_clean();
}

#[test]
fn a_rejected_review_leaves_the_target() {
    let f = Fixture::new(&[]);
    git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let request = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    let choice = select_reviewer(
        HarnessId::ClaudeCode,
        None,
        &[ReviewerCandidate {
            harness: HarnessId::ClaudeCode,
            model: None,
        }],
    )
    .unwrap();
    f.queue
        .assign_reviewer(&request.id, choice.clone())
        .unwrap();
    assert_eq!(f.state(&request).reviewer, Some(choice));
    *f.builder.exit.lock().unwrap() = Some(0);
    f.drive();
    let mut verdict = approve(&sha);
    verdict.approved = false;
    verdict.summary = "drops data".into();
    f.queue.record_verdict(&request.id, verdict).unwrap();
    f.drive();
    let rejected = f.state(&request);
    assert_eq!(rejected.state, LandState::Rejected);
    assert!(rejected.reason.unwrap().contains("drops data"));
    assert_eq!(f.target(), Some(f.base.clone()));
    assert_eq!(f.queue.landed("item-1").unwrap(), None);
    // Submitting it again does not escape the rejection.
    let again = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    assert_eq!(
        (again.id, again.state),
        (request.id.clone(), LandState::Rejected)
    );
    assert!(f.queue.record_verdict(&request.id, approve(&sha)).is_err());
    f.assert_clean();
}

#[test]
fn two_changelog_fragments_fold_into_the_built_commits() {
    let f = Fixture::new(&[(
        "CHANGELOG.md",
        "# Changelog\n\n## Unreleased\n\n## 0.1\n\n- Old\n",
    )]);
    // One fragment comes with the request, one as the branch's own file.
    let one = f.branch("one", &[("one.txt", "1\n")]);
    let two = f.branch(
        "two",
        &[
            ("two.txt", "2\n"),
            ("docs/changelog.d/item-2.md", "Add two.\n"),
        ],
    );
    let first = f
        .queue
        .submit(f.request("item-1", &one, Some("Add one.")))
        .unwrap();
    let second = f.queue.submit(f.request("item-2", &two, None)).unwrap();
    for (request, sha) in [(&first, &one), (&second, &two)] {
        f.queue.record_verdict(&request.id, approve(sha)).unwrap();
    }
    *f.builder.exit.lock().unwrap() = Some(0);
    f.drive();
    f.drive();
    for request in [&first, &second] {
        let landed = f.state(request);
        assert_eq!(landed.state, LandState::Landed, "{:?}", landed.reason);
    }
    let head = f.target().unwrap();
    let expected = "# Changelog\n\n## Unreleased\n\n- Add one.\n- Add two.\n\n## 0.1\n\n- Old";
    assert_eq!(f.show(&format!("{head}:CHANGELOG.md")), expected);
    assert_eq!(
        git(&f.repo, &["ls-tree", "-r", "--name-only", &head, "docs"]),
        "",
        "the folded fragment file is removed"
    );
    // What was built already had the folded changelog.
    let trees = f.builder.trees.lock().unwrap();
    assert_eq!(trees.len(), 2);
    assert_eq!(trees[1].1.trim_end(), expected);
    drop(trees);
    f.assert_clean();
}

#[test]
fn a_repository_without_a_changelog_keeps_fragment_files() {
    let f = Fixture::new(&[]);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let request = f
        .queue
        .submit(f.request("item-1", &sha, Some("Add one.")))
        .unwrap();
    f.queue.record_verdict(&request.id, approve(&sha)).unwrap();
    *f.builder.exit.lock().unwrap() = Some(0);
    f.drive();
    let head = f.target().unwrap();
    assert_eq!(
        f.show(&format!("{head}:docs/changelog.d/item-1.md")),
        "- Add one."
    );
    f.assert_clean();
}

#[test]
fn the_queue_survives_a_reopen() {
    let mut f = Fixture::new(&[]);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let request = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    f.drive();
    let before = f.state(&request);
    assert_eq!(before.state, LandState::Building);

    let (builds, queue) = open(&f.root, &f.builder);
    f.builds = builds;
    f.queue = queue;
    assert_eq!(f.queue.list().unwrap(), vec![before]);
    *f.builder.exit.lock().unwrap() = Some(0);
    f.drive();
    f.queue.record_verdict(&request.id, approve(&sha)).unwrap();

    let (builds, queue) = open(&f.root, &f.builder);
    f.builds = builds;
    f.queue = queue;
    f.drive();
    assert_eq!(f.state(&request).state, LandState::Landed);

    let (_, queue) = open(&f.root, &f.builder);
    let record = queue.landed("item-1").unwrap().unwrap();
    assert_eq!(Some(record.landed_sha), f.target());
    f.assert_clean();
}

#[test]
fn a_checked_out_target_is_not_moved_until_it_is_free() {
    let f = Fixture::new(&[]);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let mut new = f.request("item-1", &sha, None);
    new.target_ref = "main".into();
    let request = f.queue.submit(new).unwrap();
    f.queue.record_verdict(&request.id, approve(&sha)).unwrap();
    *f.builder.exit.lock().unwrap() = Some(0);
    f.drive();
    let held = f.state(&request);
    assert_eq!(held.state, LandState::AwaitingReview);
    assert!(held.reason.unwrap().contains("checked out"));
    assert_eq!(git(&f.repo, &["rev-parse", "main"]), f.base);

    git(&f.repo, &["checkout", "-q", "--detach"]);
    f.drive();
    let landed = f.state(&request);
    assert_eq!(landed.state, LandState::Landed, "{:?}", landed.reason);
    assert_eq!(
        Some(git(&f.repo, &["rev-parse", "main"])),
        landed.candidate_sha
    );
    f.assert_clean();
}

/// Whatever the exit status.
fn try_git(dir: &Path, args: &[&str]) -> bool {
    std::process::Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .output()
        .unwrap()
        .status
        .success()
}

/// Put the row back to what it was between the enqueue and the store write.
fn forget_the_enqueue(f: &Fixture, id: &str) {
    let db = rusqlite::Connection::open(f.root.join("queue/merge-queue.sqlite3")).unwrap();
    let changed = db
        .execute(
            "UPDATE requests SET state='queued',
               data=json_set(data, '$.state', 'queued', '$.buildJobId', NULL) WHERE id=?1",
            [id],
        )
        .unwrap();
    assert_eq!(changed, 1);
}

#[test]
fn a_crash_after_the_enqueue_finds_the_same_build() {
    let mut f = Fixture::new(&[]);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let request = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    f.queue.tick();
    let before = f.state(&request);
    assert_eq!(before.state, LandState::Building);
    forget_the_enqueue(&f, &request.id);

    let (builds, queue) = open(&f.root, &f.builder);
    f.builds = builds;
    f.queue = queue;
    f.queue.tick();
    let after = f.state(&request);
    assert_eq!(after.state, LandState::Building, "{:?}", after.reason);
    assert_eq!(after.candidate_sha, before.candidate_sha);
    assert_eq!(after.build_job_id, before.build_job_id);
    assert_eq!(f.builds.list(&ListFilter::default()).unwrap().len(), 1);
    f.queue.cancel(&request.id, "done").unwrap();
    f.assert_clean();
}

#[test]
fn an_outdated_build_stops_before_its_folder_is_used_again() {
    let f = Fixture::new(&[]);
    git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let other = f.branch("other", &[("other.txt", "2\n")]);
    let request = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    f.queue.tick();
    f.builds.tick();
    let before = f.state(&request);
    let old_job = before.build_job_id.clone().unwrap();
    let scratch = f.builder.trees.lock().unwrap()[0].0.clone();
    forget_the_enqueue(&f, &request.id);
    git(&f.repo, &["update-ref", LEAD_REF, &other]);

    f.queue.tick();
    let waiting = f.state(&request);
    assert_eq!(waiting.state, LandState::Queued);
    assert!(waiting.reason.unwrap().contains("outdated merge to stop"));
    assert_eq!(waiting.candidate_sha, before.candidate_sha);
    assert!(scratch.exists());
    assert_eq!(f.builds.list(&ListFilter::default()).unwrap().len(), 1);

    *f.builder.exit.lock().unwrap() = Some(1);
    f.builds.tick();
    assert!(f.builds.get(&old_job).unwrap().state.is_terminal());
    *f.builder.exit.lock().unwrap() = None;
    f.queue.tick();
    let rebuilt = f.state(&request);
    assert_eq!(rebuilt.state, LandState::Building, "{:?}", rebuilt.reason);
    assert_ne!(rebuilt.candidate_sha, before.candidate_sha);
    assert_ne!(rebuilt.build_job_id, Some(old_job));
    f.queue.cancel(&request.id, "done").unwrap();
    f.assert_clean();
}

#[test]
fn a_cancelled_builds_folder_stays_until_the_build_ends() {
    let f = Fixture::new(&[]);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let request = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    f.queue.tick();
    f.builds.tick();
    let scratch = f.builder.trees.lock().unwrap()[0].0.clone();
    f.queue.cancel(&request.id, "withdrawn").unwrap();
    f.queue.tick();
    assert!(scratch.exists(), "the build may still be writing");
    *f.builder.exit.lock().unwrap() = Some(1);
    f.builds.tick();
    f.queue.tick();
    assert!(!scratch.exists());
    f.assert_clean();
}

/// Use up the owner chat's build quota; returns the jobs to cancel.
fn fill_the_build_queue(f: &Fixture) -> Vec<String> {
    (0..4)
        .map(|i| {
            f.builds
                .enqueue(NewJob {
                    op_id: format!("filler-{i}"),
                    chat_id: "chat".into(),
                    space_id: "space".into(),
                    device_id: "device".into(),
                    worktree_key: format!("filler-{i}"),
                    cwd: f.repo.to_string_lossy().into_owned(),
                    argv: vec!["true".into(), i.to_string()],
                    ..NewJob::default()
                })
                .unwrap()
                .job
                .id
        })
        .collect()
}

#[test]
fn a_full_build_queue_is_retried_with_the_same_merge() {
    let f = Fixture::new(&[]);
    let fillers = fill_the_build_queue(&f);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let request = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    f.queue.tick();
    let held = f.state(&request);
    assert_eq!(held.state, LandState::Queued);
    assert!(held.reason.unwrap().contains("could not be queued"));
    for id in fillers {
        f.builds.cancel(&id, None).unwrap();
    }
    f.queue.tick();
    let building = f.state(&request);
    assert_eq!(building.state, LandState::Building, "{:?}", building.reason);
    assert_eq!(building.candidate_sha, held.candidate_sha);
    f.queue.cancel(&request.id, "done").unwrap();
    f.assert_clean();
}

/// A request built, approved and ready to move `LEAD_REF`.
fn ready_to_land(f: &Fixture) -> LandRequest {
    git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let request = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    *f.builder.exit.lock().unwrap() = Some(0);
    f.drive();
    f.queue.record_verdict(&request.id, approve(&sha)).unwrap();
    f.state(&request)
}

#[test]
fn a_ref_moved_before_the_store_write_is_recorded_as_landed() {
    let f = Fixture::new(&[]);
    let ready = ready_to_land(&f);
    let candidate = ready.candidate_sha.clone().unwrap();
    git(&f.repo, &["update-ref", LEAD_REF, &candidate]);
    // Even a cancel cannot deny what is already in the target.
    let after = f.queue.cancel(&ready.id, "too late").unwrap();
    assert_eq!(after.state, LandState::Landed);
    assert_eq!(
        f.queue.landed("item-1").unwrap().unwrap().landed_sha,
        candidate
    );
    f.assert_clean();
}

#[test]
fn a_cancel_after_the_land_reports_already_landed_and_changes_nothing() {
    use mast_engine::merge_queue::CancelOutcome;
    let f = Fixture::new(&[]);
    let ready = ready_to_land(&f);
    f.drive();
    let landed = f.state(&ready);
    assert_eq!(landed.state, LandState::Landed);
    let tip = f.target();
    for _ in 0..2 {
        match f.queue.cancel_checked(&ready.id, "late").unwrap() {
            CancelOutcome::AlreadyLanded(request) => assert_eq!(request.state, LandState::Landed),
            other => panic!("expected AlreadyLanded, got {other:?}"),
        }
    }
    assert_eq!(f.target(), tip);
    assert_eq!(f.state(&ready).state, LandState::Landed);
    f.assert_clean();
}

#[test]
fn a_cancel_of_an_unfinished_request_still_cancels_and_a_landed_ref_wins() {
    use mast_engine::merge_queue::CancelOutcome;
    let f = Fixture::new(&[]);
    let ready = ready_to_land(&f);
    let candidate = ready.candidate_sha.clone().unwrap();
    git(&f.repo, &["update-ref", LEAD_REF, &candidate]);
    assert!(matches!(f.queue.cancel_checked(&ready.id, "x").unwrap(), CancelOutcome::AlreadyLanded(_)));
    let g = Fixture::new(&[]);
    let sha = g.branch("one", &[("one.txt", "1\n")]);
    let request = g.queue.submit(g.request("item-1", &sha, None)).unwrap();
    assert!(matches!(g.queue.cancel_checked(&request.id, "x").unwrap(), CancelOutcome::Cancelled(r) if r.state == LandState::Cancelled));
}

#[test]
fn overlapping_ticks_make_one_transition_and_one_merge() {
    let f = Fixture::new(&[]);
    let ready = ready_to_land(&f);
    assert_eq!(f.state(&ready).state, LandState::AwaitingReview);
    let (a, b) = std::thread::scope(|scope| {
        let first = scope.spawn(|| f.queue.tick());
        let second = scope.spawn(|| f.queue.tick());
        (first.join().unwrap(), second.join().unwrap())
    });
    let _ = (a, b);
    assert_eq!(f.state(&ready).state, LandState::Landed);
    let tip = f.target().unwrap();
    // A further tick finds nothing to do and does not merge again.
    assert!(f.queue.tick().is_empty());
    assert_eq!(f.target().unwrap(), tip);
    assert_eq!(f.queue.landings("item-1").unwrap().len(), 1);
    f.assert_clean();
}

#[test]
fn a_refused_ref_update_waits_when_the_target_has_not_moved() {
    let f = Fixture::new(&[]);
    let ready = ready_to_land(&f);
    let lock = f.repo.join(".git").join(format!("{LEAD_REF}.lock"));
    std::fs::write(&lock, "").unwrap();
    f.queue.tick();
    let held = f.state(&ready);
    assert_eq!((held.state, held.attempts), (LandState::AwaitingReview, 0));
    assert!(held.reason.unwrap().contains("could not be updated"));
    std::fs::remove_file(lock).unwrap();
    f.queue.tick();
    assert_eq!(f.state(&ready).state, LandState::Landed);
    f.assert_clean();
}

#[test]
fn a_branch_held_by_a_rebase_or_bisect_is_not_moved() {
    let f = Fixture::new(&[]);
    let lead = f.branch("lead-work", &[("a.txt", "lead\n")]);
    f.branch("clash", &[("a.txt", "clash\n")]);
    git(&f.repo, &["update-ref", LEAD_REF, &lead]);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let request = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    f.queue.record_verdict(&request.id, approve(&sha)).unwrap();
    *f.builder.exit.lock().unwrap() = Some(0);

    let other = f.root.join("user-worktree");
    git(
        &f.repo,
        &["worktree", "add", "-q", other.to_str().unwrap(), LEAD],
    );
    assert!(!try_git(&other, &["rebase", "clash"]), "the rebase pauses");
    let listing = git(&f.repo, &["worktree", "list", "--porcelain"]);
    assert!(!listing.contains(LEAD_REF), "{listing}");
    f.drive();
    let held = f.state(&request);
    assert_eq!(held.state, LandState::AwaitingReview, "{:?}", held.reason);
    assert!(held.reason.unwrap().contains("rebase"));
    assert_eq!(f.target(), Some(lead.clone()));

    git(&other, &["rebase", "--abort"]);
    git(&other, &["bisect", "start"]);
    git(&other, &["checkout", "-q", "--detach"]);
    f.drive();
    assert!(f.state(&request).reason.unwrap().contains("bisect"));
    assert_eq!(f.target(), Some(lead));

    git(
        &f.repo,
        &["worktree", "remove", "--force", other.to_str().unwrap()],
    );
    f.drive();
    let landed = f.state(&request);
    assert_eq!(landed.state, LandState::Landed, "{:?}", landed.reason);
    f.assert_clean();
}

#[test]
fn a_conflict_that_appears_after_an_earlier_land_is_reported() {
    let f = Fixture::new(&[]);
    let one = f.branch("one", &[("a.txt", "first\n")]);
    let two = f.branch("two", &[("a.txt", "second\n")]);
    let first = f.queue.submit(f.request("item-1", &one, None)).unwrap();
    let second = f.queue.submit(f.request("item-2", &two, None)).unwrap();
    assert_eq!(second.state, LandState::Queued);
    f.queue.record_verdict(&first.id, approve(&one)).unwrap();
    *f.builder.exit.lock().unwrap() = Some(0);
    f.drive();
    assert_eq!(f.state(&first).state, LandState::Landed);
    let late = f.state(&second);
    assert_eq!(late.state, LandState::Conflicted, "{:?}", late.reason);
    assert_eq!(
        late.conflict_check.unwrap().paths,
        vec!["a.txt".to_string()]
    );
    assert_eq!(f.target(), f.state(&first).candidate_sha);
    f.assert_clean();
}

#[test]
fn a_deleted_integration_branch_is_not_made_again() {
    let f = Fixture::new(&[]);
    let one = f.branch("one", &[("one.txt", "1\n")]);
    let two = f.branch("two", &[("two.txt", "2\n")]);
    let first = f.queue.submit(f.request("item-1", &one, None)).unwrap();
    let second = f.queue.submit(f.request("item-2", &two, None)).unwrap();
    f.queue.record_verdict(&first.id, approve(&one)).unwrap();
    *f.builder.exit.lock().unwrap() = Some(0);
    for _ in 0..6 {
        if f.state(&first).state == LandState::Landed {
            break;
        }
        // One step at a time, so the second request has not been merged yet.
        let repo = first.repo.clone();
        f.queue.step(&repo, LEAD_REF).unwrap();
        f.builds.tick();
        f.builds.tick();
    }
    assert_eq!(f.state(&first).state, LandState::Landed);
    git(&f.repo, &["update-ref", "-d", LEAD_REF]);
    f.drive();
    let failed = f.state(&second);
    assert_eq!(failed.state, LandState::Failed, "{:?}", failed.reason);
    assert!(failed.reason.unwrap().contains("was deleted"));
    assert_eq!(f.target(), None);
    assert!(f.queue.submit(f.request("item-2", &two, None)).is_err());
    f.assert_clean();
}

#[test]
fn a_repeat_submit_with_other_inputs_is_refused() {
    let f = Fixture::new(&[]);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let request = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    let same = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    assert_eq!(same.id, request.id);
    let error = f
        .queue
        .submit(f.request("item-1", &sha, Some("New words")))
        .unwrap_err();
    assert!(error.to_string().contains("different inputs"), "{error}");
    let mut other_build = f.request("item-1", &sha, None);
    other_build.build.argv = vec!["false".into()];
    assert!(f.queue.submit(other_build).is_err());
    assert_eq!(f.queue.list().unwrap().len(), 1);
}

#[test]
fn a_lane_whose_repository_is_gone_can_be_forced_free() {
    let f = Fixture::new(&[]);
    let ready = ready_to_land(&f);
    std::fs::rename(&f.repo, f.repo.with_file_name("moved")).unwrap();
    f.queue.tick();
    assert_eq!(f.state(&ready).state, LandState::AwaitingReview);
    assert!(f.queue.cancel(&ready.id, "stuck").is_err());
    let forced = f.queue.force_cancel(&ready.id, "stuck").unwrap();
    assert_eq!(forced.state, LandState::Cancelled);
    let reason = forced.reason.unwrap();
    assert!(reason.contains("landing status unverifiable"), "{reason}");
}

#[test]
fn two_lands_of_one_item_keep_both_entries() {
    let f = Fixture::new(&[]);
    let one = f.branch("one", &[("one.txt", "1\n")]);
    let two = f.branch("two", &[("two.txt", "2\n")]);
    *f.builder.exit.lock().unwrap() = Some(0);
    for (sha, entry) in [(&one, "The feature."), (&two, "A follow-up.")] {
        let request = f
            .queue
            .submit(f.request("item-1", sha, Some(entry)))
            .unwrap();
        f.queue.record_verdict(&request.id, approve(sha)).unwrap();
        f.drive();
        assert_eq!(f.state(&request).state, LandState::Landed);
    }
    let head = f.target().unwrap();
    assert_eq!(
        f.show(&format!("{head}:docs/changelog.d/item-1.md")),
        "- The feature.\n- A follow-up."
    );
    assert_eq!(f.queue.landings("item-1").unwrap().len(), 2);
    f.assert_clean();
}

#[test]
fn an_approval_of_a_replaced_merge_commit_does_not_land_the_new_one() {
    let f = Fixture::new(&[]);
    git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
    let fillers = fill_the_build_queue(&f);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let other = f.branch("other", &[("other.txt", "2\n")]);
    let request = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    f.queue.tick();
    let held = f.state(&request);
    assert_eq!(held.state, LandState::Queued);
    let first = held.candidate_sha.clone().unwrap();
    f.queue
        .record_verdict(&request.id, approve(&first))
        .unwrap();

    git(&f.repo, &["update-ref", LEAD_REF, &other]);
    for id in fillers {
        f.builds.cancel(&id, None).unwrap();
    }
    *f.builder.exit.lock().unwrap() = Some(0);
    f.drive();
    let rebuilt = f.state(&request);
    assert_eq!(
        rebuilt.state,
        LandState::AwaitingReview,
        "{:?}",
        rebuilt.reason
    );
    assert_ne!(rebuilt.candidate_sha, Some(first.clone()));
    assert_eq!(rebuilt.verdict, None);
    assert_eq!(f.target(), Some(other));
    assert!(
        f.queue
            .record_verdict(&request.id, approve(&first))
            .is_err()
    );
    f.queue.cancel(&request.id, "done").unwrap();
    f.assert_clean();
}

#[test]
fn a_build_being_given_up_is_not_reused_when_the_target_moves_back() {
    let f = Fixture::new(&[]);
    git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let other = f.branch("other", &[("other.txt", "2\n")]);
    let request = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    f.queue.tick();
    f.builds.tick();
    let old_job = f.state(&request).build_job_id.unwrap();
    forget_the_enqueue(&f, &request.id);
    git(&f.repo, &["update-ref", LEAD_REF, &other]);
    f.queue.tick();

    git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
    f.queue.tick();
    let waiting = f.state(&request);
    assert_eq!(waiting.state, LandState::Queued, "{:?}", waiting.reason);
    assert!(waiting.reason.unwrap().contains("to stop"));

    *f.builder.exit.lock().unwrap() = Some(1);
    f.builds.tick();
    *f.builder.exit.lock().unwrap() = None;
    f.queue.tick();
    let rebuilt = f.state(&request);
    assert_eq!(rebuilt.state, LandState::Building, "{:?}", rebuilt.reason);
    assert_ne!(rebuilt.build_job_id, Some(old_job));
    f.queue.cancel(&request.id, "done").unwrap();
    f.assert_clean();
}

#[test]
fn a_forced_cancel_does_not_hide_a_landing_it_could_not_save() {
    let f = Fixture::new(&[]);
    let ready = ready_to_land(&f);
    let candidate = ready.candidate_sha.clone().unwrap();
    git(&f.repo, &["update-ref", LEAD_REF, &candidate]);
    let db = rusqlite::Connection::open(f.root.join("queue/merge-queue.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER refuse BEFORE INSERT ON landings
           BEGIN SELECT RAISE(ABORT, 'disk full'); END",
    )
    .unwrap();
    let error = f.queue.force_cancel(&ready.id, "stuck").unwrap_err();
    assert!(error.to_string().contains("disk full"), "{error}");
    assert_eq!(f.state(&ready).state, LandState::AwaitingReview);
    db.execute_batch("DROP TRIGGER refuse").unwrap();
    let landed = f.queue.force_cancel(&ready.id, "stuck").unwrap();
    assert_eq!(landed.state, LandState::Landed);
    f.assert_clean();
}

#[test]
fn landing_mcp_tool_code_without_docs_mcp_owes_the_doc() {
    use mast_engine::living_docs::land::merge_queue_hook;
    use mast_engine::living_docs::{DocDriftStatus, LivingDocStore, default_seed_rules, seed_rows};

    let f = Fixture::new(&[
        ("docs/mcp.md", "# MCP\n"),
        ("crates/mcp/src/tools/echo.rs", "// echo\n"),
    ]);
    let data = tempfile::tempdir().unwrap();
    let store = Arc::new(LivingDocStore::open(data.path()).unwrap());
    store
        .update("proj", |ledger| {
            seed_rows(&mut ledger.rows, default_seed_rules(), "item", |path| {
                let spec = format!("{}:{path}", f.base);
                try_git(&f.repo, &["cat-file", "-e", &spec])
                    .then(|| git(&f.repo, &["rev-parse", &spec]))
            });
        })
        .unwrap();
    // Install the real wiring (marker, worker, restart recovery), then hold
    // back the hook's delivery so the land can be seen before its debt is applied.
    let real = merge_queue_hook(&f.queue, store.clone());
    let held: Arc<Mutex<Vec<(mast_engine::merge_queue::LandRequest, mast_engine::merge_queue::LandedRecord)>>> = Arc::default();
    let sink = held.clone();
    f.queue.set_land_hook(Arc::new(move |request, landing| {
        sink.lock().unwrap().push((request.clone(), landing.clone()));
    }));
    let docs = |store: &LivingDocStore| {
        store
            .ledger("proj")
            .rows
            .into_iter()
            .find(|row| row.doc_id == "repo:docs/mcp.md")
            .unwrap()
    };
    let wait_until = |what: &str, done: &dyn Fn() -> bool| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "{what}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    };
    assert_eq!(docs(&store).drift_status, DocDriftStatus::Fresh);

    let sha = f.branch("tool", &[("crates/mcp/src/tools/echo.rs", "// echo 2\n")]);
    let request = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    f.drive();
    *f.builder.exit.lock().unwrap() = Some(0);
    f.drive();
    f.queue.record_verdict(&request.id, approve(&sha)).unwrap();
    f.drive();
    let landed = f.state(&request);
    assert_eq!(landed.state, LandState::Landed, "{:?}", landed.reason);

    // Landed, but the apply has not run: the project is gated as pending, and
    // the debt itself is not recorded yet.
    assert_eq!(docs(&store).drift_status, DocDriftStatus::Fresh);
    assert_eq!(store.apply_pending("proj").len(), 1);
    let pending = mast_engine::living_docs::debt_gate::pending_refusal("completing this work item", &store, "proj");
    assert!(pending.is_some_and(|text| text.contains("still being checked for doc debt")));
    let waiting = f.queue.pending_doc_applies().unwrap();
    assert_eq!(waiting.len(), 1, "the durable marker is saved with the land");

    // Restart before the apply: a new store and a new hook over the same
    // queue find the durable marker, gate at once, and apply the land.
    let restarted = Arc::new(LivingDocStore::open(data.path()).unwrap());
    let _real_after_restart = merge_queue_hook(&f.queue, restarted.clone());
    wait_until("the restart did not re-apply the pending land", &|| {
        restarted.apply_pending("proj").is_empty() && f.queue.pending_doc_applies().unwrap().is_empty()
    });
    let row = docs(&restarted);
    assert_eq!(row.drift_status, DocDriftStatus::OwedUpdate);
    assert_eq!(row.owed_since_commit, landed.candidate_sha);

    // After the apply the ordinary gate speaks: it names the owed document.
    let refusal = mast_engine::living_docs::debt_gate::refusal("completing this work item", &restarted.ledger("proj").rows);
    assert!(refusal.is_some_and(|text| text.contains("repo:docs/mcp.md") && text.contains("no override")));
    assert!(mast_engine::living_docs::debt_gate::pending_refusal("x", &restarted, "proj").is_none());
    // And the debt is on disk: a reopened store still owes it.
    let reopened = LivingDocStore::open(data.path()).unwrap();
    assert_eq!(docs(&reopened).drift_status, DocDriftStatus::OwedUpdate);
    drop(real);
}

// ---- the typed terminal result (W3-T5b) ------------------------------------

/// The signed-in reviewers: the implementer's own family first, then another.
fn cross_family_choice() -> mast_engine::review_dispatch::ReviewerChoice {
    select_reviewer(
        HarnessId::ClaudeCode,
        None,
        &[
            ReviewerCandidate {
                harness: HarnessId::ClaudeCode,
                model: None,
            },
            ReviewerCandidate {
                harness: HarnessId::Codex,
                model: Some("gpt-6.1-terra".into()),
            },
        ],
    )
    .unwrap()
}

#[test]
fn a_cross_family_reviewed_landing_reports_one_typed_result() {
    let f = Fixture::new(&[]);
    let sink = f.sink();
    git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let request = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    // The implementer is on Claude, so the reviewer is not.
    let choice = cross_family_choice();
    assert!(choice.is_cross_family());
    assert_eq!(choice.harness, HarnessId::Codex);
    assert_ne!(choice.family, choice.implementer_family);
    f.queue.assign_reviewer(&request.id, choice).unwrap();
    *f.builder.exit.lock().unwrap() = Some(0);
    f.drive();
    assert!(
        sink.all().is_empty(),
        "nothing is terminal before the verdict"
    );
    f.queue.record_verdict(&request.id, approve(&sha)).unwrap();
    f.drive();
    f.drive();

    let landed = f.state(&request);
    assert_eq!(landed.state, LandState::Landed);
    let result = sink.only();
    assert_eq!(result.attempt_id, request.id);
    assert_eq!(result.implementing_chat_id, "chat");
    assert_eq!(result.work_item_id, "item-1");
    assert_eq!(result.project_id, "proj");
    assert_eq!(result.tested_sha, sha);
    assert_eq!(result.landed_sha, landed.candidate_sha);
    assert_eq!(result.outcome, TerminalOutcome::Landed);
    assert_eq!(result.routing, Some(routing(false)));
    let reviewer = result.reviewer.clone().expect("the reviewer is carried");
    assert_eq!(
        (
            reviewer.harness,
            reviewer.model.as_deref(),
            reviewer.cross_family
        ),
        (HarnessId::Codex, Some("gpt-6.1-terra"), true)
    );
    assert_eq!(reviewer.chat_id.as_deref(), Some("reviewer"));
    assert!(result.scoreable());
    // Nothing more arrives for an ended request.
    f.drive();
    assert!(f.queue.cancel(&request.id, "late").is_err());
    assert_eq!(sink.all().len(), 1);
}

#[test]
fn a_same_family_fallback_is_marked_and_a_rejection_still_counts() {
    let f = Fixture::new(&[]);
    let sink = f.sink();
    git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let request = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    // Only the implementer's own family is signed in.
    let choice = select_reviewer(
        HarnessId::ClaudeCode,
        None,
        &[ReviewerCandidate {
            harness: HarnessId::ClaudeCode,
            model: None,
        }],
    )
    .unwrap();
    assert!(!choice.is_cross_family());
    f.queue.assign_reviewer(&request.id, choice).unwrap();
    *f.builder.exit.lock().unwrap() = Some(0);
    f.drive();
    let mut verdict = approve(&sha);
    verdict.approved = false;
    verdict.summary = "drops data".into();
    f.queue.record_verdict(&request.id, verdict).unwrap();
    f.drive();

    let result = sink.only();
    assert_eq!(result.outcome, TerminalOutcome::ReviewRejected);
    assert_eq!(result.landed_sha, None);
    assert!(result.reason.as_deref().unwrap().contains("drops data"));
    let reviewer = result.reviewer.clone().unwrap();
    assert!(!reviewer.cross_family);
    assert_eq!(reviewer.harness, HarnessId::ClaudeCode);
    assert!(result.scoreable(), "a rejection on the merits counts");
}

#[test]
fn a_requeued_land_and_its_retry_report_one_result() {
    let f = Fixture::new(&[]);
    let sink = f.sink();
    git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let other = f.branch("other", &[("other.txt", "2\n")]);
    let request = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    *f.builder.exit.lock().unwrap() = Some(0);
    f.drive();
    // The target moves after the build: the request is merged and built again.
    git(&f.repo, &["update-ref", LEAD_REF, &other]);
    f.queue.record_verdict(&request.id, approve(&sha)).unwrap();
    f.queue.tick();
    assert_eq!(f.state(&request).state, LandState::Queued);
    assert!(sink.all().is_empty(), "a requeue is not terminal");
    f.drive();
    f.drive();
    assert_eq!(f.state(&request).state, LandState::Landed);
    let result = sink.only();
    assert_eq!(result.attempt_id, request.id);
    assert_eq!(result.outcome, TerminalOutcome::Landed);
}

#[test]
fn a_failed_attempt_and_its_resubmission_are_two_attempts_with_one_result_each() {
    let f = Fixture::new(&[]);
    let sink = f.sink();
    git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let first = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    f.drive();
    *f.builder.exit.lock().unwrap() = Some(101);
    f.drive();
    assert_eq!(f.state(&first).state, LandState::Failed);
    let failed = sink.only();
    assert_eq!(failed.outcome, TerminalOutcome::GateFailed);
    assert!(failed.reason.as_deref().unwrap().contains("exit 101"));
    assert!(failed.scoreable(), "the change failed its own tests");

    // The same commit again, this time passing: a new attempt.
    let retry = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    assert_ne!(retry.id, first.id);
    *f.builder.exit.lock().unwrap() = Some(0);
    f.drive();
    f.queue.record_verdict(&retry.id, approve(&sha)).unwrap();
    f.drive();
    f.drive();
    assert_eq!(f.state(&retry).state, LandState::Landed);
    let all = sink.all();
    assert_eq!(all.len(), 2, "one outcome per attempt: {all:?}");
    assert_eq!(
        all.iter()
            .map(|r| (r.attempt_id.as_str(), r.outcome))
            .collect::<Vec<_>>(),
        [
            (first.id.as_str(), TerminalOutcome::GateFailed),
            (retry.id.as_str(), TerminalOutcome::Landed)
        ]
    );
}

#[test]
fn an_experiment_pinned_attempt_is_reported_but_not_scoreable() {
    let f = Fixture::new(&[]);
    let sink = f.sink();
    git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let mut new = f.request("item-1", &sha, None);
    new.routing = Some(routing(true));
    let request = f.queue.submit(new).unwrap();
    *f.builder.exit.lock().unwrap() = Some(0);
    f.drive();
    f.queue.record_verdict(&request.id, approve(&sha)).unwrap();
    f.drive();
    f.drive();
    let result = sink.only();
    assert_eq!(result.outcome, TerminalOutcome::Landed);
    assert!(result.routing.as_ref().unwrap().experiment_pinned);
    assert!(!result.scoreable());
}

#[test]
fn infrastructure_conflict_cancel_and_unattributed_results_are_not_scoreable() {
    let f = Fixture::new(&[]);
    let sink = f.sink();
    git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
    let a = f.branch("a", &[("a1.txt", "1\n")]);
    let b = f.branch("b", &[("b1.txt", "1\n")]);
    let c = f.branch("c", &[("c1.txt", "1\n")]);

    // A build job that is cancelled says nothing about the change.
    let infra = f.queue.submit(f.request("item-a", &a, None)).unwrap();
    f.drive();
    let job = f.state(&infra).build_job_id.unwrap();
    f.builds.cancel(&job, None).unwrap();
    // The cancelled job ends once its process has exited.
    *f.builder.exit.lock().unwrap() = Some(1);
    f.drive();
    assert_eq!(f.state(&infra).state, LandState::Failed);

    // A withdrawn request.
    let withdrawn = f.queue.submit(f.request("item-b", &b, None)).unwrap();
    f.queue.cancel(&withdrawn.id, "not needed").unwrap();

    // No routing: nobody to attribute it to.
    let mut anonymous = f.request("item-c", &c, None);
    anonymous.routing = None;
    let unrouted = f.queue.submit(anonymous).unwrap();
    f.queue.cancel(&unrouted.id, "not needed").unwrap();

    let all = sink.all();
    assert_eq!(all.len(), 3, "{all:?}");
    assert_eq!(all[0].outcome, TerminalOutcome::Infra(InfraKind::BuildHost));
    assert_eq!(all[1].outcome, TerminalOutcome::Cancelled);
    assert_eq!(all[2].routing, None);
    assert!(all.iter().all(|result| !result.scoreable()), "{all:?}");
}

#[test]
fn a_conflict_found_on_submit_is_reported_once_and_is_not_scoreable() {
    let f = Fixture::new(&[]);
    let sink = f.sink();
    let theirs = f.branch("theirs", &[("a.txt", "theirs\n")]);
    let ours = f.branch("ours", &[("a.txt", "ours\n")]);
    git(&f.repo, &["update-ref", LEAD_REF, &ours]);
    let request = f.queue.submit(f.request("item-1", &theirs, None)).unwrap();
    assert_eq!(request.state, LandState::Conflicted);
    // A conflicted request may be tried again: a new attempt, a new result.
    let again = f.queue.submit(f.request("item-1", &theirs, None)).unwrap();
    assert_ne!(again.id, request.id);
    let all = sink.all();
    assert_eq!(all.len(), 2);
    assert!(
        all.iter()
            .all(|r| r.outcome == TerminalOutcome::Conflicted && !r.scoreable())
    );
}

#[test]
fn a_crash_before_the_store_write_reports_the_landing_once() {
    let f = Fixture::new(&[]);
    let sink = f.sink();
    let ready = {
        // As `ready_to_land`, with the sink installed first.
        git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
        let sha = f.branch("one", &[("one.txt", "1\n")]);
        let request = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
        *f.builder.exit.lock().unwrap() = Some(0);
        f.drive();
        f.queue.record_verdict(&request.id, approve(&sha)).unwrap();
        f.state(&request)
    };
    let candidate = ready.candidate_sha.clone().unwrap();
    git(&f.repo, &["update-ref", LEAD_REF, &candidate]);
    assert!(sink.all().is_empty());
    // The next step finds the merge commit in the target and records the land.
    f.queue.cancel(&ready.id, "too late").unwrap();
    f.drive();
    let result = sink.only();
    assert_eq!(result.outcome, TerminalOutcome::Landed);
    assert_eq!(result.landed_sha.as_deref(), Some(candidate.as_str()));
}

// ---- the completion hook -----------------------------------------------------

struct FakeResolver {
    repo: PathBuf,
    base: String,
    with_plan: bool,
}

impl LandPlanResolver for FakeResolver {
    fn resolve(&self, event: &CompletionEvent) -> Result<Option<LandPlan>, String> {
        Ok(self.with_plan.then(|| LandPlan {
            repo: self.repo.clone(),
            project_id: "proj".into(),
            branch: format!("work/{}", event.work_item_id),
            base_ref: self.base.clone(),
            target_ref: LEAD.into(),
            changelog_fragment: None,
            doc_deltas: Vec::new(),
            build: BuildSpec {
                argv: vec!["true".into()],
                timeout_secs: None,
                awaiting_approval: false,
            },
            owner: BuildOwner {
                chat_id: event.worker_chat_id.clone(),
                space_id: "space".into(),
                device_id: "device".into(),
            },
            routing: Some(routing(false)),
            reviewer: Some(cross_family_choice()),
            auto: false,
        }))
    }
}

fn outline(workspace: &WorkspaceHost, mutation: Value) -> mast_proto::WorkOutlineMutateReply {
    let mutation: WorkOutlineMutation = serde_json::from_value(mutation).unwrap();
    let actor = WorkOutlineActor {
        kind: mast_proto::WorkOutlineActorKind::User,
        device_id: "device".into(),
        ..Default::default()
    };
    workspace.work_outline_mutate(&mutation, &actor, &[]).unwrap()
}

fn completion_event(f: &Fixture, worker: &str, sha: &str) -> (WorkspaceHost, CompletionEvent) {
    let workspace = WorkspaceHost::open(
        Arc::new(mast_sync::DocsStore::open(f.root.join("registry")).unwrap()),
        WorkspaceHostConfig {
            device_id: "device".into(),
            device_name: "Test".into(),
            platform: std::env::consts::OS.into(),
            org_id: "org".into(),
            user_id: "user".into(),
            edge: None,
        },
    )
    .unwrap();
    workspace.create_space("space", "device", f.repo.to_str().unwrap(), None, true).unwrap();
    for chat in [worker, "manager", "next-manager"] {
        workspace.create_chat(chat, Some("space"), Some("device"), None, None).unwrap();
    }
    let item = outline(&workspace, json!({
        "op": "createWorkItem", "spaceId": "space", "operationId": "create-item", "title": "Item"
    }))
    .work_item_id
    .unwrap();
    outline(&workspace, json!({
        "op": "updateWorkItem", "workItemId": item, "operationId": "mark-project",
        "changes": {"isProject": true}
    }));
    workspace.adopt_standing_role(StandingRoleKind::Manager, &item, "manager", &[]).unwrap();
    assign_completion_worker(&workspace, &item, worker, "first-assignment");
    let snapshot = mast_doc::materialize_work_outline(
        "space", &workspace.work_outline_inputs("space"),
    );
    let generation = snapshot.assignments.iter().find(|row| row.chat_id == worker)
        .unwrap().generation.clone();
    assert!(generation.is_some());
    (workspace, CompletionEvent {
        worker_chat_id: worker.into(),
        work_item_id: item,
        space_id: "space".into(),
        assignment_generation: generation,
        manager_chat_id: "manager".into(),
        tested_sha: sha.into(),
        evidence: "nextest: 12 passed".into(),
        reviewer_chat_id: Some("reviewer-chat".into()),
    })
}

fn assign_completion_worker(workspace: &WorkspaceHost, item: &str, worker: &str, op: &str) {
    outline(workspace, json!({
        "op": "assignChatToWorkItem", "workItemId": item, "chatId": worker, "operationId": op
    }));
}

fn completion_bindings(f: &Fixture) -> i64 {
    let db = rusqlite::Connection::open(f.root.join("queue/merge-queue.sqlite3")).unwrap();
    db.query_row("SELECT count(*) FROM completion_attempts", [], |row| row.get(0)).unwrap()
}

#[tokio::test]
async fn a_completion_becomes_one_land_request_with_the_planned_reviewer() {
    let f = Fixture::new(&[]);
    let sink = f.sink();
    git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let resolver = FakeResolver {
        repo: f.repo.clone(),
        base: f.base.clone(),
        with_plan: true,
    };
    let (workspace, event) = completion_event(&f, "worker-7", &sha[..10]);
    let request = land_for_completion(&workspace, &f.queue, &resolver, &event)
        .unwrap()
        .unwrap();
    assert_eq!(request.state, LandState::Queued);
    assert_eq!(request.work_item_id, event.work_item_id);
    assert_eq!(request.tested_sha, sha);
    assert_eq!(request.owner.chat_id, "worker-7");
    assert!(request.reviewer.as_ref().unwrap().is_cross_family());

    // The same completion again (a replayed report) is the same request.
    let again = land_for_completion(&workspace, &f.queue, &resolver, &event)
        .unwrap()
        .unwrap();
    assert_eq!(again.id, request.id);
    assert_eq!(f.queue.list().unwrap().len(), 1);

    // It lands through the usual steps, and the result names the worker.
    *f.builder.exit.lock().unwrap() = Some(0);
    f.drive();
    f.queue.record_verdict(&request.id, approve(&sha)).unwrap();
    f.drive();
    f.drive();
    let result = sink.only();
    assert_eq!(result.implementing_chat_id, "worker-7");
    assert_eq!(result.outcome, TerminalOutcome::Landed);
    assert!(f.queue.landed(&event.work_item_id).unwrap().is_some());
}

#[tokio::test]
async fn terminal_completion_replays_keep_the_original_attempt_across_reopen_and_explicit_retry() {
    for terminal in [
        LandState::Failed,
        LandState::Conflicted,
        LandState::Cancelled,
    ] {
        let f = Fixture::new(&[]);
        let sink = f.sink();
        let files = if terminal == LandState::Conflicted {
            let target = f.branch("target", &[("a.txt", "target\n")]);
            git(&f.repo, &["update-ref", LEAD_REF, &target]);
            [("a.txt", "worker\n")]
        } else {
            git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
            [("worker.txt", "worker\n")]
        };
        let sha = f.branch("worker", &files);
        let resolver = FakeResolver {
            repo: f.repo.clone(),
            base: f.base.clone(),
            with_plan: true,
        };
        let (workspace, event) = completion_event(&f, "worker", &sha);
        let first = land_for_completion(&workspace, &f.queue, &resolver, &event)
            .unwrap()
            .unwrap();
        match terminal {
            LandState::Failed => {
                *f.builder.exit.lock().unwrap() = Some(101);
                f.drive();
            }
            LandState::Cancelled => {
                f.queue.cancel(&first.id, "withdrawn").unwrap();
            }
            LandState::Conflicted => {}
            _ => unreachable!(),
        }
        assert_eq!(f.state(&first).state, terminal);
        assert_eq!(sink.only().attempt_id, first.id);

        let queue = MergeQueue::open(&f.root.join("queue"), f.builds.clone()).unwrap();
        queue.set_terminal_sink(sink.clone());
        let replay = || {
            land_for_completion(&workspace, &queue, &resolver, &event)
                .unwrap()
                .unwrap()
        };
        assert_eq!(replay().id, first.id);
        assert_eq!(queue.list().unwrap().len(), 1);

        // A caller can explicitly retry the same change. A late copy of the
        // old report still resolves to the original attempt.
        git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
        let mut new = f.request(&event.work_item_id, &sha, None);
        new.doc_deltas.clear();
        let retry = queue.submit(new).unwrap();
        assert_ne!(retry.id, first.id);
        assert_eq!(retry.state, LandState::Queued);
        assert_eq!(replay().id, first.id);
        assert_eq!(queue.list().unwrap().len(), 2);
        assert_eq!(sink.only().attempt_id, first.id);
    }
}

#[tokio::test]
async fn a_legacy_completion_after_an_explicit_retry_binds_to_the_oldest_attempt() {
    let f = Fixture::new(&[]);
    let sha = f.branch("worker", &[("worker.txt", "worker\n")]);
    let (workspace, event) = completion_event(&f, "worker", &sha[..12]);
    let mut new = f.request(&event.work_item_id, &sha, None);
    new.doc_deltas.clear();
    new.owner.chat_id = event.worker_chat_id.clone();
    // The legacy row did not record model provenance.
    new.routing = None;
    let original = f.queue.submit(new.clone()).unwrap();
    let original = f.queue.cancel(&original.id, "withdrawn").unwrap();
    let db = rusqlite::Connection::open(f.root.join("queue/merge-queue.sqlite3")).unwrap();
    db.execute_batch("DROP TABLE completion_attempts; PRAGMA user_version=1;")
        .unwrap();
    drop(db);

    let queue = MergeQueue::open(&f.root.join("queue"), f.builds.clone()).unwrap();
    let sink = Arc::new(RecordingSink::default());
    queue.set_terminal_sink(sink.clone());
    new.branch = "manual-retry".into();
    new.build.argv.push("different".into());
    new.owner.chat_id = "retry-worker".into();
    let retry = queue.submit(new).unwrap();

    let resolver = FakeResolver {
        repo: f.repo.clone(),
        base: f.base.clone(),
        with_plan: true,
    };
    let adopted = land_for_completion(&workspace, &queue, &resolver, &event)
        .unwrap().unwrap();
    assert_eq!(adopted, original, "adoption cannot replace legacy evidence");
    assert_eq!(queue.list().unwrap(), [original.clone(), retry]);
    assert_eq!(completion_bindings(&f), 1);
    assert!(sink.all().is_empty());

    let must_not_resolve = ChangingResolver(resolver, || panic!("bound replay ran the resolver"));
    let replay = land_for_completion(&workspace, &queue, &must_not_resolve, &event)
        .unwrap().unwrap();
    assert_eq!(replay, original, "bound replay bypasses the resolver");
}

#[tokio::test]
async fn an_unbound_legacy_completion_refuses_an_owner_mismatch_or_lane_drift() {
    for different_lane in [false, true] {
        let f = Fixture::new(&[]);
        let sha = f.branch("worker", &[("worker.txt", "worker\n")]);
        let (workspace, event) = completion_event(&f, "worker", &sha);
        let mut new = f.request(&event.work_item_id, &sha, None);
        new.doc_deltas.clear();
        new.owner.chat_id = if different_lane { "worker" } else { "another-worker" }.into();
        if different_lane {
            new.target_ref = "mast/int/proj/another-lead".into();
        }
        let original = f.queue.submit(new.clone()).unwrap();
        let original = f.queue.cancel(&original.id, "withdrawn").unwrap();
        let resolver = FakeResolver { repo: f.repo.clone(), base: f.base.clone(), with_plan: true };
        let refuse = |expected| {
            let error = land_for_completion(&workspace, &f.queue, &resolver, &event).unwrap_err();
            assert!(error.contains(expected), "{error}");
            assert_eq!(completion_bindings(&f), 0);
        };
        let expected = if different_lane { "legacy origin" } else { "different inputs" };
        refuse(expected);
        assert_eq!(f.queue.list().unwrap(), [original.clone()]);
        // The original still wins over a later matching manual attempt, and a
        // manual attempt on the resolved lane cannot disambiguate older history.
        new.owner.chat_id = "worker".into();
        new.target_ref = LEAD.into();
        let later = f.queue.submit(new).unwrap();
        refuse(expected);
        assert_eq!(f.queue.list().unwrap(), [original, later]);
    }
}

struct ChangingResolver<F>(FakeResolver, F);

impl<F: Fn() + Send + Sync> LandPlanResolver for ChangingResolver<F> {
    fn resolve(&self, event: &CompletionEvent) -> Result<Option<LandPlan>, String> {
        let plan = self.0.resolve(event)?;
        (self.1)();
        Ok(plan)
    }
}

#[tokio::test]
async fn automatic_landing_rechecks_live_authority_before_insert_or_legacy_bind() {
    for legacy in [false, true] {
        for change in ["authority", "assignment", "Manager"] {
            let f = Fixture::new(&[]);
            let sha = if !legacy && change == "Manager" {
                let target = f.branch("target", &[("a.txt", "target\n")]);
                git(&f.repo, &["update-ref", LEAD_REF, &target]);
                f.branch("worker", &[("a.txt", "worker\n")])
            } else {
                f.branch("worker", &[("worker.txt", "worker\n")])
            };
            let (workspace, event) = completion_event(&f, "worker", &sha);
            if legacy {
                let mut new = f.request(&event.work_item_id, &sha, None);
                new.doc_deltas.clear();
                new.owner.chat_id = "worker".into();
                let row = f.queue.submit(new).unwrap();
                f.queue.cancel(&row.id, "withdrawn").unwrap();
            }
            let before = f.queue.list().unwrap();
            let sink = f.sink();
            let resolver = ChangingResolver(
                FakeResolver { repo: f.repo.clone(), base: f.base.clone(), with_plan: true },
                || match change {
                    "authority" => workspace.connect_registry_url("ws://127.0.0.1:9/never"),
                    "assignment" => {
                        outline(&workspace, json!({
                            "op": "removeChatFromWorkItem", "chatId": event.worker_chat_id,
                            "operationId": "remove-assignment"
                        }));
                        assign_completion_worker(&workspace, &event.work_item_id,
                            &event.worker_chat_id, "replacement-assignment");
                    }
                    "Manager" => {
                        let rotated = workspace.rotate_standing_role_for_chat("manager", "next-manager")
                            .unwrap().unwrap();
                        assert_eq!(rotated.current_chat_id.as_deref(), Some("next-manager"));
                    }
                    _ => unreachable!(),
                },
            );
            let error = land_for_completion(&workspace, &f.queue, &resolver, &event).unwrap_err();
            let expected = if change == "authority" { "authoritative" } else { change };
            assert!(error.contains(expected), "{error}");
            assert_eq!(f.queue.list().unwrap(), before);
            assert_eq!(completion_bindings(&f), 0);
            assert!(sink.all().is_empty());
            assert!(git(&f.repo, &["for-each-ref", "refs/mast/merge-queue"]).is_empty());
        }
    }
}

#[tokio::test]
async fn a_completion_without_a_plan_submits_nothing() {
    let f = Fixture::new(&[]);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let resolver = FakeResolver {
        repo: f.repo.clone(),
        base: f.base.clone(),
        with_plan: false,
    };
    let (workspace, event) = completion_event(&f, "worker-7", &sha);
    assert_eq!(
        land_for_completion(&workspace, &f.queue, &resolver, &event).unwrap(),
        None
    );
    assert!(f.queue.list().unwrap().is_empty());
}

#[tokio::test]
async fn a_completion_cannot_be_accepted_when_the_tested_pin_fails() {
    let f = Fixture::new(&[]);
    let sha = f.branch("worker", &[("worker.txt", "worker\n")]);
    let (workspace, event) = completion_event(&f, "worker", &sha);
    let resolver = FakeResolver {
        repo: f.repo.clone(),
        base: f.base.clone(),
        with_plan: true,
    };
    // A ref at the namespace root prevents Git from publishing any tested pin below it.
    git(&f.repo, &["update-ref", "refs/mast/merge-queue", &f.base]);
    let error = land_for_completion(&workspace, &f.queue, &resolver, &event).unwrap_err();
    assert!(error.contains("update-ref"), "{error}");
    assert!(f.queue.list().unwrap().is_empty());
    assert_eq!(completion_bindings(&f), 0);
}

#[tokio::test]
async fn restart_recovers_tested_pins_on_both_sides_of_automatic_acceptance() {
    let f = Fixture::new(&[]);
    let accepted_sha = f.branch("accepted", &[("accepted.txt", "accepted\n")]);
    let abandoned_sha = f.branch("abandoned", &[("abandoned.txt", "abandoned\n")]);
    let resolver = FakeResolver {
        repo: f.repo.clone(),
        base: f.base.clone(),
        with_plan: true,
    };
    let (workspace, event) = completion_event(&f, "worker", &accepted_sha);
    let accepted = land_for_completion(&workspace, &f.queue, &resolver, &event)
        .unwrap()
        .unwrap();
    assert_eq!(accepted.state, LandState::Queued);

    // Recreate the disk states immediately before and after the accepted
    // row and replay binding commit, with intent retirement interrupted.
    let queue_dir = f.root.join("queue");
    let abandoned_id = "ba6cb42a-ae05-4e29-a85d-5d70429655d1";
    let abandoned_ref = format!("refs/mast/merge-queue/{abandoned_id}/tested");
    let accepted_ref = format!("refs/mast/merge-queue/{}/tested", accepted.id);
    let intent = |id: &str| queue_dir.join(format!("tested-pin-intent-{id}"));
    let write_intent = |id: &str, sha: &str| {
        std::fs::write(
            intent(id),
            json!({"repo": accepted.repo, "tested_sha": sha}).to_string(),
        )
        .unwrap();
    };
    write_intent(&accepted.id, &accepted_sha);
    write_intent(abandoned_id, &abandoned_sha);
    git(&f.repo, &["update-ref", &abandoned_ref, &abandoned_sha]);
    git(&f.repo, &["branch", "-D", "accepted", "abandoned"]);
    drop(f.queue);

    let queue = MergeQueue::open(&queue_dir, f.builds).unwrap();
    assert_eq!(queue.list().unwrap(), [accepted.clone()]);
    assert_eq!(git(&f.repo, &["rev-parse", &accepted_ref]), accepted_sha);
    let reachable = git(&f.repo, &["rev-list", "--all"]);
    assert!(reachable.lines().any(|sha| sha == accepted_sha));
    assert!(!reachable.lines().any(|sha| sha == abandoned_sha));
    assert!(!intent(&accepted.id).exists() && !intent(abandoned_id).exists());
    let must_not_resolve = ChangingResolver(resolver, || panic!("bound replay ran the resolver"));
    let replay = land_for_completion(&workspace, &queue, &must_not_resolve, &event).unwrap();
    assert_eq!(replay, Some(accepted));
}

#[tokio::test]
async fn restart_restores_a_missing_accepted_pin_without_overwriting_a_different_oid() {
    let f = Fixture::new(&[]);
    let sha = f.branch("worker", &[("worker.txt", "worker\n")]);
    let resolver = FakeResolver {
        repo: f.repo.clone(),
        base: f.base.clone(),
        with_plan: true,
    };
    let (workspace, event) = completion_event(&f, "worker", &sha);
    let accepted = land_for_completion(&workspace, &f.queue, &resolver, &event)
        .unwrap()
        .unwrap();
    let queue_dir = f.root.join("queue");
    let reference = format!("refs/mast/merge-queue/{}/tested", accepted.id);
    let intent = queue_dir.join(format!("tested-pin-intent-{}", accepted.id));
    std::fs::write(
        &intent,
        json!({"repo": accepted.repo, "tested_sha": sha}).to_string(),
    )
    .unwrap();
    git(&f.repo, &["branch", "-D", "worker"]);
    git(&f.repo, &["update-ref", &reference, &f.base, &sha]);
    drop(f.queue);

    let queue = MergeQueue::open(&queue_dir, f.builds.clone()).unwrap();
    assert_eq!(queue.get(&accepted.id).unwrap(), accepted);
    let outcome = queue.step(&accepted.repo, &accepted.target_ref).unwrap();
    let StepOutcome::Waiting { request_id, reason } = outcome else {
        panic!("the request must wait for a valid tested pin: {outcome:?}");
    };
    assert_eq!(request_id, accepted.id);
    assert!(reason.contains("does not resolve to the expected commit"), "{reason}");
    let waiting = queue.get(&accepted.id).unwrap();
    assert_eq!(waiting.state, LandState::Queued);
    assert_eq!(waiting.reason.as_deref(), Some(reason.as_str()));
    assert!(waiting.candidate_sha.is_none());
    assert!(f.builds.list(&ListFilter::default()).unwrap().is_empty());
    assert_eq!(git(&f.repo, &["rev-parse", &reference]), f.base);
    assert!(intent.exists(), "a different OID cannot settle the intent");
    drop(queue);

    // Simulate the accepted row and intent surviving without the ref.
    git(&f.repo, &["update-ref", "-d", &reference, &f.base]);
    assert!(!git(&f.repo, &["rev-list", "--all"]).lines().any(|oid| oid == sha));
    let queue = MergeQueue::open(&queue_dir, f.builds).unwrap();
    assert_eq!(git(&f.repo, &["rev-parse", &reference]), sha);
    assert!(!intent.exists());
    assert_eq!(queue.get(&accepted.id).unwrap(), waiting);
}

#[tokio::test]
async fn restart_waits_for_an_unavailable_tested_commit_before_advancing() {
    let f = Fixture::new(&[]);
    let sha = f.branch("worker", &[("worker.txt", "worker\n")]);
    let resolver = FakeResolver {
        repo: f.repo.clone(),
        base: f.base.clone(),
        with_plan: true,
    };
    let (workspace, event) = completion_event(&f, "worker", &sha);
    let accepted = land_for_completion(&workspace, &f.queue, &resolver, &event)
        .unwrap()
        .unwrap();
    let queue_dir = f.root.join("queue");
    let reference = format!("refs/mast/merge-queue/{}/tested", accepted.id);
    let intent = queue_dir.join(format!("tested-pin-intent-{}", accepted.id));
    std::fs::write(
        &intent,
        json!({"repo": accepted.repo, "tested_sha": sha}).to_string(),
    )
    .unwrap();
    git(&f.repo, &["branch", "-D", "worker"]);
    git(&f.repo, &["update-ref", "-d", &reference, &sha]);
    // Hide only the fixture commit so recovery can be retried deterministically.
    let loose = Path::new(&accepted.repo)
        .join("objects")
        .join(&sha[..2])
        .join(&sha[2..]);
    let hidden = f.root.join("unavailable-commit");
    std::fs::rename(&loose, &hidden).unwrap();
    drop(f.queue);

    let queue = MergeQueue::open(&queue_dir, f.builds.clone()).unwrap();
    let sink = Arc::new(RecordingSink::default());
    queue.set_terminal_sink(sink.clone());
    let outcomes = queue.tick();
    let [StepOutcome::Waiting { request_id, reason }] = outcomes.as_slice() else {
        panic!("the request must wait for its tested commit: {outcomes:?}");
    };
    assert_eq!(request_id, &accepted.id);
    assert!(reason.contains("tested pin recovery blocked"), "{reason}");
    assert!(reason.contains(&sha), "{reason}");
    let waiting = queue.get(&accepted.id).unwrap();
    assert_eq!(waiting.state, LandState::Queued);
    assert_eq!(waiting.reason.as_deref(), Some(reason.as_str()));
    assert!(waiting.candidate_sha.is_none());
    assert!(f.builds.list(&ListFilter::default()).unwrap().is_empty());
    assert!(sink.all().is_empty());
    assert!(intent.exists());
    assert!(git(&f.repo, &["for-each-ref", &reference]).is_empty());

    std::fs::rename(&hidden, &loose).unwrap();
    assert_eq!(
        queue.step(&accepted.repo, &accepted.target_ref).unwrap(),
        StepOutcome::Advanced {
            request_id: accepted.id,
            state: LandState::Building,
        }
    );
    assert_eq!(git(&f.repo, &["rev-parse", &reference]), sha);
    assert!(!intent.exists());
}

#[tokio::test]
async fn an_invalid_tested_pin_intent_holds_the_lane_but_allows_withdrawal() {
    assert_withdrawal_preserves_a_moved_tested_pin(MergeQueue::cancel);
}

#[tokio::test]
async fn force_cancel_preserves_a_moved_tested_pin() {
    assert_withdrawal_preserves_a_moved_tested_pin(MergeQueue::force_cancel);
}

fn assert_withdrawal_preserves_a_moved_tested_pin(
    withdraw: impl FnOnce(&MergeQueue, &str, &str) -> Result<LandRequest, MergeQueueError>,
) {
    let f = Fixture::new(&[]);
    let sha = f.branch("worker", &[("worker.txt", "worker\n")]);
    let resolver = FakeResolver {
        repo: f.repo.clone(),
        base: f.base.clone(),
        with_plan: true,
    };
    let (workspace, event) = completion_event(&f, "worker", &sha);
    let accepted = land_for_completion(&workspace, &f.queue, &resolver, &event)
        .unwrap()
        .unwrap();
    let queue_dir = f.root.join("queue");
    let reference = format!("refs/mast/merge-queue/{}/tested", accepted.id);
    let intent = queue_dir.join(format!("tested-pin-intent-{}", accepted.id));
    std::fs::create_dir(&intent).unwrap();
    git(&f.repo, &["update-ref", &reference, &f.base, &sha]);
    drop(f.queue);

    let queue = MergeQueue::open(&queue_dir, f.builds.clone()).unwrap();
    let outcomes = queue.tick();
    let [StepOutcome::Waiting { request_id, reason }] = outcomes.as_slice() else {
        panic!("the request must wait when the intent cannot be read: {outcomes:?}");
    };
    assert_eq!(request_id, &accepted.id);
    assert!(reason.contains("expected a regular file"), "{reason}");
    assert_eq!(queue.get(&accepted.id).unwrap().state, LandState::Queued);
    assert!(f.builds.list(&ListFilter::default()).unwrap().is_empty());

    // A readable intent now lets restart reconcile the withdrawal.
    std::fs::remove_dir(&intent).unwrap();
    std::fs::write(
        &intent,
        json!({"repo": accepted.repo, "tested_sha": sha}).to_string(),
    )
    .unwrap();
    let outcome = queue.step(&accepted.repo, &accepted.target_ref).unwrap();
    let StepOutcome::Waiting { request_id, reason } = outcome else {
        panic!("the moved pin must hold the request before withdrawal: {outcome:?}");
    };
    assert_eq!(request_id, accepted.id);
    assert!(reason.contains("does not resolve to the expected commit"), "{reason}");
    let withdrawn = withdraw(&queue, &accepted.id, "withdrawn").unwrap();
    assert_eq!(withdrawn.state, LandState::Cancelled);
    assert_eq!(git(&f.repo, &["rev-parse", &reference]), f.base);
    assert!(queue.tick().is_empty());
    drop(queue);

    let queue = MergeQueue::open(&queue_dir, f.builds).unwrap();
    assert_eq!(queue.get(&accepted.id).unwrap(), withdrawn);
    assert!(!intent.exists());
    assert_eq!(git(&f.repo, &["rev-parse", &reference]), f.base);
}

#[test]
fn pin_recovery_retries_git_cleanup_and_leaves_moved_refs_alone() {
    let f = Fixture::new(&[]);
    let sha = f.branch("worker", &[("worker.txt", "worker\n")]);
    let repo = git(&f.repo, &["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    let queue_dir = f.root.join("queue");
    let id = "ba6cb42a-ae05-4e29-a85d-5d70429655d1";
    let moved_id = "ef74fdbd-0cf4-4fe6-883e-6f2dc5bbd590";
    let reference = format!("refs/mast/merge-queue/{id}/tested");
    let moved_ref = format!("refs/mast/merge-queue/{moved_id}/tested");
    let intent = queue_dir.join(format!("tested-pin-intent-{id}"));
    let moved_intent = queue_dir.join(format!("tested-pin-intent-{moved_id}"));
    let data = json!({"repo": repo, "tested_sha": sha}).to_string();
    std::fs::write(&intent, &data).unwrap();
    std::fs::write(&moved_intent, &data).unwrap();
    git(&f.repo, &["update-ref", &reference, &sha]);
    git(&f.repo, &["update-ref", &moved_ref, &f.base]);
    let git_lock = Path::new(&repo).join(format!("{reference}.lock"));
    std::fs::write(&git_lock, "").unwrap();

    MergeQueue::open(&queue_dir, f.builds.clone()).unwrap();
    assert!(intent.exists(), "the failed delete must remain retryable");
    assert_eq!(git(&f.repo, &["rev-parse", &reference]), sha);
    assert_eq!(git(&f.repo, &["rev-parse", &moved_ref]), f.base);
    assert!(!moved_intent.exists(), "the intended pin has already moved");

    std::fs::remove_file(git_lock).unwrap();
    MergeQueue::open(&queue_dir, f.builds.clone()).unwrap();
    assert!(!intent.exists());
    assert!(git(&f.repo, &["for-each-ref", &reference]).is_empty());
    assert_eq!(git(&f.repo, &["rev-parse", &moved_ref]), f.base);
}

#[test]
fn pin_recovery_requires_the_stored_identity_and_cleans_a_finished_pin() {
    let f = Fixture::new(&[]);
    let sha = f.branch("worker", &[("worker.txt", "worker\n")]);
    let first = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    let first = f.queue.cancel(&first.id, "withdrawn").unwrap();
    let second = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    let queue_dir = f.root.join("queue");
    let finished_ref = format!("refs/mast/merge-queue/{}/tested", first.id);
    let live_ref = format!("refs/mast/merge-queue/{}/tested", second.id);
    let finished_intent = queue_dir.join(format!("tested-pin-intent-{}", first.id));
    let live_intent = queue_dir.join(format!("tested-pin-intent-{}", second.id));
    // Recreate a leftover pin on a finished row and a mismatched intent.
    git(&f.repo, &["update-ref", &finished_ref, &sha]);
    std::fs::write(
        &finished_intent,
        json!({"repo": first.repo, "tested_sha": sha}).to_string(),
    )
    .unwrap();
    std::fs::write(
        &live_intent,
        json!({"repo": second.repo, "tested_sha": f.base}).to_string(),
    )
    .unwrap();

    MergeQueue::open(&queue_dir, f.builds.clone()).unwrap();
    assert!(!finished_intent.exists());
    assert!(git(&f.repo, &["for-each-ref", &finished_ref]).is_empty());
    assert!(live_intent.exists(), "the durable row and intent disagree");
    assert_eq!(git(&f.repo, &["rev-parse", &live_ref]), sha);
}

#[test]
fn a_build_that_could_not_start_or_was_aborted_by_the_host_is_not_the_changes_fault() {
    let f = Fixture::new(&[]);
    let sink = f.sink();
    git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
    let a = f.branch("a", &[("a1.txt", "1\n")]);
    let b = f.branch("b", &[("b1.txt", "1\n")]);

    // The host does not have the commit: the job fails with no exit code.
    *f.builder.start_error.lock().unwrap() =
        Some("commit abc123 is not on this host; push the branch to it first".into());
    let refused = f.queue.submit(f.request("item-a", &a, None)).unwrap();
    f.drive();
    let ended = f.state(&refused);
    assert_eq!(ended.state, LandState::Failed);
    assert!(ended.reason.unwrap().contains("not on this host"));
    *f.builder.start_error.lock().unwrap() = None;

    // The disk-abort gate stops a running job, which then exits with a code.
    let aborted = f.queue.submit(f.request("item-b", &b, None)).unwrap();
    f.drive();
    assert_eq!(f.state(&aborted).state, LandState::Building);
    *f.builder.free_gib.lock().unwrap() = Some(0.5);
    f.builds.tick();
    f.builds.tick();
    *f.builder.exit.lock().unwrap() = Some(143);
    f.drive();
    let ended = f.state(&aborted);
    assert_eq!(ended.state, LandState::Failed, "{:?}", ended.reason);
    assert!(ended.reason.unwrap().contains("abort gate"));

    let all = sink.all();
    assert_eq!(all.len(), 2, "{all:?}");
    for result in &all {
        assert_eq!(
            result.outcome,
            TerminalOutcome::Infra(InfraKind::BuildHost),
            "{result:?}"
        );
        assert!(!result.scoreable());
    }
}

#[test]
fn legacy_remote_shell_exits_are_ambiguous_and_local_child_exits_count() {
    for remote in [false, true] {
        let f = Fixture::on_host(&[], |root| {
            if remote {
                HostProfile::desktop("test-desktop")
            } else {
                HostProfile::local(root.to_path_buf())
            }
        });
        let sink = f.sink();
        git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
        let sha = f.branch("worker", &[("worker.txt", "worker\n")]);
        for code in [126, 127] {
            let request = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
            f.queue.tick();
            *f.builder.exit.lock().unwrap() = Some(code);
            f.builds.tick();
            f.builds.tick();
            let building = f.state(&request);
            let job = f
                .builds
                .get(building.build_job_id.as_deref().unwrap())
                .unwrap();
            assert_eq!(job.exit_code, Some(code));
            assert_eq!(job.state, JobState::Failed);
            if !remote && code == 127 {
                // The local child exited after the engine stopped before
                // recording the supervisor's process group.
                let db = rusqlite::Connection::open(f.root.join("builds/build-jobs.sqlite3"))
                    .unwrap();
                db.execute("UPDATE jobs SET pgid=NULL WHERE id=?1", [&job.id])
                    .unwrap();
                let exit = ExitRecord {
                    version: 1,
                    exit_code: Some(code),
                    ..ExitRecord::default()
                };
                let path = f.builds.config().jobs_dir().join(format!("{}.exit", job.id));
                std::fs::write(path, serde_json::to_vec(&exit).unwrap()).unwrap();
            }

            // Read the stored result after reopening, with no remote marker transport.
            let queue = MergeQueue::open(&f.root.join("queue"), f.builds.clone()).unwrap();
            queue.set_terminal_sink(sink.clone());
            queue.tick();
            assert_eq!(queue.get(&request.id).unwrap().state, LandState::Failed);
            let result = sink.all().pop().unwrap();
            let reason = result.reason.as_deref().unwrap();
            let expected = if remote {
                TerminalOutcome::Infra(InfraKind::BuildHost)
            } else {
                TerminalOutcome::GateFailed
            };
            assert_eq!(result.outcome, expected);
            assert_eq!(result.scoreable(), !remote);
            assert!(reason.contains(&format!("exit {code}")));
            assert_eq!(reason.contains("ambiguous"), remote);
        }
        assert_eq!(sink.all().len(), 2);
    }
}

// ---- delivery outside the lock ------------------------------------------------

/// A sink that uses the queue it reports on, which needs the change lock.
struct ReentrantSink {
    queue: MergeQueue,
    seen: Mutex<Vec<TerminalResult>>,
    extra: Mutex<Option<NewLandRequest>>,
}

impl TerminalSink for ReentrantSink {
    fn record(&self, result: &TerminalResult) {
        self.seen.lock().unwrap().push(result.clone());
        assert!(!self.queue.list().unwrap().is_empty());
        let extra = self.extra.lock().unwrap().take();
        if let Some(extra) = extra {
            self.queue.submit(extra).unwrap();
        }
    }
}

#[test]
fn a_sink_and_a_land_hook_may_use_the_queue_and_still_hear_each_attempt_once() {
    let f = Fixture::new(&[]);
    git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let other = f.branch("other", &[("other.txt", "2\n")]);
    let sink = Arc::new(ReentrantSink {
        queue: f.queue.clone(),
        seen: Mutex::default(),
        extra: Mutex::new(Some(f.request("item-2", &other, None))),
    });
    f.queue.set_terminal_sink(sink.clone());
    let hooked: Arc<Mutex<Vec<String>>> = Arc::default();
    let (hook_queue, hook_log) = (f.queue.clone(), hooked.clone());
    f.queue.set_land_hook(Arc::new(move |request, landed| {
        // The landing is already readable, and the queue is free to use.
        assert!(hook_queue.landed(&landed.work_item_id).unwrap().is_some());
        assert!(!hook_queue.list().unwrap().is_empty());
        hook_log.lock().unwrap().push(request.id.clone());
    }));
    let mut landings = f.queue.watch_landings();
    assert!(!landings.has_changed().unwrap());

    let request = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
    *f.builder.exit.lock().unwrap() = Some(0);
    f.drive();
    // A deadlock would hang here, so the landing runs on a thread with a limit.
    let (done, finished) = std::sync::mpsc::channel();
    let queue = f.queue.clone();
    let id = request.id.clone();
    std::thread::spawn(move || {
        queue.record_verdict(&id, approve(&sha)).unwrap();
        for _ in 0..4 {
            queue.tick();
        }
        done.send(()).unwrap();
    });
    finished
        .recv_timeout(std::time::Duration::from_secs(60))
        .expect("the queue did not deadlock on a sink that uses it");
    f.builds.tick();
    f.drive();

    assert_eq!(f.state(&request).state, LandState::Landed);
    let seen = sink.seen.lock().unwrap().clone();
    let landed: Vec<_> = seen.iter().filter(|r| r.attempt_id == request.id).collect();
    assert_eq!(landed.len(), 1, "{seen:?}");
    assert_eq!(landed[0].outcome, TerminalOutcome::Landed);
    assert_eq!(
        *hooked.lock().unwrap(),
        vec![request.id.clone()],
        "the hook ran once"
    );
    // The change made inside the sink was delivered in its own right.
    assert!(
        f.queue
            .list()
            .unwrap()
            .iter()
            .any(|r| r.work_item_id == "item-2")
    );
    // Each landing ticked the watch.
    assert!(landings.has_changed().unwrap());
    assert_eq!(*landings.borrow_and_update(), 1);
}

struct CallbackSink<F>(F);

impl<F: Fn(&TerminalResult) + Send + Sync> TerminalSink for CallbackSink<F> {
    fn record(&self, result: &TerminalResult) {
        (self.0)(result);
    }
}

#[test]
fn concurrent_landings_drain_in_commit_order_even_when_a_hook_reenters() {
    use mast_engine::living_docs::land::merge_queue_hook;
    use mast_engine::living_docs::{DocDriftStatus, LivingDocStore, default_seed_rules, seed_rows};
    use std::sync::mpsc;
    use std::time::Duration;

    let f = Fixture::new(&[
        ("docs/mcp.md", "# MCP\n"),
        ("crates/mcp/src/tools/echo.rs", "// echo\n"),
    ]);
    let store = Arc::new(LivingDocStore::open(&f.root.join("docs")).unwrap());
    store
        .update("proj", |ledger| {
            seed_rows(&mut ledger.rows, default_seed_rules(), "item", |path| {
                let spec = format!("{}:{path}", f.base);
                try_git(&f.repo, &["cat-file", "-e", &spec])
                    .then(|| git(&f.repo, &["rev-parse", &spec]))
            });
        })
        .unwrap();

    git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
    let code = f.branch("code", &[("crates/mcp/src/tools/echo.rs", "// echo 2\n")]);
    let doc = f.branch("doc", &[("docs/mcp.md", "# MCP\nUpdated\n")]);
    let first = f.queue.submit(f.request("code", &code, None)).unwrap();
    let second = f.queue.submit(f.request("doc", &doc, None)).unwrap();
    let third = f.queue.submit(f.request("withdrawn", &doc, None)).unwrap();
    *f.builder.exit.lock().unwrap() = Some(0);
    f.drive();
    f.queue.record_verdict(&first.id, approve(&code)).unwrap();
    f.queue.record_verdict(&second.id, approve(&doc)).unwrap();

    let trace = Arc::new(Mutex::new(Vec::new()));
    let (entered, started) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let resume = Mutex::new(resume);
    let seen = trace.clone();
    f.queue
        .set_terminal_sink(Arc::new(CallbackSink(move |result: &TerminalResult| {
            seen.lock()
                .unwrap()
                .push((result.work_item_id.clone(), "terminal"));
            if result.work_item_id == "code" {
                entered.send(()).unwrap();
                resume
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(20))
                    .unwrap();
            }
        })));
    let seen = trace.clone();
    let queue = f.queue.clone();
    let apply_docs = merge_queue_hook(&f.queue, store.clone());
    f.queue.set_land_hook(Arc::new(move |request, landed| {
        apply_docs(request, landed);
        seen.lock()
            .unwrap()
            .push((request.work_item_id.clone(), "land"));
        if request.work_item_id == "code" {
            queue
                .cancel(&third.id, "withdrawn during the callback")
                .unwrap();
        }
    }));
    let mut landings = f.queue.watch_landings();

    let queue = f.queue.clone();
    let (done, delivered) = mpsc::channel();
    let first_thread = std::thread::spawn(move || {
        queue.step(&first.repo, LEAD_REF).unwrap();
        done.send(()).unwrap();
    });
    started
        .recv_timeout(Duration::from_secs(10))
        .expect("first terminal callback entered");

    let queue = f.queue.clone();
    let builds = f.builds.clone();
    let (done, committed) = mpsc::channel();
    let second_thread = std::thread::spawn(move || {
        queue.step(&second.repo, LEAD_REF).unwrap(); // prepare
        builds.tick();
        builds.tick();
        queue.step(&second.repo, LEAD_REF).unwrap(); // build result
        queue.step(&second.repo, LEAD_REF).unwrap(); // land
        done.send(queue.get(&second.id).unwrap().state).unwrap();
    });
    let second_state = committed.recv_timeout(Duration::from_secs(10));
    let while_first_blocked = trace.lock().unwrap().clone();
    release.send(()).unwrap();
    delivered
        .recv_timeout(Duration::from_secs(10))
        .expect("ordered drain finished");
    first_thread.join().unwrap();
    second_thread.join().unwrap();

    assert_eq!(second_state.unwrap(), LandState::Landed);
    assert_eq!(while_first_blocked, [("code".to_owned(), "terminal")]);
    assert_eq!(
        *trace.lock().unwrap(),
        [
            ("code".to_owned(), "terminal"),
            ("code".to_owned(), "land"),
            ("doc".to_owned(), "terminal"),
            ("doc".to_owned(), "land"),
            ("withdrawn".to_owned(), "terminal"),
        ]
    );
    assert_eq!(*landings.borrow_and_update(), 2);
    // The worker applies the lands in land order and clears each marker, so
    // once none is pending the second land (the doc) is recorded.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !store.apply_pending("proj").is_empty() {
        assert!(std::time::Instant::now() < deadline, "the worker did not apply both lands");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let doc_hash = git(&f.repo, &["rev-parse", &format!("{doc}:docs/mcp.md")]);
    let ledger_doc = || {
        store
            .ledger("proj")
            .rows
            .into_iter()
            .find(|row| row.doc_id == "repo:docs/mcp.md")
            .unwrap()
    };
    assert_eq!(ledger_doc().current_hash, doc_hash);
    assert_eq!(ledger_doc().drift_status, DocDriftStatus::Fresh);
}

#[test]
fn a_landing_counts_only_for_the_project_whose_branch_it_reached() {
    let f = Fixture::new(&[]);
    let ready = ready_to_land(&f);
    assert!(
        !f.queue.landed_for_project("item-1", "proj").unwrap(),
        "not landed yet"
    );
    let candidate = ready.candidate_sha.clone().unwrap();
    f.queue.tick();
    assert_eq!(f.state(&ready).state, LandState::Landed);
    assert_eq!(f.target().as_deref(), Some(candidate.as_str()));
    // It landed on mast/int/proj/lead.
    assert!(f.queue.landed("item-1").unwrap().is_some());
    assert!(f.queue.landed_for_project("item-1", "proj").unwrap());
    assert!(!f.queue.landed_for_project("item-1", "other").unwrap());
    assert!(!f.queue.landed_for_project("item-2", "proj").unwrap());
}

#[tokio::test]
async fn model_fit_recovers_landed_review_pins_and_infrastructure_from_the_queue() {
    use mast_engine::artifacts::ArtifactsService;
    use mast_engine::model_fit::{AttemptEnd, ModelFitLedger, RunRecord, read_model_stats};

    let f = Fixture::new(&[]);
    git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
    let sha = f.branch("worker", &[("worker.txt", "1\n")]);
    let resolver = FakeResolver { repo: f.repo.clone(), base: f.base.clone(), with_plan: true };
    let (workspace, event) = completion_event(&f, "worker", &sha);
    let ledger = ModelFitLedger::open(&f.root).unwrap();
    let run = RunRecord {
        record_id: mast_proto::derive_id("worker", "model-fit-attempt"),
        work_item_id: event.work_item_id.clone(),
        chat_id: "worker".into(),
        parent_chat_id: Some("manager".into()),
        at_start: 1,
        at_end: 2,
        task_class: mast_proto::TaskClass::default(),
        harness: "claudeCode".into(),
        model: Some("claude-sonnet-5-5".into()),
        version: None,
        effort: None,
        tier: None,
        context_window_tokens: Some(200_000),
        peak_context_tokens: None,
        usage: None,
        end: AttemptEnd::Reported(sha.clone()),
        canary: false,
        experiment_pinned: false,
        link: None,
        launch_role: None,
    };
    ledger.record_run(&run).unwrap();
    let request = land_for_completion(&workspace, &f.queue, &resolver, &event).unwrap().unwrap();
    *f.builder.exit.lock().unwrap() = Some(0);
    f.drive();
    for _ in 0..2 {
        f.queue.record_verdict(&request.id, approve(&sha)).unwrap();
    }
    f.drive();
    assert_eq!(f.state(&request).state, LandState::Landed);

    let next_sha = f.branch("pinned", &[("pinned.txt", "2\n")]);
    let mut pinned_request = f.request("pinned-item", &next_sha, None);
    pinned_request.routing = Some(routing(true));
    let pinned = f.queue.submit(pinned_request).unwrap();
    f.drive();
    f.queue.record_verdict(&pinned.id, approve(&next_sha)).unwrap();
    f.drive();
    assert_eq!(f.state(&pinned).state, LandState::Landed);

    let infra_sha = f.branch("infra", &[("infra.txt", "3\n")]);
    let infra = f.queue.submit(f.request("infra-item", &infra_sha, None)).unwrap();
    *f.builder.start_error.lock().unwrap() = Some("host refused to start".into());
    f.drive();
    assert_eq!(f.state(&infra).state, LandState::Failed);
    let infra_retry = f
        .queue
        .submit(f.request("infra-item", &infra_sha, None))
        .unwrap();
    f.queue.cancel(&infra_retry.id, "withdrawn").unwrap();

    // Give the queued receipts a historical revision so recovery must use
    // the saved marker even when the process running the replay has changed.
    let queue_db = rusqlite::Connection::open(f.root.join("queue/merge-queue.sqlite3")).unwrap();
    assert_eq!(
        queue_db
            .execute(
                "UPDATE requests SET data=json_set(data,
                '$.terminal.build.build_revision','saved-terminal-revision',
                '$.savedVerdicts[0].build.build_revision','saved-review-revision')
             WHERE id=?1",
                [&request.id],
            )
            .unwrap(),
        1,
    );
    drop(queue_db);

    assert!(
        read_model_stats(&f.root)
            .unwrap()
            .terminal_attempts
            .is_empty()
    );
    drop(ledger);
    let ledger_db = rusqlite::Connection::open(f.root.join("model-fit.sqlite3")).unwrap();
    let mut first_snapshot = None;
    for missing in [None, Some("review"), Some("terminal"), None] {
        match missing {
            Some("review") => assert_eq!(
                ledger_db
                    .execute(
                        "DELETE FROM run_records WHERE kind='review' AND work_item_id=?1",
                        [&event.work_item_id],
                    )
                    .unwrap(),
                1
            ),
            Some("terminal") => assert_eq!(
                ledger_db
                    .execute(
                        "DELETE FROM run_terminal_attempts WHERE attempt_id=?1",
                        [&request.id],
                    )
                    .unwrap(),
                1
            ),
            _ => {}
        }
        let queue = MergeQueue::open(&f.root.join("queue"), f.builds.clone()).unwrap();
        let ledger = ModelFitLedger::open(&f.root).unwrap();
        let recorder = ledger.observe_merge_queue(
            &queue, workspace.clone(), ArtifactsService::new(workspace.clone()), None,
        ).unwrap();
        assert_eq!(land_for_completion(&workspace, &queue, &resolver, &event).unwrap().unwrap().id, request.id);
        drop(queue);
        recorder.await.unwrap();

        let snapshot = serde_json::to_vec(&read_model_stats(&f.root).unwrap()).unwrap();
        match &first_snapshot {
            Some(first) => assert_eq!(&snapshot, first, "replay with missing {missing:?}"),
            None => first_snapshot = Some(snapshot),
        }
    }
    let stats = read_model_stats(&f.root).unwrap();
    assert_eq!(stats.outcomes.len(), 1);
    assert_eq!(stats.outcomes[0]["attribution"], "success");
    assert_eq!(stats.terminal_attempts.len(), 4);
    let first_export = serde_json::to_vec(&stats).unwrap();
    let second_export = serde_json::to_vec(&read_model_stats(&f.root).unwrap()).unwrap();
    assert_eq!(first_export, second_export);
    let terminal = |id: &str| {
        stats
            .terminal_attempts
            .iter()
            .find(|row| row.attempt_id == id)
            .unwrap()
    };
    assert_eq!(
        terminal(&request.id).landed_sha.as_deref(),
        Some(
            f.queue
                .landed(&event.work_item_id)
                .unwrap()
                .unwrap()
                .landed_sha
                .as_str()
        )
    );
    assert_eq!(terminal(&request.id).accepted, Some(true));
    assert_eq!(
        terminal(&request.id).build_revision,
        "saved-terminal-revision"
    );
    let metering = &terminal(&request.id).metering;
    use mast_engine::model_fit::Metered;
    assert_eq!(
        metering.operation_id,
        Metered::Known(mast_proto::dispatch_operation_id(
            mast_proto::DispatchKind::Review,
            &event.work_item_id,
            &sha,
        )),
    );
    assert_eq!(metering.device_id, Metered::Known("device".into()));
    assert_eq!(metering.package_id, Metered::default());
    assert_eq!(
        metering.task_role,
        Metered::Known(mast_proto::TaskRole::Implementer)
    );
    assert_eq!(metering.context_window_tokens, Some(200_000));
    let acceptance = metering.acceptance_receipt.as_ref().unwrap();
    let landing = metering.landing_receipt.as_ref().unwrap();
    assert_eq!(acceptance.reviewed_sha, sha);
    assert_eq!(landing.target_ref, LEAD_REF);
    assert_eq!(
        Some(landing.sha.as_str()),
        terminal(&request.id).landed_sha.as_deref()
    );
    assert!(landing.at_ms >= acceptance.at_ms);
    assert_eq!(terminal(&pinned.id).experiment_pinned, Some(true));
    assert_eq!(terminal(&pinned.id).attribution, "excluded");
    assert_eq!(terminal(&infra.id).terminal_outcome, "infra");
    assert_eq!(terminal(&infra.id).attribution, "excluded");
    assert_eq!(
        terminal(&infra.id).metering.infrastructure_failure,
        Some(InfraKind::BuildHost)
    );
    let retry = terminal(&infra_retry.id).metering.retry.as_ref().unwrap();
    assert_eq!(retry.previous_attempt_id, infra.id);
    assert_eq!(
        retry.cause,
        mast_engine::merge_queue::terminal::RetryCause::Infrastructure
    );
    let reviews: Vec<_> = stats
        .runs
        .iter()
        .filter(|row| row["kind"] == "review" && row["work_item_id"] == event.work_item_id)
        .collect();
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0]["record_id"], acceptance.review_record_id);
    assert_eq!(reviews[0]["approved"], true);
    assert_eq!(reviews[0]["build_revision"], "saved-review-revision");
    assert_eq!(reviews[0]["cross_family"], true);
    assert!(reviews[0]["findings_high"].is_null());
}

#[tokio::test]
async fn model_fit_shares_gate_scores_and_scores_a_second_request_from_the_same_chat() {
    use mast_engine::artifacts::ArtifactsService;
    use mast_engine::model_fit::{
        AttemptEnd, FailureKind, ModelFitLedger, ModelTier, RunRecord, TaskResult, read_model_stats,
    };

    let f = Fixture::new(&[]);
    git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
    let sha = f.branch("worker", &[("worker.txt", "1\n")]);
    let (workspace, event) = completion_event(&f, "worker", &sha);
    let request = || {
        let mut request = f.request(&event.work_item_id, &sha, None);
        request.owner.chat_id = event.worker_chat_id.clone();
        request
    };
    let failed = f.queue.submit(request()).unwrap();
    *f.builder.exit.lock().unwrap() = Some(101);
    f.drive();
    assert_eq!(f.state(&failed).state, LandState::Failed);

    let ledger = ModelFitLedger::open(&f.root).unwrap();
    let mut run = RunRecord {
        record_id: mast_proto::derive_id("worker", "model-fit-attempt"),
        work_item_id: event.work_item_id.clone(),
        chat_id: "worker".into(),
        parent_chat_id: None,
        at_start: 1,
        at_end: 2,
        task_class: mast_proto::TaskClass::default(),
        harness: "claudeCode".into(),
        model: Some("claude-sonnet-5-5".into()),
        version: None,
        effort: None,
        tier: Some(ModelTier::Medium),
        context_window_tokens: None,
        peak_context_tokens: None,
        usage: None,
        end: AttemptEnd::VerifiedGate {
            attempt_id: failed.id.clone(),
            result: TaskResult::Failed(FailureKind::GateCompileOrTestFail),
        },
        canary: false,
        experiment_pinned: false,
        link: None,
        launch_role: None,
    };
    ledger.record_run(&run).unwrap();
    let retry = f.queue.submit(request()).unwrap();
    assert_ne!(failed.id, retry.id);
    *f.builder.exit.lock().unwrap() = Some(0);
    f.drive();
    f.queue.record_verdict(&retry.id, approve(&sha)).unwrap();
    f.drive();
    assert_eq!(f.state(&retry).state, LandState::Landed);

    let queue = MergeQueue::open(&f.root.join("queue"), f.builds.clone()).unwrap();
    let recorder = ledger
        .observe_merge_queue(
            &queue,
            workspace.clone(),
            ArtifactsService::new(workspace),
            None,
        )
        .unwrap();
    drop(queue);
    recorder.await.unwrap();

    run.end = AttemptEnd::VerifiedGate {
        attempt_id: retry.id.clone(),
        result: TaskResult::CleanPass,
    };
    ledger.record_run(&run).unwrap();
    let stats = read_model_stats(&f.root).unwrap();
    assert_eq!(stats.terminal_attempts.len(), 2);
    assert_eq!(stats.outcomes.len(), 2);
    assert_eq!(
        stats
            .runs
            .iter()
            .filter(|row| row["kind"] == "task")
            .count(),
        1
    );
    let retry_evidence = stats
        .terminal_attempts
        .iter()
        .find(|row| row.attempt_id == retry.id)
        .unwrap()
        .metering
        .retry
        .as_ref()
        .unwrap();
    assert_eq!(retry_evidence.previous_attempt_id, failed.id);
    assert_eq!(
        retry_evidence.cause,
        mast_engine::merge_queue::terminal::RetryCause::GateFailure
    );
    for (id, status) in [(failed.id, "gate_failed"), (retry.id, "landed")] {
        let attempt = stats
            .terminal_attempts
            .iter()
            .find(|attempt| attempt.attempt_id == id)
            .unwrap();
        assert_eq!(attempt.terminal_outcome, status);
        let score_id = attempt.scored_outcome_id.as_deref().unwrap();
        assert_eq!(
            stats
                .outcomes
                .iter()
                .filter(|score| score["outcome_id"] == score_id)
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn model_fit_distinguishes_stale_refs_withdrawal_and_recovered_landing() {
    use mast_engine::artifacts::ArtifactsService;
    use mast_engine::model_fit::{ModelFitLedger, read_model_stats};

    for case in [
        "stale",
        "missing_ref",
        "old_candidate",
        "cancelled",
        "unverifiable",
        "recovered",
    ] {
        let f = Fixture::new(&[]);
        let request = if case == "old_candidate" {
            git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
            let sha = f.branch("worker", &[("worker.txt", "1\n")]);
            let request = f.queue.submit(f.request("item-1", &sha, None)).unwrap();
            *f.builder.exit.lock().unwrap() = Some(0);
            f.drive();
            let ready = f.state(&request);
            f.queue
                .record_verdict(&ready.id, approve(ready.candidate_sha.as_ref().unwrap()))
                .unwrap();
            f.state(&ready)
        } else {
            ready_to_land(&f)
        };
        let reviewed_sha = &request.verdict.as_ref().unwrap().reviewed_sha;
        let (workspace, _) = completion_event(&f, "worker", &request.tested_sha);
        let candidate = request.candidate_sha.as_ref().unwrap();
        match case {
            "stale" => {
                // Another path already integrated the tested commit.
                git(&f.repo, &["update-ref", LEAD_REF, &request.tested_sha]);
                f.drive();
            }
            "missing_ref" => {
                git(&f.repo, &["update-ref", "-d", LEAD_REF]);
                f.drive();
            }
            "old_candidate" => {
                let other = f.branch("other", &[("other.txt", "2\n")]);
                git(&f.repo, &["update-ref", LEAD_REF, &other]);
                f.drive();
                let replacement = f.state(&request);
                assert_eq!(replacement.state, LandState::AwaitingReview);
                assert_ne!(replacement.candidate_sha, request.candidate_sha);
                assert!(replacement.verdict.is_none());
                f.queue.cancel(&request.id, "withdrawn").unwrap();
            }
            "cancelled" => {
                f.queue.cancel(&request.id, "withdrawn").unwrap();
            }
            "unverifiable" => {
                let moved = f.root.join("moved-repo");
                // The candidate may have landed, but the queue cannot read the ref.
                git(&f.repo, &["update-ref", LEAD_REF, candidate]);
                std::fs::rename(&f.repo, &moved).unwrap();
                let cancelled = f.queue.force_cancel(&request.id, "unreadable").unwrap();
                assert!(
                    cancelled
                        .reason
                        .unwrap()
                        .contains("landing status unverifiable")
                );
                std::fs::rename(&moved, &f.repo).unwrap();
            }
            "recovered" => {
                git(&f.repo, &["update-ref", LEAD_REF, candidate]);
                f.queue.cancel(&request.id, "too late").unwrap();
            }
            _ => unreachable!(),
        }
        let queue = MergeQueue::open(&f.root.join("queue"), f.builds.clone()).unwrap();
        let ledger = ModelFitLedger::open(&f.root).unwrap();
        let recorder = ledger
            .observe_merge_queue(
                &queue,
                workspace.clone(),
                ArtifactsService::new(workspace),
                None,
            )
            .unwrap();
        queue.tick();
        drop(queue);
        recorder.await.unwrap();

        let stats = read_model_stats(&f.root).unwrap();
        let [terminal] = stats.terminal_attempts.as_slice() else {
            panic!("expected one terminal observation for {case}");
        };
        let [review] = stats.runs.as_slice() else {
            panic!("expected one review observation for {case}");
        };
        assert_eq!(review["reviewed_sha"], reviewed_sha.as_str());
        assert_eq!(review["approved"], true);
        if case == "recovered" {
            assert_eq!(terminal.terminal_outcome, "landed");
            assert_eq!(
                terminal.metering.landing_receipt.as_ref().unwrap().sha,
                *candidate
            );
        } else {
            let expected = if case == "missing_ref" {
                "infra"
            } else {
                "cancelled"
            };
            assert_eq!(terminal.terminal_outcome, expected, "{case}");
            assert!(terminal.metering.landing_receipt.is_none(), "{case}");
            assert!(terminal.scored_outcome_id.is_none(), "{case}");
        }
        if case == "missing_ref" {
            assert_eq!(
                terminal.metering.infrastructure_failure,
                Some(InfraKind::Git)
            );
        }
        if case == "stale" {
            assert!(
                terminal
                    .metering
                    .target_requeues
                    .is_some_and(|count| count > 0)
            );
            assert_eq!(terminal.accepted, Some(true));
        }
        if case == "old_candidate" {
            assert!(terminal.metering.acceptance_receipt.is_none());
        } else {
            let receipt = terminal.metering.acceptance_receipt.as_ref().unwrap();
            assert_eq!(
                receipt.review_record_id,
                review["record_id"].as_str().unwrap()
            );
        }
    }
}

// ---- auto-landing (item 6ad8c8b1) ------------------------------------------

use mast_engine::merge_queue::autoland::{ArmRequest, AutolandPolicy};
use mast_engine::merge_queue::LandedRecord;
use std::sync::atomic::{AtomicBool, Ordering};

const PASSING: &str = "test result: ok. 3 passed; 0 failed; 0 ignored";

struct TestPolicy {
    manager: AtomicBool,
    action_open: AtomicBool,
    landed: Mutex<Vec<String>>,
    reviewer: Mutex<Option<String>>,
}

impl TestPolicy {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            manager: AtomicBool::new(true),
            action_open: AtomicBool::new(false),
            landed: Mutex::new(Vec::new()),
            reviewer: Mutex::new(None),
        })
    }
}

impl AutolandPolicy for TestPolicy {
    fn manager_current(&self, _: &mast_engine::merge_queue::autoland::ArmRecord) -> bool {
        self.manager.load(Ordering::SeqCst)
    }
    fn action_open(&self, _: &LandRequest) -> bool {
        self.action_open.load(Ordering::SeqCst)
    }
    fn is_reviewer(&self, _: &LandRequest, chat: &str) -> bool {
        self.reviewer.lock().unwrap().as_deref().is_none_or(|only| only == chat)
    }
    fn landed(&self, request: &LandRequest, _: &LandedRecord) {
        self.landed.lock().unwrap().push(request.id.clone());
    }
}

/// Plans every completion onto the armed lane, naming the one local branch at
/// the tested commit, like the engine's resolver.
struct AutoResolver {
    repo: PathBuf,
    base: String,
    project: String,
}

impl LandPlanResolver for AutoResolver {
    fn resolve(&self, event: &CompletionEvent) -> Result<Option<LandPlan>, String> {
        let branch = git(
            &self.repo,
            &["for-each-ref", "--points-at", &event.tested_sha, "--format=%(refname:short)", "refs/heads"],
        );
        let mut plan = FakeResolver { repo: self.repo.clone(), base: self.base.clone(), with_plan: true }
            .resolve(event)?
            .unwrap();
        plan.branch = branch.lines().next().unwrap_or_default().to_owned();
        plan.target_ref = format!("mast/int/{}/lead", self.project);
        plan.project_id = self.project.clone();
        plan.auto = true;
        Ok(Some(plan))
    }
}

/// One more completion in the workspace `completion_event` made: its own
/// project item, Manager and worker.
fn extra_event(workspace: &WorkspaceHost, n: usize, sha: &str) -> CompletionEvent {
    let (worker, manager) = (format!("worker-x{n}"), format!("manager-x{n}"));
    for chat in [&worker, &manager] {
        workspace.create_chat(chat, Some("space"), Some("device"), None, None).unwrap();
    }
    let item = outline(workspace, json!({
        "op": "createWorkItem", "spaceId": "space", "operationId": format!("extra-item-{n}"), "title": "Extra"
    }))
    .work_item_id
    .unwrap();
    outline(workspace, json!({
        "op": "updateWorkItem", "workItemId": item, "operationId": format!("extra-project-{n}"),
        "changes": {"isProject": true}
    }));
    workspace.adopt_standing_role(StandingRoleKind::Manager, &item, &manager, &[]).unwrap();
    assign_completion_worker(workspace, &item, &worker, &format!("extra-assign-{n}"));
    let snapshot = mast_doc::materialize_work_outline("space", &workspace.work_outline_inputs("space"));
    let generation = snapshot.assignments.iter().find(|row| row.chat_id == worker).unwrap().generation.clone();
    CompletionEvent {
        worker_chat_id: worker,
        work_item_id: item,
        space_id: "space".into(),
        assignment_generation: generation,
        manager_chat_id: manager,
        tested_sha: sha.into(),
        evidence: "nextest: 12 passed".into(),
        reviewer_chat_id: Some("reviewer-chat".into()),
    }
}

fn arm_request(f: &Fixture) -> ArmRequest {
    ArmRequest {
        project_id: "proj".into(),
        lead: "lead".into(),
        repo: f.repo.clone(),
        build: BuildSpec { argv: vec!["true".into()], timeout_secs: None, awaiting_approval: false },
        armer_chat_id: "manager".into(),
        accept_same_family_reviewer: false,
        expected_generation: 0,
    }
}

fn auto_drive(f: &Fixture) {
    for _ in 0..4 {
        f.queue.tick_auto();
        f.builds.tick();
        f.builds.tick();
    }
}

fn auto_fixture() -> (Fixture, Arc<TestPolicy>, AutoResolver) {
    let f = Fixture::new(&[]);
    git(&f.repo, &["update-ref", LEAD_REF, &f.base]);
    let policy = TestPolicy::new();
    f.queue.set_autoland_policy(policy.clone());
    let resolver = AutoResolver { repo: f.repo.clone(), base: f.base.clone(), project: "proj".into() };
    *f.builder.exit.lock().unwrap() = Some(0);
    *f.builder.summary.lock().unwrap() = Some(PASSING.into());
    (f, policy, resolver)
}

fn auto_request(f: &Fixture, resolver: &AutoResolver, workspace: &WorkspaceHost, event: &CompletionEvent) -> LandRequest {
    let _ = f;
    land_for_completion(workspace, &f.queue, resolver, event).unwrap().unwrap()
}

fn by_reviewer(sha: &str, reviewer: &str) -> ReviewVerdict {
    ReviewVerdict { approved: true, reviewed_sha: sha.into(), reviewer_chat_id: reviewer.into(), summary: "ok".into() }
}

#[tokio::test]
async fn an_unarmed_lane_never_auto_lands_and_an_armed_one_lands_once_and_tells_the_manager() {
    let (f, policy, resolver) = auto_fixture();
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let (workspace, event) = completion_event(&f, "worker", &sha);
    let request = auto_request(&f, &resolver, &workspace, &event);
    assert!(request.auto);
    auto_drive(&f);
    assert_eq!(f.state(&request).state, LandState::Queued, "an unarmed lane is not stepped");
    assert_eq!(f.target().as_deref(), Some(f.base.as_str()));

    f.queue.arm(arm_request(&f)).unwrap();
    auto_drive(&f);
    f.queue.record_verdict(&request.id, by_reviewer(&sha, "reviewer-chat")).unwrap();
    auto_drive(&f);
    let landed = f.state(&request);
    assert_eq!(landed.state, LandState::Landed, "{:?}", landed.reason);
    assert_eq!(f.target(), landed.candidate_sha);
    assert_eq!(*policy.landed.lock().unwrap(), vec![request.id.clone()]);
    auto_drive(&f);
    assert_eq!(policy.landed.lock().unwrap().len(), 1, "one notice per landing");
}

#[tokio::test]
async fn a_non_auto_request_at_the_lane_head_does_not_starve_an_auto_request() {
    let (f, _policy, resolver) = auto_fixture();
    f.queue.arm(arm_request(&f)).unwrap();
    let manual_sha = f.branch("manual", &[("manual.txt", "m\n")]);
    let manual = f.queue.submit(f.request("manual-item", &manual_sha, None)).unwrap();
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let (workspace, event) = completion_event(&f, "worker", &sha);
    let request = auto_request(&f, &resolver, &workspace, &event);
    auto_drive(&f);
    f.queue.record_verdict(&request.id, by_reviewer(&sha, "reviewer-chat")).unwrap();
    auto_drive(&f);
    assert_eq!(f.state(&request).state, LandState::Landed);
    assert_eq!(f.state(&manual).state, LandState::Queued, "the driver never steps an explicit submit");
}

#[tokio::test]
async fn three_failed_auto_attempts_disarm_the_lane_but_an_explicit_conflict_is_no_strike() {
    let (f, _policy, resolver) = auto_fixture();
    f.queue.arm(arm_request(&f)).unwrap();
    // A conflicted explicit submit is recorded at once and counts nothing.
    let target = f.branch("target", &[("a.txt", "target\n")]);
    git(&f.repo, &["update-ref", LEAD_REF, &target]);
    let conflicting = f.branch("conflicting", &[("a.txt", "worker\n")]);
    let explicit = f.queue.submit(f.request("explicit", &conflicting, None)).unwrap();
    assert_eq!(explicit.state, LandState::Conflicted);
    assert_eq!(f.queue.arm_record("proj", "lead").unwrap().unwrap().strikes, 0);
    git(&f.repo, &["update-ref", LEAD_REF, &f.base]);

    *f.builder.exit.lock().unwrap() = Some(101);
    let (workspace, first) = completion_event(&f, "worker", &f.branch("w0", &[("w0.txt", "0\n")]));
    let mut events = vec![first];
    for n in 1..3 {
        let sha = f.branch(&format!("w{n}"), &[(&format!("w{n}.txt"), "x\n")]);
        events.push(extra_event(&workspace, n, &sha));
    }
    for (n, event) in events.iter().enumerate() {
        let request = auto_request(&f, &resolver, &workspace, event);
        auto_drive(&f);
        assert_eq!(f.state(&request).state, LandState::Failed);
        let arm = f.queue.arm_record("proj", "lead").unwrap().unwrap();
        assert_eq!(arm.armed, n < 2, "strike {}", n + 1);
    }
    let arm = f.queue.arm_record("proj", "lead").unwrap().unwrap();
    assert!(arm.disarm_reason.unwrap().contains("three"));
}

#[tokio::test]
async fn the_guards_hold_a_request_until_they_pass() {
    let (f, policy, resolver) = auto_fixture();
    f.queue.arm(arm_request(&f)).unwrap();
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let (workspace, event) = completion_event(&f, "worker", &sha);
    let request = auto_request(&f, &resolver, &workspace, &event);
    auto_drive(&f);
    // The implementer cannot review its own change.
    f.queue.record_verdict(&request.id, by_reviewer(&sha, "worker")).unwrap();
    auto_drive(&f);
    assert_eq!(f.state(&request).state, LandState::AwaitingReview);
    assert_eq!(f.target().as_deref(), Some(f.base.as_str()));
    f.queue.record_verdict(&request.id, by_reviewer(&sha, "reviewer-chat")).unwrap();

    policy.manager.store(false, Ordering::SeqCst);
    auto_drive(&f);
    assert_eq!(f.state(&request).state, LandState::AwaitingReview, "a superseded Manager's arm does not land");
    policy.manager.store(true, Ordering::SeqCst);
    policy.action_open.store(true, Ordering::SeqCst);
    auto_drive(&f);
    assert_eq!(f.state(&request).state, LandState::AwaitingReview, "an open Required Action holds the land");
    policy.action_open.store(false, Ordering::SeqCst);
    auto_drive(&f);
    assert_eq!(f.state(&request).state, LandState::Landed);
}

#[tokio::test]
async fn a_build_without_passing_tests_does_not_land() {
    let (f, _policy, resolver) = auto_fixture();
    f.queue.arm(arm_request(&f)).unwrap();
    *f.builder.summary.lock().unwrap() = Some("test result: ok. 0 passed; 0 failed; 0 ignored".into());
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let (workspace, event) = completion_event(&f, "worker", &sha);
    let request = auto_request(&f, &resolver, &workspace, &event);
    auto_drive(&f);
    f.queue.record_verdict(&request.id, by_reviewer(&sha, "reviewer-chat")).unwrap();
    auto_drive(&f);
    assert_eq!(f.state(&request).state, LandState::AwaitingReview);
    assert_eq!(f.target().as_deref(), Some(f.base.as_str()));
}

#[tokio::test]
async fn a_branch_that_moved_after_testing_fails_the_land() {
    let (f, _policy, resolver) = auto_fixture();
    f.queue.arm(arm_request(&f)).unwrap();
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let (workspace, event) = completion_event(&f, "worker", &sha);
    let request = auto_request(&f, &resolver, &workspace, &event);
    auto_drive(&f);
    f.queue.record_verdict(&request.id, by_reviewer(&sha, "reviewer-chat")).unwrap();
    git(&f.repo, &["branch", "-f", "one", &f.base]);
    auto_drive(&f);
    assert_eq!(f.state(&request).state, LandState::Failed);
    assert_eq!(f.target().as_deref(), Some(f.base.as_str()));
}

#[tokio::test]
async fn an_ai_attribution_trailer_fails_the_land() {
    let (f, _policy, resolver) = auto_fixture();
    f.queue.arm(arm_request(&f)).unwrap();
    git(&f.repo, &["checkout", "-q", "-b", "one", &f.base]);
    let sha = commit(&f.repo, &[("one.txt", "1\n")], "change\n\nCo-Authored-By: Claude <noreply@anthropic.com>");
    git(&f.repo, &["checkout", "-q", "main"]);
    let (workspace, event) = completion_event(&f, "worker", &sha);
    let request = auto_request(&f, &resolver, &workspace, &event);
    auto_drive(&f);
    f.queue.record_verdict(&request.id, by_reviewer(&sha, "reviewer-chat")).unwrap();
    auto_drive(&f);
    assert_eq!(f.state(&request).state, LandState::Failed);
    assert_eq!(f.target().as_deref(), Some(f.base.as_str()));
}

#[tokio::test]
async fn arming_is_refused_off_the_integration_branches_and_survives_a_reopen() {
    let (f, _policy, _resolver) = auto_fixture();
    let mut bad = arm_request(&f);
    bad.lead = "a/b".into();
    assert!(f.queue.arm(bad).is_err());
    let mut awaiting = arm_request(&f);
    awaiting.build.awaiting_approval = true;
    assert!(f.queue.arm(awaiting).is_err());
    let armed = f.queue.arm(arm_request(&f)).unwrap();
    assert_eq!(armed.integration_ref, LEAD_REF);

    let queue = MergeQueue::open(&f.root.join("queue"), f.builds.clone()).unwrap();
    let again = queue.arm_record("proj", "lead").unwrap().unwrap();
    assert!(again.armed);
    assert_eq!(again.arm_generation, armed.arm_generation);
    queue.disarm("proj", "lead", "done").unwrap();
    assert!(!queue.arm_record("proj", "lead").unwrap().unwrap().armed);
    // A repeat is a no-op.
    queue.disarm("proj", "lead", "again").unwrap();
}

#[tokio::test]
async fn an_explicit_submit_to_main_or_an_armed_ref_stays_queued() {
    let (f, _policy, _resolver) = auto_fixture();
    f.queue.arm(arm_request(&f)).unwrap();
    let a = f.branch("a", &[("a1.txt", "1\n")]);
    let b = f.branch("b", &[("b1.txt", "1\n")]);
    let on_lead = f.queue.submit(f.request("item-a", &a, None)).unwrap();
    let mut main = f.request("item-b", &b, None);
    main.target_ref = "main".into();
    let on_main = f.queue.submit(main).unwrap();
    auto_drive(&f);
    assert_eq!(f.state(&on_lead).state, LandState::Queued);
    assert!(!on_lead.auto && !on_main.auto);
    assert_eq!(f.state(&on_main).state, LandState::Queued);
}

#[tokio::test]
async fn a_published_review_feeds_the_verdict_once() {
    let (f, _policy, resolver) = auto_fixture();
    f.queue.arm(arm_request(&f)).unwrap();
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let (workspace, event) = completion_event(&f, "worker", &sha);
    let request = auto_request(&f, &resolver, &workspace, &event);
    auto_drive(&f);
    assert_eq!(f.state(&request).state, LandState::AwaitingReview);
    let review = |hint: &str, head: &str| -> mast_proto::ReviewSidecar {
        serde_json::from_value(json!({
            "schema": "mast.review.v1",
            "pr": {"repo": "o/r", "number": 1, "headSha": head, "baseSha": f.base},
            "summary": "looks right",
            "verdictHint": hint,
            "steps": [], "highlights": [], "questions": [], "suggestedComments": []
        }))
        .unwrap()
    };
    // A review of some other commit and an unclear hint record nothing.
    f.queue.feed_review("reviewer-chat", &review("approve", &f.base));
    f.queue.feed_review("reviewer-chat", &review("maybe", &sha));
    assert!(f.state(&request).verdict.is_none());
    f.queue.feed_review("reviewer-chat", &review("approve", &sha));
    let verdict = f.state(&request).verdict.unwrap();
    assert!(verdict.approved);
    assert_eq!(verdict.reviewer_chat_id, "reviewer-chat");
    // A replay, even a contrary one, changes nothing.
    f.queue.feed_review("reviewer-chat", &review("reject", &sha));
    assert!(f.state(&request).verdict.unwrap().approved);
}

#[tokio::test]
async fn a_verdict_from_a_chat_that_is_not_the_dispatched_reviewer_is_ignored_and_does_not_land() {
    let (f, policy, resolver) = auto_fixture();
    *policy.reviewer.lock().unwrap() = Some("reviewer-chat".into());
    f.queue.arm(arm_request(&f)).unwrap();
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let (workspace, event) = completion_event(&f, "worker", &sha);
    let request = auto_request(&f, &resolver, &workspace, &event);
    auto_drive(&f);
    assert_eq!(f.state(&request).state, LandState::AwaitingReview);
    let review: mast_proto::ReviewSidecar = serde_json::from_value(json!({
        "schema": "mast.review.v1",
        "pr": {"repo": "o/r", "number": 1, "headSha": sha, "baseSha": f.base},
        "summary": "fine",
        "verdictHint": "approve",
        "steps": [], "highlights": [], "questions": [], "suggestedComments": []
    }))
    .unwrap();
    f.queue.feed_review("some-other-chat", &review);
    f.queue.feed_review("worker", &review);
    assert!(f.state(&request).verdict.is_none(), "only the dispatched reviewer is heard");
    auto_drive(&f);
    assert_eq!(f.state(&request).state, LandState::AwaitingReview);
    assert_eq!(f.target().as_deref(), Some(f.base.as_str()), "nothing landed");
    f.queue.feed_review("reviewer-chat", &review);
    assert!(f.state(&request).verdict.unwrap().approved);
    land_all(&f, &[(&request, &sha)]);
}

fn reopen(f: &mut Fixture, policy: &Arc<TestPolicy>) {
    let (builds, queue) = open(&f.root, &f.builder);
    f.builds = builds;
    f.queue = queue;
    f.queue.set_autoland_policy(policy.clone());
}

fn strikes(f: &Fixture) -> u32 {
    f.queue.arm_record("proj", "lead").unwrap().unwrap().strikes
}

fn armed(f: &Fixture) -> bool {
    f.queue.arm_record("proj", "lead").unwrap().unwrap().armed
}

/// Drive until `done`, recording the reviewer's approval on every auto
/// request that is waiting for one.
fn land_all(f: &Fixture, requests: &[(&LandRequest, &str)]) {
    for _ in 0..12 {
        auto_drive(f);
        for (request, sha) in requests {
            let current = f.state(request);
            if current.state == LandState::AwaitingReview && current.verdict.is_none() {
                f.queue.record_verdict(&request.id, by_reviewer(sha, "reviewer-chat")).unwrap();
            }
        }
        if requests.iter().all(|(request, _)| f.state(request).state == LandState::Landed) {
            return;
        }
    }
    panic!("not every request landed: {:?}", requests.iter().map(|(r, _)| f.state(r).state).collect::<Vec<_>>());
}

#[tokio::test]
async fn a_forced_cancel_of_an_auto_request_disarms_the_lane_but_a_plain_cancel_does_not() {
    let (f, _policy, resolver) = auto_fixture();
    f.queue.arm(arm_request(&f)).unwrap();
    let one = f.branch("one", &[("one.txt", "1\n")]);
    let (workspace, event) = completion_event(&f, "worker", &one);
    let request = auto_request(&f, &resolver, &workspace, &event);
    f.queue.cancel(&request.id, "not needed").unwrap();
    assert!(armed(&f), "an ordinary cancel leaves the lane armed");
    assert_eq!(strikes(&f), 0, "a cancel is no strike");

    let two = f.branch("two", &[("two.txt", "2\n")]);
    let explicit = f.queue.submit(f.request("explicit", &two, None)).unwrap();
    f.queue.force_cancel(&explicit.id, "stuck").unwrap();
    assert!(armed(&f), "forcing out an explicit request does not disarm");

    let three = f.branch("three", &[("three.txt", "3\n")]);
    let (workspace, event) = completion_event(&f, "worker-3", &three);
    let request = auto_request(&f, &resolver, &workspace, &event);
    let forced = f.queue.force_cancel(&request.id, "stuck").unwrap();
    assert_eq!(forced.state, LandState::Cancelled);
    let arm = f.queue.arm_record("proj", "lead").unwrap().unwrap();
    assert!(!arm.armed);
    assert!(arm.disarm_reason.unwrap().contains("force-cancelled"));
    auto_drive(&f);
    assert_eq!(f.target().as_deref(), Some(f.base.as_str()));
}

#[tokio::test]
async fn a_moved_target_requeues_an_auto_request_without_a_strike_and_it_lands_on_the_new_tip() {
    let (f, _policy, resolver) = auto_fixture();
    f.queue.arm(arm_request(&f)).unwrap();
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let other = f.branch("other", &[("other.txt", "2\n")]);
    let (workspace, event) = completion_event(&f, "worker", &sha);
    let request = auto_request(&f, &resolver, &workspace, &event);
    auto_drive(&f);
    f.queue.record_verdict(&request.id, by_reviewer(&sha, "reviewer-chat")).unwrap();
    git(&f.repo, &["update-ref", LEAD_REF, &other]);
    f.queue.tick_auto();
    assert_eq!(f.target().as_deref(), Some(other.as_str()), "the ref is not clobbered");
    assert_eq!(f.state(&request).state, LandState::Queued);
    assert_eq!(strikes(&f), 0, "a lost compare-and-swap is not a strike");
    land_all(&f, &[(&request, &sha)]);
    let head = f.target().unwrap();
    assert_eq!(f.show(&format!("{head}:one.txt")), "1");
    assert_eq!(f.show(&format!("{head}:other.txt")), "2");
}

#[tokio::test]
async fn a_restart_between_the_ref_move_and_the_store_write_still_lands_once_and_tells_the_manager() {
    let (mut f, policy, resolver) = auto_fixture();
    f.queue.arm(arm_request(&f)).unwrap();
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let (workspace, event) = completion_event(&f, "worker", &sha);
    let request = auto_request(&f, &resolver, &workspace, &event);
    auto_drive(&f);
    f.queue.record_verdict(&request.id, by_reviewer(&sha, "reviewer-chat")).unwrap();
    let candidate = f.state(&request).candidate_sha.unwrap();
    // The crash: the ref moved, the row still says AwaitingReview.
    git(&f.repo, &["update-ref", LEAD_REF, &candidate, &f.base]);
    drop(policy);
    let fresh = TestPolicy::new();
    reopen(&mut f, &fresh);
    assert!(armed(&f), "the arm survives the restart");
    auto_drive(&f);
    let landed = f.state(&request);
    assert_eq!(landed.state, LandState::Landed, "{:?}", landed.reason);
    assert_eq!(landed.candidate_sha.as_deref(), Some(candidate.as_str()));
    assert_eq!(f.target().as_deref(), Some(candidate.as_str()));
    assert_eq!(strikes(&f), 0);
    f.queue.replay_auto_notices();
    let told = fresh.landed.lock().unwrap().clone();
    assert!(!told.is_empty() && told.iter().all(|id| *id == request.id), "{told:?}");
    assert_eq!(f.queue.landings(&event.work_item_id).unwrap().len(), 1);
}

#[tokio::test]
async fn a_restart_before_the_land_resumes_and_lands_once() {
    let (mut f, _policy, resolver) = auto_fixture();
    f.queue.arm(arm_request(&f)).unwrap();
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let (workspace, event) = completion_event(&f, "worker", &sha);
    let request = auto_request(&f, &resolver, &workspace, &event);
    auto_drive(&f);
    f.queue.record_verdict(&request.id, by_reviewer(&sha, "reviewer-chat")).unwrap();
    let fresh = TestPolicy::new();
    reopen(&mut f, &fresh);
    assert_eq!(f.state(&request).state, LandState::AwaitingReview);
    auto_drive(&f);
    auto_drive(&f);
    assert_eq!(f.state(&request).state, LandState::Landed);
    assert_eq!(f.queue.landings(&event.work_item_id).unwrap().len(), 1);
    assert_eq!(*fresh.landed.lock().unwrap(), vec![request.id.clone()]);
}

#[tokio::test]
async fn two_auto_requests_on_one_ref_land_one_at_a_time_even_under_concurrent_ticks() {
    let (f, _policy, resolver) = auto_fixture();
    f.queue.arm(arm_request(&f)).unwrap();
    let one = f.branch("one", &[("one.txt", "1\n")]);
    let two = f.branch("two", &[("two.txt", "2\n")]);
    let (workspace, first) = completion_event(&f, "worker", &one);
    let second = extra_event(&workspace, 1, &two);
    let a = auto_request(&f, &resolver, &workspace, &first);
    let b = auto_request(&f, &resolver, &workspace, &second);
    assert_ne!(a.id, b.id);
    f.queue.tick_auto();
    assert_ne!(f.state(&a).state, LandState::Queued, "the oldest request goes first");
    assert_eq!(f.state(&b).state, LandState::Queued, "the lane runs one request at a time");

    f.queue.record_verdict(&a.id, by_reviewer(&one, "reviewer-chat")).ok();
    std::thread::scope(|scope| {
        for _ in 0..6 {
            scope.spawn(|| {
                for _ in 0..3 {
                    f.queue.tick_auto();
                    f.builds.tick();
                }
            });
        }
    });
    land_all(&f, &[(&a, &one), (&b, &two)]);
    let head = f.target().unwrap();
    assert_eq!(f.show(&format!("{head}:one.txt")), "1");
    assert_eq!(f.show(&format!("{head}:two.txt")), "2");
    assert_eq!(f.queue.landings(&first.work_item_id).unwrap().len(), 1);
    assert_eq!(f.queue.landings(&second.work_item_id).unwrap().len(), 1);
}

#[tokio::test]
async fn strikes_survive_a_restart_and_a_replayed_attempt_counts_once() {
    let (mut f, policy, resolver) = auto_fixture();
    f.queue.arm(arm_request(&f)).unwrap();
    let target = f.branch("target", &[("a.txt", "target\n")]);
    git(&f.repo, &["update-ref", LEAD_REF, &target]);
    let conflicting = f.branch("conflicting", &[("a.txt", "worker\n")]);
    let (workspace, event) = completion_event(&f, "worker", &conflicting);
    let request = auto_request(&f, &resolver, &workspace, &event);
    assert_eq!(f.state(&request).state, LandState::Conflicted);
    assert_eq!(strikes(&f), 1);
    // The same completion reported again is the same attempt.
    let again = land_for_completion(&workspace, &f.queue, &resolver, &event).unwrap().unwrap();
    assert_eq!(again.id, request.id);
    assert_eq!(strikes(&f), 1, "a replayed attempt is one strike");
    reopen(&mut f, &policy);
    assert_eq!(strikes(&f), 1, "the strike is durable");
    land_for_completion(&workspace, &f.queue, &resolver, &event).unwrap();
    assert_eq!(strikes(&f), 1);

    for n in 1..3 {
        let sha = f.branch(&format!("c{n}"), &[("a.txt", &format!("worker {n}\n"))]);
        let event = extra_event(&workspace, n, &sha);
        auto_request(&f, &resolver, &workspace, &event);
        assert_eq!(strikes(&f), 1 + n as u32);
        if n == 1 {
            reopen(&mut f, &policy);
        }
    }
    assert!(!armed(&f), "the third strike disarms, across the restart");
}

#[test]
fn an_unreadable_arm_store_fails_closed() {
    let (f, _policy, _resolver) = auto_fixture();
    f.queue.arm(arm_request(&f)).unwrap();
    assert!(f.queue.arm_store_readable());
    let sqlite = rusqlite::Connection::open(f.root.join("queue/merge-queue.sqlite3")).unwrap();
    sqlite.execute_batch("ALTER TABLE autoland_arm RENAME TO autoland_arm_gone").unwrap();
    assert!(!f.queue.arm_store_readable(), "the install gate sees it");
    assert!(f.queue.arm_records().is_err());
    assert!(f.queue.tick_auto().is_empty());
    assert!(!f.queue.any_armed(), "an unreadable store arms nothing");
    assert!(f.queue.arm(arm_request(&f)).is_err());
}

#[tokio::test]
async fn a_replayed_arm_is_a_no_op_and_cannot_rearm_a_disarmed_lane() {
    let (f, _policy, _resolver) = auto_fixture();
    let first = f.queue.arm(arm_request(&f)).unwrap();
    assert_eq!(first.arm_generation, 1);
    let replay = f.queue.arm(arm_request(&f)).unwrap();
    assert_eq!(replay, first, "the replay changes nothing");
    let mut other = arm_request(&f);
    other.accept_same_family_reviewer = true;
    assert!(f.queue.arm(other).is_err(), "a different request from a stale generation is refused");

    let disarmed = f.queue.disarm("proj", "lead", "stop").unwrap().unwrap();
    assert!(!disarmed.armed);
    assert!(f.queue.arm(arm_request(&f)).is_err(), "a late replay cannot re-arm the lane");
    assert!(!armed(&f));
    let mut fresh = arm_request(&f);
    fresh.expected_generation = disarmed.arm_generation;
    let rearmed = f.queue.arm(fresh).unwrap();
    assert!(rearmed.armed && rearmed.strikes == 0);
    assert_eq!(rearmed.arm_generation, disarmed.arm_generation + 1);
}

#[tokio::test]
async fn a_manager_hand_off_holds_the_land_until_the_successor_arms_and_the_notice_goes_to_them_once() {
    use mast_engine::merge_queue::host::{HostPolicy, NoticeSink};
    let f = Fixture::new(&[]);
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let (workspace, event) = completion_event(&f, "worker", &sha);
    let project = event.work_item_id.clone();
    let lane = format!("refs/heads/mast/int/{project}/lead");
    git(&f.repo, &["update-ref", &lane, &f.base]);
    let notices: Arc<Mutex<Vec<(String, String, String)>>> = Arc::default();
    let sink: NoticeSink = {
        let notices = notices.clone();
        Arc::new(move |chat, key, text| {
            notices.lock().unwrap().push((chat.into(), key.into(), text.into()));
            Ok(())
        })
    };
    f.queue.set_autoland_policy(Arc::new(HostPolicy::new(workspace.clone(), sink, Arc::new(|_, chat| chat == "reviewer-chat"))));
    *f.builder.exit.lock().unwrap() = Some(0);
    *f.builder.summary.lock().unwrap() = Some(PASSING.into());
    let resolver = AutoResolver { repo: f.repo.clone(), base: f.base.clone(), project: project.clone() };
    let arm = |armer: &str, generation: u64| ArmRequest {
        project_id: project.clone(),
        lead: "lead".into(),
        repo: f.repo.clone(),
        build: BuildSpec { argv: vec!["true".into()], timeout_secs: None, awaiting_approval: false },
        armer_chat_id: armer.into(),
        accept_same_family_reviewer: false,
        expected_generation: generation,
    };
    let armed = f.queue.arm(arm("manager", 0)).unwrap();
    let request = auto_request(&f, &resolver, &workspace, &event);
    auto_drive(&f);
    f.queue.record_verdict(&request.id, by_reviewer(&sha, "reviewer-chat")).unwrap();

    workspace.rotate_standing_role_for_chat("manager", "next-manager").unwrap().expect("the Manager role rotates");
    assert!(!workspace.chat_is_manager("manager"), "the old Manager no longer holds the role");
    auto_drive(&f);
    let held = f.state(&request);
    assert_eq!(held.state, LandState::AwaitingReview);
    assert!(held.reason.unwrap().contains("arm the lane again"));
    assert_eq!(git(&f.repo, &["rev-parse", &lane]).trim(), f.base, "nothing lands while the lane is held");
    assert!(f.queue.arm(arm("next-manager", 0)).is_err(), "the successor must arm from the current generation");

    f.queue.arm(arm("next-manager", armed.arm_generation)).unwrap();
    auto_drive(&f);
    let landed = f.state(&request);
    assert_eq!(landed.state, LandState::Landed, "{:?}", landed.reason);
    f.queue.replay_auto_notices();
    f.queue.replay_auto_notices();
    let sent = notices.lock().unwrap().clone();
    assert!(!sent.is_empty());
    let key = format!("autoland-landed-{}", request.id);
    assert!(sent.iter().all(|(chat, k, _)| chat == "next-manager" && *k == key), "{sent:?}");
    let text = &sent[0].2;
    assert!(text.contains(&f.base[..9]) && text.contains(&landed.candidate_sha.unwrap()[..9]), "{text}");
    assert!(text.contains(&project));
}

#[tokio::test]
async fn a_replayed_landing_notice_reaches_the_policy_for_the_same_request_only() {
    let (f, policy, resolver) = auto_fixture();
    f.queue.arm(arm_request(&f)).unwrap();
    let sha = f.branch("one", &[("one.txt", "1\n")]);
    let (workspace, event) = completion_event(&f, "worker", &sha);
    let request = auto_request(&f, &resolver, &workspace, &event);
    land_all(&f, &[(&request, &sha)]);
    assert_eq!(*policy.landed.lock().unwrap(), vec![request.id.clone()]);
    f.queue.replay_auto_notices();
    let told = policy.landed.lock().unwrap().clone();
    assert_eq!(told.len(), 2, "the replay re-offers the landing; the notice key makes it a no-op");
    assert!(told.iter().all(|id| *id == request.id));
}

/// The string literals and the character before each, with comments, char
/// literals and a trailing `#[cfg(test)] mod` removed.
fn string_literals(source: &str) -> Vec<(String, char)> {
    let code = match source.find("#[cfg(test)]\nmod ") {
        Some(at) => &source[..at],
        None => source,
    };
    let chars: Vec<char> = code.chars().collect();
    let (mut out, mut i, mut prev) = (Vec::new(), 0, ' ');
    while i < chars.len() {
        let c = chars[i];
        if c == '/' && chars.get(i + 1) == Some(&'/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
        } else if c == '\'' {
            let char_literal = chars.get(i + 1) == Some(&'\\') || chars.get(i + 2) == Some(&'\'');
            i += 1;
            if char_literal {
                while i < chars.len() && chars[i] != '\'' {
                    i += if chars[i] == '\\' { 2 } else { 1 };
                }
                i += 1;
            }
        } else if c == '"' || (c == 'r' && matches!(chars.get(i + 1), Some('"' | '#')) && !prev.is_alphanumeric()) {
            let hashes = chars[i + 1..].iter().take_while(|h| **h == '#').count();
            let raw = c == 'r';
            i += if raw { hashes + 2 } else { 1 };
            let mut text = String::new();
            while i < chars.len() {
                if !raw && chars[i] == '\\' {
                    text.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                let closes = chars[i] == '"' && chars[i + 1..].iter().take(hashes).filter(|h| **h == '#').count() == hashes;
                if closes {
                    break;
                }
                text.push(chars[i]);
                i += 1;
            }
            i += 1 + if raw { hashes } else { 0 };
            out.push((text, prev));
            prev = '"';
        } else {
            if !c.is_whitespace() {
                prev = c;
            }
            i += 1;
        }
    }
    out
}

/// Nothing in `crates/engine/src/merge_queue/` pushes, fetches, names a remote
/// or a promotion target, or runs a git subcommand nobody reviewed. It
/// tokenizes the sources and checks an allowlist, so a new subcommand or ref
/// literal fails here until a reviewer adds it. Identifiers such as
/// `completion_origin` and prose such as "original" are not tokens it checks.
#[test]
fn merge_queue_sources_use_only_reviewed_git_subcommands_and_refs() {
    const SUBCOMMANDS: [&str; 12] = [
        "add", "commit", "config", "diff", "for-each-ref", "log", "merge", "merge-base", "merge-tree",
        "rev-parse", "update-ref", "worktree",
    ];
    // First elements of arrays that are not git arguments.
    const NOT_GIT: [&str; 2] = ["claude", "seq"];
    const REF_PREFIXES: [&str; 5] = [
        "refs/heads/mast/int/", "refs/mast/merge-queue", "refs/heads/main", "refs/heads/{", "refs/heads",
    ];
    const FORBIDDEN_WORDS: [&str; 9] = [
        "push", "fetch", "pull", "remote", "origin", "send-pack", "ls-remote", "v0.3.0", "david-rolling",
    ];
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/merge_queue");
    let mut files = 0;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        files += 1;
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        for (literal, before) in string_literals(&std::fs::read_to_string(&path).unwrap()) {
            let word_like = literal.chars().next().is_some_and(|c| c.is_ascii_lowercase())
                && literal.chars().all(|c| c.is_ascii_lowercase() || c == '-');
            if before == '[' && word_like {
                assert!(
                    SUBCOMMANDS.contains(&literal.as_str()) || NOT_GIT.contains(&literal.as_str()),
                    "{name}: unreviewed git subcommand {literal:?}"
                );
            }
            if literal.contains(char::is_whitespace) {
                continue;
            }
            if literal.contains("refs/") {
                assert!(
                    REF_PREFIXES.iter().any(|prefix| literal.starts_with(prefix)),
                    "{name}: unreviewed ref {literal:?}"
                );
            }
            for word in literal.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-')) {
                assert!(!FORBIDDEN_WORDS.contains(&word), "{name}: forbidden {word:?} in {literal:?}");
            }
        }
    }
    assert!(files >= 8, "the scan must see every merge_queue source, saw {files}");
}

#[test]
fn the_source_scan_reads_tokens_not_words() {
    let found = string_literals("let a = r#\"say \"push\"\"#; // \"origin\"\nlet b = '\"'; let c = [\"push\", \"x\"]; let completion_origin = 1; /* \"fetch\" */\n#[cfg(test)]\nmod tests { const T: &str = \"pull\"; }");
    let texts: Vec<&str> = found.iter().map(|(t, _)| t.as_str()).collect();
    assert_eq!(texts, ["say \"push\"", "push", "x"]);
    assert_eq!(found[1].1, '[');
}
